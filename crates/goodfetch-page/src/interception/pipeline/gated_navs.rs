//! Bounded per-navigation tracker detecting main-frame HTTP(S) hops that
//! reached the network without passing `Fetch.requestPaused` interception on
//! a gated page (ADRs 0047, 0089; issues #720, #775).

use std::collections::BTreeMap;

use crate::cdp::RedirectHop;

/// Maximum number of gated main-frame navigation trackers retained per page
/// (STYLE.md: every buffer is bounded).
const GATED_NAV_LIMIT: usize = 64;

/// An HTTP(S) main-frame navigation hop on a gated page that reached the
/// network without passing interception (ADRs 0047, 0089; issues #720, #775).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UngatedHop {
    pub(super) url: String,
    pub(super) method: String,
}

#[derive(Clone, Debug)]
struct TrackedNav {
    sent_hops: u16,
    paused_hops: u16,
    method: String,
}

fn is_http_or_https(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// Bounded per-`networkId` hop counter comparing `Network.requestWillBeSent`
/// hops against `Fetch.requestPaused` request-stage hops.
#[derive(Default)]
pub(super) struct GatedNavs {
    entries: BTreeMap<String, TrackedNav>,
}

impl GatedNavs {
    /// Notes a Request-stage `Fetch.requestPaused` for main-frame document
    /// `network_id`.
    pub(super) fn note_paused(&mut self, network_id: &str, method: &str) {
        if let Some(entry) = self.entries.get_mut(network_id) {
            entry.paused_hops = entry.paused_hops.saturating_add(1);
            return;
        }
        if self.entries.len() >= GATED_NAV_LIMIT {
            self.entries.pop_first();
        }
        self.entries.insert(
            network_id.to_owned(),
            TrackedNav {
                sent_hops: 0,
                paused_hops: 1,
                method: method.to_owned(),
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
        if let Some(hop) = redirect
            && let Some(entry) = self.entries.get_mut(network_id)
        {
            if hop.from_network && is_http_or_https(&hop.url) && entry.paused_hops < entry.sent_hops
            {
                ungated = Some(UngatedHop {
                    url: hop.url.clone(),
                    method: entry.method.clone(),
                });
            }
            // Settle the prior hop (whether gated, ungated, or cache/internal)
            // before counting the redirected hop.
            entry.paused_hops = entry.paused_hops.max(entry.sent_hops);
        }
        if is_http_or_https(url) {
            if let Some(entry) = self.entries.get_mut(network_id) {
                entry.sent_hops = entry.sent_hops.saturating_add(1);
                method.clone_into(&mut entry.method);
            } else {
                if self.entries.len() >= GATED_NAV_LIMIT {
                    self.entries.pop_first();
                }
                self.entries.insert(
                    network_id.to_owned(),
                    TrackedNav {
                        sent_hops: 1,
                        paused_hops: 0,
                        method: method.to_owned(),
                    },
                );
            }
        } else if self
            .entries
            .get(network_id)
            .is_some_and(|entry| entry.paused_hops >= entry.sent_hops)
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
            Some(entry) if entry.paused_hops < entry.sent_hops => Some(UngatedHop {
                url: url.to_owned(),
                method: entry.method,
            }),
            Some(_) => None,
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
            navs.note_sent("n-ok", "https://site.test/ok", "GET", None),
            None
        );
        navs.note_paused("n-ok", "GET");
        assert_eq!(
            navs.finish_response("n-ok", "https://site.test/ok", true),
            None
        );

        // 2. Reversed order (`requestPaused` before `requestWillBeSent`, as in `CertifiedFakeCdp`).
        navs.note_paused("n-rev", "GET");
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
        navs.note_paused("n-mix", "GET");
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
        navs.note_paused("n-hsts", "GET");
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
}
