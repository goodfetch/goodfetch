//! Bounded per-navigation tracker detecting main-frame HTTP(S) hops that
//! reached the network without passing `Fetch.requestPaused` interception on
//! a gated page (ADRs 0047, 0089; issues #720, #775).

use std::collections::{BTreeMap, VecDeque};

use crate::cdp::RedirectHop;

/// Maximum number of gated main-frame navigation trackers retained per page
/// (STYLE.md: every buffer is bounded).
const GATED_NAV_LIMIT: usize = 64;

/// Maximum number of out-of-order `Fetch.requestPaused` URLs buffered per
/// navigation before oldest entries are evicted (STYLE.md: every buffer is
/// bounded).
const PENDING_PAUSE_LIMIT: usize = 16;

/// An HTTP(S) main-frame navigation hop on a gated page that reached the
/// network without passing interception (ADRs 0047, 0089; issues #720, #775).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UngatedHop {
    pub(super) url: String,
    pub(super) method: String,
}

/// Pause attribution state for the active main-frame hop.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HopPause {
    /// This hop has not yet been credited with a `Fetch.requestPaused`.
    Unpaused,
    /// This hop has been credited with its own `Fetch.requestPaused`.
    Paused,
    /// A single pending pause matched this redirect hop's URL while the prior
    /// network hop had no other pause, which is identical to both:
    /// - a normal-order LIFO rewrite `/a -> /b` followed by `302 /b` (prior
    ///   hop gated, this hop still awaiting its own `Fetch.requestPaused`), and
    /// - an ungated prior hop `/a` followed by a reversed `Fetch.requestPaused`
    ///   for this hop `/b` (prior hop ungated, this hop already paused).
    ///
    /// Receiving a pause for this hop resolves to [`Self::Paused`] (zero false
    /// positives); closing or finishing this hop without one emits the deferred
    /// [`UngatedHop`] (zero false negatives).
    AmbiguousPrior(UngatedHop),
}

