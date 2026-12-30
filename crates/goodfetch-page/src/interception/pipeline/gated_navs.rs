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
    paused: bool,
}

#[derive(Clone, Debug, Default)]
struct TrackedNav {
    current: Option<SentHop>,
    pending_pauses: VecDeque<String>,
}

fn is_http_or_https(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn normalize_hop_url(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn consume_pending(pending: &mut VecDeque<String>, url: &str) -> bool {
    let norm = normalize_hop_url(url);
    if let Some(pos) = pending.iter().position(|candidate| candidate == norm) {
        pending.remove(pos);
        true
    } else {
        false
    }
}

/// Bounded per-`networkId` URL-attributed hop tracker comparing
/// `Network.requestWillBeSent` hops against `Fetch.requestPaused` request-stage
/// pauses, handling out-of-order events, non-network HSTS/cache hops,
/// self-redirects, and URL rewrites without cross-hop misattribution.
#[derive(Default)]
pub(super) struct GatedNavs {
    entries: BTreeMap<String, TrackedNav>,
}

impl GatedNavs {
    /// Notes a Request-stage `Fetch.requestPaused` for main-frame document
    /// `network_id` at `url`.
    pub(super) fn note_paused(&mut self, network_id: &str, url: &str) {
        let norm = normalize_hop_url(url);
        if !is_http_or_https(norm) {
            return;
        }
        if let Some(entry) = self.entries.get_mut(network_id) {
            if let Some(current) = entry.current.as_mut()
                && !current.paused
                && current.url == norm
            {
                current.paused = true;
                return;
            }
            if entry.pending_pauses.len() >= PENDING_PAUSE_LIMIT {
                entry.pending_pauses.pop_front();
            }
            entry.pending_pauses.push_back(norm.to_owned());
            return;
        }
        if self.entries.len() >= GATED_NAV_LIMIT {
            self.entries.pop_first();
        }
        self.entries.insert(
            network_id.to_owned(),
            TrackedNav {
                current: None,
                pending_pauses: VecDeque::from([norm.to_owned()]),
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
        let mut ungated = None;
        if let Some(hop) = redirect {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let prior = entry.current.take();
                if hop.from_network && is_http_or_https(&hop.url) {
                    let was_paused = prior.as_ref().is_some_and(|sent| sent.paused)
                        || consume_pending(&mut entry.pending_pauses, &hop.url);
                    if !was_paused {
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
        let norm = normalize_hop_url(url);
        if is_http_or_https(norm) {
            if let Some(entry) = self.entries.get_mut(network_id) {
                let paused = consume_pending(&mut entry.pending_pauses, norm);
                entry.current = Some(SentHop {
                    url: norm.to_owned(),
                    method: method.to_owned(),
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
                let was_paused = entry.current.as_ref().is_some_and(|sent| sent.paused)
                    || consume_pending(&mut entry.pending_pauses, url);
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
        navs.note_paused("n-ok", "https://site.test/ok");
        assert_eq!(
            navs.finish_response("n-ok", "https://site.test/ok", true),
            None
        );

        // 2. Reversed order (`requestPaused` before `requestWillBeSent`, as in `CertifiedFakeCdp`).
        navs.note_paused("n-rev", "https://site.test/rev");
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
        navs.note_paused("n-mix", "https://site.test/gated1");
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
        navs.note_paused("n-hsts", "https://site.test/hsts");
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

        // (a) Ungated Hop 1 -> 302 -> reversed gated Hop 2 reports ONLY Hop 1, not Hop 2.
        assert_eq!(
            navs.note_sent("n-ung1-rev2", "https://site.test/hop1", "POST", None),
            None
        );
        navs.note_paused("n-ung1-rev2", "https://site.test/hop2");
        assert_eq!(
            navs.note_sent(
                "n-ung1-rev2",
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
            navs.finish_response("n-ung1-rev2", "https://site.test/hop2", true),
            None
        );

        // (b) HSTS `from_network: false` Hop 1 -> reversed gated Hop 2 reports None.
        assert_eq!(
            navs.note_sent("n-hsts-rev", "http://site.test/hsts", "GET", None),
            None
        );
        navs.note_paused("n-hsts-rev", "https://site.test/hsts");
        assert_eq!(
            navs.note_sent(
                "n-hsts-rev",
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
            navs.finish_response("n-hsts-rev", "https://site.test/hsts", true),
            None
        );

        // (c) Library LIFO URL rewrite `/a -> /b`: normal & reversed, final & redirected.
        // Final normal order:
        assert_eq!(
            navs.note_sent("n-rw-norm", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-rw-norm", "https://site.test/b");
        assert_eq!(
            navs.finish_response("n-rw-norm", "https://site.test/b", true),
            None
        );
        // Final reversed order:
        navs.note_paused("n-rw-rev", "https://site.test/b");
        assert_eq!(
            navs.note_sent("n-rw-rev", "https://site.test/a", "GET", None),
            None
        );
        assert_eq!(
            navs.finish_response("n-rw-rev", "https://site.test/b", true),
            None
        );
        // Redirected after library rewrite (`/a` rewritten to `/b`, which 302s to `/c`):
        assert_eq!(
            navs.note_sent("n-rw-redir", "https://site.test/a", "GET", None),
            None
        );
        navs.note_paused("n-rw-redir", "https://site.test/b");
        navs.note_paused("n-rw-redir", "https://site.test/c");
        assert_eq!(
            navs.note_sent(
                "n-rw-redir",
                "https://site.test/c",
                "GET",
                Some(&RedirectHop {
                    url: "https://site.test/b".to_owned(),
                    status: 302,
                    location: Some("https://site.test/c".to_owned()),
                    from_network: true,
                }),
            ),
            None
        );
        assert_eq!(
            navs.finish_response("n-rw-redir", "https://site.test/c", true),
            None
        );

        // (d) Self-redirect `/same -> /same` gated Hop 1 + reversed gated Hop 2 -> None.
        assert_eq!(
            navs.note_sent("n-self", "https://site.test/same", "GET", None),
            None
        );
        navs.note_paused("n-self", "https://site.test/same");
        navs.note_paused("n-self", "https://site.test/same");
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
