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

#[derive(Clone, Debug)]
struct SentHop {
    url: String,
    method: String,
    /// Whether this hop was opened by a `Network.requestWillBeSent` carrying
    /// `redirectResponse` (`redirect.is_some()`).
    redirected: bool,
    paused: bool,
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

fn is_http_or_https(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn normalize_hop_url(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Whether an exact-URL pause at `pause_redirected` may credit a hop at
/// `hop_redirected`: a redirect-stage pause (`pause_redirected == true`) never
/// credits an initial hop (`hop_redirected == false`), while a redirect hop may
/// match either stage (e.g. after an unpaused HSTS or ungated prior hop where
/// Chrome omits `redirectedRequestId`).
fn exact_pause_matches(hop_redirected: bool, pause_redirected: bool) -> bool {
    hop_redirected || !pause_redirected
}

fn consume_pending_exact(
    pending: &mut VecDeque<PendingPause>,
    url: &str,
    hop_redirected: bool,
) -> bool {
    let norm = normalize_hop_url(url);
    if let Some(pos) = pending.iter().position(|candidate| {
        candidate.url == norm && exact_pause_matches(hop_redirected, candidate.redirected)
    }) {
        pending.remove(pos);
        true
    } else {
        false
    }
}

/// Consumes a same-stage pending pause whose URL differs from the sent hop
/// (such as a lent library's LIFO `Fetch.continueRequest({ url: rewritten })`,
/// where Chrome still reports the original URL on `Network.responseReceived`
/// and `redirectResponse`), without stealing an exact-URL pause reserved for
/// `next_url` on a reversed redirect.
fn consume_pending_rewrite(
    pending: &mut VecDeque<PendingPause>,
    hop_redirected: bool,
    next_url: Option<&str>,
) -> bool {
    let next_norm = next_url.map(normalize_hop_url);
    let pos = pending.iter().enumerate().position(|(idx, candidate)| {
        if candidate.redirected != hop_redirected {
            return false;
        }
        let Some(next) = next_norm else {
            return true;
        };
        candidate.url != next
            || pending
                .iter()
                .enumerate()
                .any(|(other_idx, other)| other_idx != idx && other.url == next)
    });
    if let Some(pos) = pos {
        pending.remove(pos);
        true
    } else {
        false
    }
}

/// Bounded per-`networkId` URL- and hop-stage-attributed tracker comparing
/// `Network.requestWillBeSent` hops against `Fetch.requestPaused` request-stage
/// pauses, handling out-of-order events, non-network HSTS/cache hops,
/// self-redirects, and LIFO URL rewrites without cross-hop misattribution.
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
            if let Some(current) = entry.current.as_mut()
                && !current.paused
                && current.url == norm
                && exact_pause_matches(current.redirected, redirected)
            {
                current.paused = true;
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
        let mut ungated = None;
        if let Some(hop) = redirect {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let prior = entry.current.take();
                if is_http_or_https(&hop.url) {
                    let was_paused = match prior.as_ref() {
                        Some(sent) => {
                            sent.paused
                                || consume_pending_exact(
                                    &mut entry.pending_pauses,
                                    &hop.url,
                                    sent.redirected,
                                )
                                || consume_pending_rewrite(
                                    &mut entry.pending_pauses,
                                    sent.redirected,
                                    Some(norm),
                                )
                        }
                        None => consume_pending_exact(&mut entry.pending_pauses, &hop.url, true),
                    };
                    if hop.from_network && !was_paused {
                        ungated = Some(UngatedHop {
                            url: hop.url.clone(),
                            method: prior.map_or_else(|| "GET".to_owned(), |sent| sent.method),
                        });
                    }
                }
            } else if hop.from_network && is_http_or_https(&hop.url) {
                ungated = Some(UngatedHop {
                    url: hop.url.clone(),
                    method: "GET".to_owned(),
                });
            }
        }
        let next_redirected = redirect.is_some();
        if is_http_or_https(norm) {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let paused =
                    consume_pending_exact(&mut entry.pending_pauses, norm, next_redirected);
                entry.current = Some(SentHop {
                    url: norm.to_owned(),
                    method: method.to_owned(),
                    redirected: next_redirected,
                    paused,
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
                            paused: false,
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
    /// `Network.responseReceived`, returning an [`UngatedHop`] when the
    /// response came from the network over HTTP(S) without passing
    /// interception.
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
        match removed {
            Some(mut entry) => {
                let was_paused = match entry.current.as_ref() {
                    Some(sent) => {
                        sent.paused
                            || consume_pending_exact(
                                &mut entry.pending_pauses,
                                url,
                                sent.redirected,
                            )
                            || consume_pending_rewrite(
                                &mut entry.pending_pauses,
                                sent.redirected,
                                None,
                            )
                    }
                    None => {
                        consume_pending_exact(&mut entry.pending_pauses, url, true)
                            || consume_pending_rewrite(&mut entry.pending_pauses, false, None)
                    }
                };
                if was_paused {
                    None
                } else {
                    Some(UngatedHop {
                        url: url.to_owned(),
                        method: entry
                            .current
                            .map_or_else(|| "GET".to_owned(), |sent| sent.method),
                    })
                }
            }
            None => Some(UngatedHop {
                url: url.to_owned(),
                method: "GET".to_owned(),
            }),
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

        // (a) Ungated Hop 1 -> 302 -> reversed gated Hop 2 reports ONLY Hop 1, not Hop 2
        // (both when Hop 2 carries `redirected: true` and when Chrome omits
        // `redirectedRequestId` after an unpaused Hop 1).
        let assert_ungated_hop1_reversed_hop2 =
            |navs: &mut GatedNavs, id: &str, hop2_redir: bool| {
                assert_eq!(
                    navs.note_sent(id, "https://site.test/hop1", "POST", None),
                    None
                );
                navs.note_paused(id, "https://site.test/hop2", hop2_redir);
                assert_eq!(
                    navs.note_sent(
                        id,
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
                        method: "POST".to_owned(),
                    })
                );
                assert_eq!(
                    navs.finish_response(id, "https://site.test/hop2", true),
                    None
                );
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
}