#[derive(Clone, Debug)]
struct SentHop {
    url: String,
    method: String,
    /// Whether this hop was opened by a `Network.requestWillBeSent` carrying
    /// `redirectResponse` (`redirect.is_some()`).
    redirected: bool,
    pause: HopPause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPause {
    url: String,
    /// Whether `Fetch.requestPaused` carried `redirectedRequestId`.
    redirected: bool,
}

#[derive(Clone, Debug, Default)]
struct TrackedNav {
    current: Option<SentHop>,
    pending_pauses: VecDeque<PendingPause>,
}

enum PriorOutcome {
    /// Prior hop was gated or did not hit the network.
    Settled,
    /// Prior hop reached the network without interception.
    Ungated(UngatedHop),
    /// Prior hop shares one pause ambiguously with the next HTTP(S) hop.
    DeferToNext(UngatedHop),
}

fn is_http_or_https(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn normalize_hop_url(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Whether a pause at `pause_redirected` may credit a hop at `hop_redirected`:
/// a redirect-stage pause (`pause_redirected == true`) never credits an initial
/// hop (`hop_redirected == false`), while a redirect hop may match either stage
/// (e.g. after an unpaused HSTS or ungated prior hop where Chrome omits
/// `redirectedRequestId`).
fn pause_matches_stage(hop_redirected: bool, pause_redirected: bool) -> bool {
    hop_redirected || !pause_redirected
}

/// Resolves `prior` (the hop closed by `hop`) against the FIFO queue `pending`.
///
/// Chrome delivers Request-stage `Fetch.requestPaused` events for a single
/// `networkId` strictly in hop order, so only `pending.front()` may ever credit
/// `prior` (never skipping an earlier pause to match a later one).
fn resolve_prior_hop(
    prior: Option<SentHop>,
    hop: &RedirectHop,
    next_http_url: Option<&str>,
    pending: &mut VecDeque<PendingPause>,
) -> PriorOutcome {
    let hop_is_http = is_http_or_https(&hop.url);
    let hop_norm = normalize_hop_url(&hop.url);

    let (sent_url, sent_redirected, ungated_candidate) = match prior {
        Some(SentHop {
            pause: HopPause::Paused,
            ..
        }) => return PriorOutcome::Settled,
        Some(SentHop {
            url,
            redirected,
            pause: HopPause::Unpaused,
            ..
        }) if !hop_is_http || !hop.from_network => {
            if let Some(front) = pending.front()
                && pause_matches_stage(redirected, front.redirected)
                && (front.url == url || front.url == hop_norm)
                && (next_http_url != Some(front.url.as_str()) || pending.len() >= 2)
            {
                pending.pop_front();
            }
            return PriorOutcome::Settled;
        }
        None if !hop_is_http || !hop.from_network => {
            if let Some(front) = pending.front()
                && front.url == hop_norm
                && (next_http_url != Some(front.url.as_str()) || pending.len() >= 2)
            {
                pending.pop_front();
            }
            return PriorOutcome::Settled;
        }
        Some(SentHop {
            pause: HopPause::AmbiguousPrior(_),
            ..
        }) if !hop_is_http || !hop.from_network => return PriorOutcome::Settled,
        Some(SentHop {
            url,
            redirected,
            pause: HopPause::AmbiguousPrior(deferred),
            ..
        }) => (Some(url), redirected, deferred),
        Some(SentHop {
            url,
            method,
            redirected,
            pause: HopPause::Unpaused,
        }) => (
            Some(url),
            redirected,
            UngatedHop {
                url: hop.url.clone(),
                method,
            },
        ),
        None => (
            None,
            true,
            UngatedHop {
                url: hop.url.clone(),
                method: "GET".to_owned(),
            },
        ),
    };

    let Some(front) = pending.front() else {
        return PriorOutcome::Ungated(ungated_candidate);
    };
    if !pause_matches_stage(sent_redirected, front.redirected) {
        return PriorOutcome::Ungated(ungated_candidate);
    }

    let proves_prior_rewrite =
        sent_url.as_deref().is_some_and(|sent| hop_norm != sent) && front.url == hop_norm;
    let matches_next_only =
        next_http_url == Some(front.url.as_str()) && pending.len() == 1 && !proves_prior_rewrite;

    pending.pop_front();
    if matches_next_only {
        PriorOutcome::DeferToNext(ungated_candidate)
    } else {
        PriorOutcome::Settled
    }
}

/// Bounded per-`networkId` FIFO hop- and stage-attributed tracker comparing
/// `Network.requestWillBeSent` hops against `Fetch.requestPaused` request-stage
/// pauses, handling out-of-order events, non-network HSTS/cache hops,
/// self-redirects, LIFO URL rewrites, and same-URL rewrite+302 chains without
/// cross-hop misattribution or stale pause leaks.
#[derive(Default)]
pub(super) struct GatedNavs {
    entries: BTreeMap<String, TrackedNav>,
}

impl GatedNavs {
    /// Notes a Request-stage `Fetch.requestPaused` for main-frame document
    /// `network_id` at `url`, tagged with `redirected` (`paused.redirected()`).
    pub(super) fn note_paused(&mut self, network_id: &str, url: &str, redirected: bool) {
        let norm = normalize_hop_url(url);
        if !is_http_or_https(norm) {
            return;
        }
        if let Some(entry) = self.entries.get_mut(network_id) {
            if entry.pending_pauses.is_empty()
                && let Some(current) = entry.current.as_mut()
                && !matches!(current.pause, HopPause::Paused)
                && current.url == norm
                && pause_matches_stage(current.redirected, redirected)
            {
                current.pause = HopPause::Paused;
                return;
            }
            if entry.pending_pauses.len() >= PENDING_PAUSE_LIMIT {
                entry.pending_pauses.pop_front();
            }
            entry.pending_pauses.push_back(PendingPause {
                url: norm.to_owned(),
                redirected,
            });
            return;
        }
        if self.entries.len() >= GATED_NAV_LIMIT {
            self.entries.pop_first();
        }
        self.entries.insert(
            network_id.to_owned(),
            TrackedNav {
                current: None,
                pending_pauses: VecDeque::from([PendingPause {
                    url: norm.to_owned(),
                    redirected,
                }]),
            },
        );
    }

    /// Notes a `Network.requestWillBeSent` for main-frame document
    /// `network_id`, returning any prior network redirect hop that
    /// interception never paused.
    pub(super) fn note_sent(
        &mut self,
        network_id: &str,
        url: &str,
        method: &str,
        redirect: Option<&RedirectHop>,
    ) -> Option<UngatedHop> {
        let norm = normalize_hop_url(url);
        let next_http_url = is_http_or_https(norm).then_some(norm);
        let mut ungated = None;
        let mut deferred_for_next = None;

        if let Some(hop) = redirect {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let prior = entry.current.take();
                match resolve_prior_hop(prior, hop, next_http_url, &mut entry.pending_pauses) {
                    PriorOutcome::Settled => {}
                    PriorOutcome::Ungated(missed) => ungated = Some(missed),
                    PriorOutcome::DeferToNext(deferred) => deferred_for_next = Some(deferred),
                }
            } else if hop.from_network && is_http_or_https(&hop.url) {
                ungated = Some(UngatedHop {
                    url: hop.url.clone(),
                    method: "GET".to_owned(),
                });
            }
        }

        let next_redirected = redirect.is_some();
        if next_http_url.is_some() {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let pause = if let Some(deferred) = deferred_for_next {
                    HopPause::AmbiguousPrior(deferred)
                } else if entry.pending_pauses.front().is_some_and(|front| {
                    front.url == norm && pause_matches_stage(next_redirected, front.redirected)
                }) {
                    entry.pending_pauses.pop_front();
                    HopPause::Paused
                } else {
                    HopPause::Unpaused
                };
                entry.current = Some(SentHop {
                    url: norm.to_owned(),
                    method: method.to_owned(),
                    redirected: next_redirected,
                    pause,
                });
            } else {
                if self.entries.len() >= GATED_NAV_LIMIT {
                    self.entries.pop_first();
                }
                self.entries.insert(
                    network_id.to_owned(),
                    TrackedNav {
                        current: Some(SentHop {
                            url: norm.to_owned(),
                            method: method.to_owned(),
                            redirected: next_redirected,
                            pause: HopPause::Unpaused,
                        }),
                        pending_pauses: VecDeque::new(),
                    },
                );
            }
        } else if self
            .entries
            .get(network_id)
            .is_some_and(|entry| entry.current.is_none() && entry.pending_pauses.is_empty())
        {
            self.entries.remove(network_id);
        }
        ungated
    }

    /// Completes main-frame document `network_id` on
    /// `Network.responseReceived`, returning an [`UngatedHop`] when a network
    /// HTTP(S) hop completed without passing interception.
    pub(super) fn finish_response(
        &mut self,
        network_id: &str,
        url: &str,
        from_network: bool,
    ) -> Option<UngatedHop> {
        let removed = self.entries.remove(network_id);
        if !from_network || !is_http_or_https(url) {
            return None;
        }
        let Some(entry) = removed else {
            return Some(UngatedHop {
                url: url.to_owned(),
                method: "GET".to_owned(),
            });
        };
        match entry.current {
            Some(SentHop {
                pause: HopPause::Paused,
                ..
            }) => None,
            Some(SentHop {
                redirected,
                method,
                pause: HopPause::Unpaused,
                ..
            }) => {
                if entry
                    .pending_pauses
                    .front()
                    .is_some_and(|front| pause_matches_stage(redirected, front.redirected))
                {
                    None
                } else {
                    Some(UngatedHop {
                        url: url.to_owned(),
                        method,
                    })
                }
            }
            Some(SentHop {
                redirected,
                pause: HopPause::AmbiguousPrior(deferred),
                ..
            }) => {
                if entry
                    .pending_pauses
                    .front()
                    .is_some_and(|front| pause_matches_stage(redirected, front.redirected))
                {
                    None
                } else {
                    Some(deferred)
                }
            }
            None => {
                if entry.pending_pauses.is_empty() {
                    Some(UngatedHop {
                        url: url.to_owned(),
                        method: "GET".to_owned(),
                    })
                } else {
                    None
                }
            }
        }
    }

    pub(super) fn remove(&mut self, network_id: &str) {
        self.entries.remove(network_id);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{GATED_NAV_LIMIT, GatedNavs, UngatedHop};
    use crate::cdp::RedirectHop;

    #[test]
    fn gated_nav_tracking_detects_ungated_hops_and_ignores_gated_or_cached_responses() {
        let mut navs = GatedNavs::default();

        // 1. Normal gated navigation (`requestWillBeSent` -> `requestPaused` -> `responseReceived`).
        assert_eq!(
            navs.note_sent("n-ok", "https://site.test/ok#frag", "GET", None),
            None
        );
        navs.note_paused("n-ok", "https://site.test/ok", false);
        assert_eq!(
            navs.finish_response("n-ok", "https://site.test/ok", true),
            None
        );

        // 2. Reversed order (`requestPaused` before `requestWillBeSent`, as in `CertifiedFakeCdp`).
        navs.note_paused("n-rev", "https://site.test/rev", false);
        assert_eq!(
            navs.note_sent("n-rev", "https://site.test/rev", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-rev", "https://site.test/rev", true),
            None
        );

        // 3. Single ungated navigation (no `requestPaused`).
        assert_eq!(
            navs.note_sent("n-ungated", "https://site.test/bypass", "POST", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-ungated", "https://site.test/bypass", true),
            Some(UngatedHop {
                url: "https://site.test/bypass".to_owned(),
                method: "POST".to_owned(),
            })
        );

        // 4. Two-hop ungated redirect chain reports both hops once each.
        assert_eq!(
            navs.note_sent("n-redir", "https://site.test/hop1", "GET", None),
            None
        );
        assert_eq!(
            navs.note_sent(
                "n-redir",
                "https://site.test/hop2",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/hop1".to_owned(),
                    status: 302,
                    location: Some("https://site.test/hop2".to_owned()),
                    from_network: true,
                }),
            ),
            Some(UngatedHop {
                url: "https://site.test/hop1".to_owned(),
                method: "GET".to_owned(),
            })
        );
        assert_eq!(
            navs.finish_response("n-redir", "https://site.test/hop2", true),
            Some(UngatedHop {
                url: "https://site.test/hop2".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // 5. Hop 1 gated, hop 2 ungated -> only hop 2 reported.
        assert_eq!(
            navs.note_sent("n-mix", "https://site.test/gated1", "GET", None),
            None
        );
        navs.note_paused("n-mix", "https://site.test/gated1", false);
        assert_eq!(
            navs.note_sent(
                "n-mix",
                "https://site.test/ungated2",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/gated1".to_owned(),
                    status: 302,
                    location: Some("https://site.test/ungated2".to_owned()),
                    from_network: true,
                }),
            ),
            None
        );
        assert_eq!(
            navs.finish_response("n-mix", "https://site.test/ungated2", true),
            Some(UngatedHop {
                url: "https://site.test/ungated2".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // 6. Non-network (service worker / disk cache / HSTS internal redirect) -> never ungated.
        assert_eq!(
            navs.note_sent("n-sw", "https://site.test/sw", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-sw", "https://site.test/sw", false),
            None
        );
        assert_eq!(
            navs.note_sent("n-hsts", "http://site.test/hsts", "GET", None),
            None
        );
        assert_eq!(
            navs.note_sent(
                "n-hsts",
                "https://site.test/hsts",
                "GET",
                Some(&RedirectHop {
                    url: "http://site.test/hsts".to_owned(),
                    status: 307,
                    location: Some("https://site.test/hsts".to_owned()),
                    from_network: false,
                }),
            ),
            None
        );
        navs.note_paused("n-hsts", "https://site.test/hsts", false);
        assert_eq!(
            navs.finish_response("n-hsts", "https://site.test/hsts", true),
            None
        );

        // 7. Non-HTTP(S) URLs are ignored and map stays bounded at `GATED_NAV_LIMIT`.
        assert_eq!(
            navs.note_sent("n-data", "data:text/html,hi", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-data", "data:text/html,hi", true),
            None
        );
        for i in 0..=GATED_NAV_LIMIT + 5 {
            assert_eq!(
                navs.note_sent(
                    &format!("n-cap-{i:04}"),
                    "https://site.test/cap",
                    "GET",
                    None
                ),
                None
            );
        }
        assert_eq!(navs.entries.len(), GATED_NAV_LIMIT);
    }

    #[test]
    fn reversed_redirect_pauses_attribute_each_hop_by_url_without_misattribution() {
        let mut navs = GatedNavs::default();

        // (a) Ungated Hop 1 -> 302 -> reversed gated Hop 2 reports ONLY Hop 1, not Hop 2:
        // - `hop2_redir == true`: emits immediately at `note_sent` (stage mismatch on Hop 1).
        // - `hop2_redir == false`: deferred at `note_sent` (prefix is identical to a gated
        //   LIFO rewrite `/hop1 -> /hop2` followed by `302 /hop2`) and emitted at
        //   `finish_response` when Hop 2 closes without a second pause.
        let assert_ungated_hop1_reversed_hop2 =
            |navs: &mut GatedNavs, id: &str, hop2_redir: bool| {
                let expected = UngatedHop {
                    url: "https://site.test/hop1".to_owned(),
                    method: "POST".to_owned(),
                };
                assert_eq!(
                    navs.note_sent(id, "https://site.test/hop1", "POST", None),
                    None
                );
                navs.note_paused(id, "https://site.test/hop2", hop2_redir);
                let on_redirect = navs.note_sent(
                    id,
                    "https://site.test/hop2",
                    "GET",
                    Some(&RedirectHop {
                        url: "https://site.test/hop1".to_owned(),
                        status: 302,
                        location: Some("https://site.test/hop2".to_owned()),
                        from_network: true,
                    }),
                );
                let on_finish = navs.finish_response(id, "https://site.test/hop2", true);
                if hop2_redir {
                    assert_eq!(on_redirect, Some(expected));
                    assert_eq!(on_finish, None);
                } else {
                    assert_eq!(on_redirect, None);
                    assert_eq!(on_finish, Some(expected));
                }
            };
        assert_ungated_hop1_reversed_hop2(&mut navs, "n-ung1-rev2-t", true);
        assert_ungated_hop1_reversed_hop2(&mut navs, "n-ung1-rev2-f", false);

        // (b) HSTS `from_network: false` Hop 1 -> reversed gated Hop 2 reports None.
        let assert_hsts_reversed = |navs: &mut GatedNavs, id: &str, hop2_redir: bool| {
            assert_eq!(
                navs.note_sent(id, "http://site.test/hsts", "GET", None),
                None
            );
            navs.note_paused(id, "https://site.test/hsts", hop2_redir);
            assert_eq!(
                navs.note_sent(
                    id,
                    "https://site.test/hsts",
                    "GET",
                    Some(&RedirectHop {
                        url: "http://site.test/hsts".to_owned(),
                        status: 307,
                        location: Some("https://site.test/hsts".to_owned()),
                        from_network: false,
                    }),
                ),
                None
            );
            assert_eq!(
                navs.finish_response(id, "https://site.test/hsts", true),
                None
            );
        };
        assert_hsts_reversed(&mut navs, "n-hsts-rev-f", false);
        assert_hsts_reversed(&mut navs, "n-hsts-rev-t", true);

        // (c) Library LIFO `Fetch.continueRequest({ url })` rewrite `/a -> /b`:
        // real Chrome still reports the original URL `/a` on `Network.responseReceived`
        // (and `redirectResponse`), while synthetic traces may report `/b`.
        // Final normal order (real Chrome original URL on `responseReceived`):
        assert_eq!(
            navs.note_sent("n-rw-chrome-norm", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-rw-chrome-norm", "https://site.test/b", false);
        assert_eq!(
            navs.finish_response("n-rw-chrome-norm", "https://site.test/a", true),
            None
        );
        // Final reversed order (real Chrome original URL on `responseReceived`):
        navs.note_paused("n-rw-chrome-rev", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-rw-chrome-rev", "https://site.test/a", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-rw-chrome-rev", "https://site.test/a", true),
            None
        );
        // Final normal & reversed order (rewritten URL on `responseReceived`):
        assert_eq!(
            navs.note_sent("n-rw-norm", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-rw-norm", "https://site.test/b", false);
        assert_eq!(
            navs.finish_response("n-rw-norm", "https://site.test/b", true),
            None
        );
        navs.note_paused("n-rw-rev", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-rw-rev", "https://site.test/a", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-rw-rev", "https://site.test/b", true),
            None
        );
        // Redirected after library rewrite (`/a` rewritten to `/b`, which 302s to `/c`):
        // works whether `redirectResponse.url` reports original `/a` (real Chrome) or `/b`.
        let assert_rewrite_then_redirect = |navs: &mut GatedNavs, id: &str, redirect_url: &str| {
            assert_eq!(navs.note_sent(id, "https://site.test/a", "GET", None), None);
            navs.note_paused(id, "https://site.test/b", false);
            navs.note_paused(id, "https://site.test/c", true);
            assert_eq!(
                navs.note_sent(
                    id,
                    "https://site.test/c",
                    "GET",
                    Some(&RedirectHop {
                        url: redirect_url.to_owned(),
                        status: 302,
                        location: Some("https://site.test/c".to_owned()),
                        from_network: true,
                    }),
                ),
                None
            );
            assert_eq!(navs.finish_response(id, "https://site.test/c", true), None);
        };
        assert_rewrite_then_redirect(&mut navs, "n-rw-redir-orig", "https://site.test/a");
        assert_rewrite_then_redirect(&mut navs, "n-rw-redir-rewritten", "https://site.test/b");
        // Redirect-hop LIFO rewrite (`/a` -> 302 `/b`, library rewrites `/b -> /b-rw`
        // with `redirected: true`, real Chrome reports `/b` on `responseReceived`):
        assert_eq!(
            navs.note_sent("n-rw-hop2", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-rw-hop2", "https://site.test/a", false);
        assert_eq!(
            navs.note_sent(
                "n-rw-hop2",
                "https://site.test/b",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/a".to_owned(),
                    status: 302,
                    location: Some("https://site.test/b".to_owned()),
                    from_network: true,
                }),
            ),
            None
        );
        navs.note_paused("n-rw-hop2", "https://site.test/b-rw", true);
        assert_eq!(
            navs.finish_response("n-rw-hop2", "https://site.test/b", true),
            None
        );

        // (d) Self-redirect `/same -> /same`:
        // gated Hop 1 + reversed gated Hop 2 -> None;
        // ungated Hop 1 + reversed gated Hop 2 (`redirected: true`) -> reports ONLY Hop 1.
        assert_eq!(
            navs.note_sent("n-self", "https://site.test/same", "GET", None),
            None
        );
        navs.note_paused("n-self", "https://site.test/same", false);
        navs.note_paused("n-self", "https://site.test/same", true);
        assert_eq!(
            navs.note_sent(
                "n-self",
                "https://site.test/same",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/same".to_owned(),
                    status: 302,
                    location: Some("https://site.test/same".to_owned()),
                    from_network: true,
                }),
            ),
            None
        );
        assert_eq!(
            navs.finish_response("n-self", "https://site.test/same", true),
            None
        );

        assert_eq!(
            navs.note_sent("n-self-ung1", "https://site.test/same", "POST", None),
            None
        );
        navs.note_paused("n-self-ung1", "https://site.test/same", true);
        assert_eq!(
            navs.note_sent(
                "n-self-ung1",
                "https://site.test/same",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/same".to_owned(),
                    status: 302,
                    location: Some("https://site.test/same".to_owned()),
                    from_network: true,
                }),
            ),
            Some(UngatedHop {
                url: "https://site.test/same".to_owned(),
                method: "POST".to_owned(),
            })
        );
        assert_eq!(
            navs.finish_response("n-self-ung1", "https://site.test/same", true),
            None
        );

        // (e) Missing initial `note_sent` on a network redirect reports the prior hop.
        assert_eq!(
            navs.note_sent(
                "n-orphan",
                "https://site.test/hop2",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/hop1".to_owned(),
                    status: 302,
                    location: Some("https://site.test/hop2".to_owned()),
                    from_network: true,
                }),
            ),
            Some(UngatedHop {
                url: "https://site.test/hop1".to_owned(),
                method: "GET".to_owned(),
            })
        );
    }

    fn redirect_hop(url: &str, location: &str, status: u16, from_network: bool) -> RedirectHop {
        RedirectHop {
            url: url.to_owned(),
            status,
            location: Some(location.to_owned()),
            from_network,
        }
    }

    #[test]
    fn stage_matches_rewrite_after_unpaused_prior_hop_and_without_note_sent() {
        let mut navs = GatedNavs::default();

        // Repro A1: HSTS 307 (`from_network: false`) + normal-order LIFO rewrite
        // with `redirected: false` (Chrome omits `redirectedRequestId`).
        let hsts = redirect_hop(
            "http://site.test/hsts",
            "https://site.test/hsts",
            307,
            false,
        );
        assert_eq!(
            navs.note_sent("n-a1", "http://site.test/hsts", "GET", None),
            None
        );
        assert_eq!(
            navs.note_sent("n-a1", "https://site.test/hsts", "GET", Some(&hsts)),
            None
        );
        navs.note_paused("n-a1", "https://site.test/hsts-rw", false);
        assert_eq!(
            navs.finish_response("n-a1", "https://site.test/hsts", true),
            None
        );

        // Repro A2: ungated Hop 1 -> 302 -> normal-order LIFO-rewritten Hop 2
        // with `redirected: false` reports ONLY Hop 1, not Hop 2.
        let redir_12 = redirect_hop(
            "https://site.test/hop1",
            "https://site.test/hop2",
            302,
            true,
        );
        assert_eq!(
            navs.note_sent("n-a2", "https://site.test/hop1", "POST", None),
            None
        );
        assert_eq!(
            navs.note_sent("n-a2", "https://site.test/hop2", "GET", Some(&redir_12)),
            Some(UngatedHop {
                url: "https://site.test/hop1".to_owned(),
                method: "POST".to_owned(),
            })
        );
        navs.note_paused("n-a2", "https://site.test/hop2-rw", false);
        assert_eq!(
            navs.finish_response("n-a2", "https://site.test/hop2", true),
            None
        );

        // Repro A3: missing `note_sent` + `note_paused("/b-rw", true)` -> None.
        navs.note_paused("n-a3", "https://site.test/b-rw", true);
        assert_eq!(
            navs.finish_response("n-a3", "https://site.test/b", true),
            None
        );

        // C7: stray `redirected: true` pause never credits an initial hop.
        assert_eq!(
            navs.note_sent("n-c7", "https://site.test/init", "GET", None),
            None
        );
        navs.note_paused("n-c7", "https://site.test/init", true);
        assert_eq!(
            navs.finish_response("n-c7", "https://site.test/init", true),
            Some(UngatedHop {
                url: "https://site.test/init".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // C8: HSTS + ungated Hop 2 and cached gated Hop 1 + ungated Hop 2 both report Hop 2.
        assert_eq!(
            navs.note_sent("n-c8-hsts", "http://site.test/hsts", "GET", None),
            None
        );
        assert_eq!(
            navs.note_sent("n-c8-hsts", "https://site.test/hsts", "GET", Some(&hsts)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c8-hsts", "https://site.test/hsts", true),
            Some(UngatedHop {
                url: "https://site.test/hsts".to_owned(),
                method: "GET".to_owned(),
            })
        );

        let cached_ab = redirect_hop("https://site.test/a", "https://site.test/b", 302, false);
        assert_eq!(
            navs.note_sent("n-c8-cache", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-c8-cache", "https://site.test/a", false);
        assert_eq!(
            navs.note_sent("n-c8-cache", "https://site.test/b", "GET", Some(&cached_ab)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c8-cache", "https://site.test/b", true),
            Some(UngatedHop {
                url: "https://site.test/b".to_owned(),
                method: "GET".to_owned(),
            })
        );
    }

    // Bonus A1-rev (Case 2D): HSTS 307 + reversed LIFO rewrite (`F` and `T`)
    // must not have Hop 1 steal Hop 2's rewrite pause.
    #[rstest]
    #[case::redirected_false(false)]
    #[case::redirected_true(true)]
    fn hsts_reversed_lifo_rewrite_does_not_steal_hop2_pause(#[case] redirected: bool) {
        let mut navs = GatedNavs::default();
        let hsts = redirect_hop(
            "http://site.test/hsts",
            "https://site.test/hsts",
            307,
            false,
        );

        assert_eq!(
            navs.note_sent("n-a1-rev", "http://site.test/hsts", "GET", None),
            None
        );
        navs.note_paused("n-a1-rev", "https://site.test/hsts-rw", redirected);
        assert_eq!(
            navs.note_sent("n-a1-rev", "https://site.test/hsts", "GET", Some(&hsts)),
            None
        );
        assert_eq!(
            navs.finish_response("n-a1-rev", "https://site.test/hsts", true),
            None
        );
    }

    #[test]
    fn same_url_rewrite_redirect_chains_handle_repros_b1_and_b2() {
        let mut navs = GatedNavs::default();
        let ab = redirect_hop("https://site.test/a", "https://site.test/b", 302, true);
        let bc = redirect_hop("https://site.test/b", "https://site.test/c", 302, true);

        // B1(a)-rev: reversed Hop 1 or reversed Hop 2 on same-URL rewrite+302 -> None.
        navs.note_paused("n-b1a-rev1", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-b1a-rev1", "https://site.test/a", "GET", None),
            None
        );
        assert_eq!(
            navs.note_sent("n-b1a-rev1", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        navs.note_paused("n-b1a-rev1", "https://site.test/b", true);
        assert_eq!(
            navs.finish_response("n-b1a-rev1", "https://site.test/b", true),
            None
        );

        assert_eq!(
            navs.note_sent("n-b1a-rev2", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-b1a-rev2", "https://site.test/b", false);
        navs.note_paused("n-b1a-rev2", "https://site.test/b", true);
        assert_eq!(
            navs.note_sent("n-b1a-rev2", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        assert_eq!(
            navs.finish_response("n-b1a-rev2", "https://site.test/b", true),
            None
        );

        // Repro B1(b): same-URL rewrite `/a -> /b`, 302 `/b`, ungated Hop 2 `/b`
        // reports exactly one ungated hop (never `None`):
        // - real Chrome (`redirectResponse.url == "/a"`, trace-identical to `n-ung1-rev2-f`):
        //   deferred `UngatedHop("/a")` on `finish_response`;
        // - synthetic (`redirectResponse.url == "/b"`): proves Hop 1 rewrite,
        //   reports exact `UngatedHop("/b")` on `finish_response`.
        assert_eq!(
            navs.note_sent("n-b1b-chrome", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-b1b-chrome", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-b1b-chrome", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        assert_eq!(
            navs.finish_response("n-b1b-chrome", "https://site.test/b", true),
            Some(UngatedHop {
                url: "https://site.test/a".to_owned(),
                method: "GET".to_owned(),
            })
        );

        let bb = redirect_hop("https://site.test/b", "https://site.test/b", 302, true);
        assert_eq!(
            navs.note_sent("n-b1b-synth", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-b1b-synth", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-b1b-synth", "https://site.test/b", "GET", Some(&bb)),
            None
        );
        assert_eq!(
            navs.finish_response("n-b1b-synth", "https://site.test/b", true),
            Some(UngatedHop {
                url: "https://site.test/b".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // Repro B2: `/a -> /b (rw) -> 302 /b (gated) -> 302 /c (ungated)`
        // emits zero false positives on `/a` or `/b` and detects ungated `/c`.
        assert_eq!(
            navs.note_sent("n-b2", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-b2", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-b2", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        navs.note_paused("n-b2", "https://site.test/b", true);
        assert_eq!(
            navs.note_sent("n-b2", "https://site.test/c", "GET", Some(&bc)),
            None
        );
        assert_eq!(
            navs.finish_response("n-b2", "https://site.test/c", true),
            Some(UngatedHop {
                url: "https://site.test/c".to_owned(),
                method: "GET".to_owned(),
            })
        );
    }

    // Repro B1(a): normal-order LIFO rewrite `/a -> /b`, 302 `/b` (and `/b#frag`),
    // gated Hop 2 `/b` -> zero ungated hops.
    #[rstest]
    #[case::plain("https://site.test/b")]
    #[case::with_fragment("https://site.test/b#frag")]
    fn same_url_rewrite_then_gated_redirect_reports_no_ungated_hop(#[case] hop2_url: &str) {
        let mut navs = GatedNavs::default();
        let redir = redirect_hop("https://site.test/a", hop2_url, 302, true);

        assert_eq!(
            navs.note_sent("n-b1a", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-b1a", "https://site.test/b", false);
        assert_eq!(navs.note_sent("n-b1a", hop2_url, "GET", Some(&redir)), None);
        navs.note_paused("n-b1a", "https://site.test/b", true);
        assert_eq!(
            navs.finish_response("n-b1a", "https://site.test/b", true),
            None
        );
    }

    #[test]
    fn chained_same_url_rewrites_and_ambiguous_prior_transitions_conserve_counts() {
        let mut navs = GatedNavs::default();
        let ab = redirect_hop("https://site.test/a", "https://site.test/b", 302, true);
        let bc = redirect_hop("https://site.test/b", "https://site.test/c", 302, true);
        let cd = redirect_hop("https://site.test/c", "https://site.test/d", 302, true);

        // C1: chained same-URL rewrites `/a -> /b (rw) -> 302 /b -> /c (rw) -> 302 /c`.
        let run_chained_prefix = |navs: &mut GatedNavs, id: &str| {
            assert_eq!(navs.note_sent(id, "https://site.test/a", "GET", None), None);
            navs.note_paused(id, "https://site.test/b", false);
            assert_eq!(
                navs.note_sent(id, "https://site.test/b", "GET", Some(&ab)),
                None
            );
            navs.note_paused(id, "https://site.test/c", true);
            assert_eq!(
                navs.note_sent(id, "https://site.test/c", "GET", Some(&bc)),
                None
            );
        };
        run_chained_prefix(&mut navs, "n-c1a");
        navs.note_paused("n-c1a", "https://site.test/c", true);
        assert_eq!(
            navs.finish_response("n-c1a", "https://site.test/c", true),
            None
        );

        run_chained_prefix(&mut navs, "n-c1b");
        navs.note_paused("n-c1b", "https://site.test/c", true);
        assert_eq!(
            navs.note_sent("n-c1b", "https://site.test/d", "GET", Some(&cd)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c1b", "https://site.test/d", true),
            Some(UngatedHop {
                url: "https://site.test/d".to_owned(),
                method: "GET".to_owned(),
            })
        );

        run_chained_prefix(&mut navs, "n-c1c");
        assert_eq!(
            navs.finish_response("n-c1c", "https://site.test/c", true),
            Some(UngatedHop {
                url: "https://site.test/a".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // C2: same-URL rewrite starting at Hop 2 (`/0 -> /a -> /b (rw) -> 302 /b -> 302 /c`).
        let zero_a = redirect_hop("https://site.test/0", "https://site.test/a", 302, true);
        assert_eq!(
            navs.note_sent("n-c2", "https://site.test/0", "GET", None),
            None
        );
        navs.note_paused("n-c2", "https://site.test/0", false);
        assert_eq!(
            navs.note_sent("n-c2", "https://site.test/a", "GET", Some(&zero_a)),
            None
        );
        navs.note_paused("n-c2", "https://site.test/b", true);
        assert_eq!(
            navs.note_sent("n-c2", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        navs.note_paused("n-c2", "https://site.test/b", true);
        assert_eq!(
            navs.note_sent("n-c2", "https://site.test/c", "GET", Some(&bc)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c2", "https://site.test/c", true),
            Some(UngatedHop {
                url: "https://site.test/c".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // C3 & C4: `AmbiguousPrior` resolved by Hop 2 LIFO rewrite (`n-c3`) or
        // local `Fetch.fulfillRequest` (`from_network: false`, `n-c4`) -> None.
        assert_eq!(
            navs.note_sent("n-c3", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-c3", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-c3", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        navs.note_paused("n-c3", "https://site.test/b-rw", true);
        assert_eq!(
            navs.finish_response("n-c3", "https://site.test/b", true),
            None
        );

        assert_eq!(
            navs.note_sent("n-c4", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-c4", "https://site.test/b", false);
        assert_eq!(
            navs.note_sent("n-c4", "https://site.test/b", "GET", Some(&ab)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c4", "https://site.test/b", false),
            None
        );
    }

    #[test]
    fn fifo_monotonicity_and_deferred_prior_emission_across_three_hops() {
        let mut navs = GatedNavs::default();

        // C5: ungated Hop 1 (`POST`) -> reversed gated Hop 2 (`redirected: false`)
        // -> ungated Hop 3 (`GET`) emits both `/1` (at Hop 3 redirect) and `/3` (at finish).
        let r12 = redirect_hop("https://site.test/1", "https://site.test/2", 302, true);
        let r23 = redirect_hop("https://site.test/2", "https://site.test/3", 302, true);
        assert_eq!(
            navs.note_sent("n-c5", "https://site.test/1", "POST", None),
            None
        );
        navs.note_paused("n-c5", "https://site.test/2", false);
        assert_eq!(
            navs.note_sent("n-c5", "https://site.test/2", "GET", Some(&r12)),
            None
        );
        assert_eq!(
            navs.note_sent("n-c5", "https://site.test/3", "GET", Some(&r23)),
            Some(UngatedHop {
                url: "https://site.test/1".to_owned(),
                method: "POST".to_owned(),
            })
        );
        assert_eq!(
            navs.finish_response("n-c5", "https://site.test/3", true),
            Some(UngatedHop {
                url: "https://site.test/3".to_owned(),
                method: "GET".to_owned(),
            })
        );

        // C6: FIFO monotonicity — `note_paused("/a", true)` must not jump ahead of
        // pending `("/x", true)` on Hop 2 (`/a`), preventing stale leaks across a
        // cached Hop 3 into ungated Hop 4 (`/d`).
        let zero_a = redirect_hop("https://site.test/0", "https://site.test/a", 302, true);
        let self_a = redirect_hop("https://site.test/a", "https://site.test/a", 302, true);
        let cached_ad = redirect_hop("https://site.test/a", "https://site.test/d", 302, false);
        assert_eq!(
            navs.note_sent("n-c6", "https://site.test/0", "GET", None),
            None
        );
        navs.note_paused("n-c6", "https://site.test/0", false);
        assert_eq!(
            navs.note_sent("n-c6", "https://site.test/a", "GET", Some(&zero_a)),
            None
        );
        navs.note_paused("n-c6", "https://site.test/x", true);
        navs.note_paused("n-c6", "https://site.test/a", true);
        assert_eq!(
            navs.note_sent("n-c6", "https://site.test/a", "GET", Some(&self_a)),
            None
        );
        assert_eq!(
            navs.note_sent("n-c6", "https://site.test/d", "GET", Some(&cached_ad)),
            None
        );
        assert_eq!(
            navs.finish_response("n-c6", "https://site.test/d", true),
            Some(UngatedHop {
                url: "https://site.test/d".to_owned(),
                method: "GET".to_owned(),
            })
        );
    }
}
