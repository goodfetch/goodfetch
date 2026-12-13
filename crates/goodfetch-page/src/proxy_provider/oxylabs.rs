//! The `oxylabs` Proxy provider adapter: Oxylabs' Residential Proxies
//! entry. Its sticky username is
//! `customer-<account>[-cc-<CC>]-sessid-<session>-sesstime-<minutes>` by
//! default, or `…-sessid_oneip-<session>…` when `sticky_ip_lock` is enabled
//! so the Session fails closed if its assigned exit peer goes offline; the
//! country is upper-cased and the lifetime is in whole minutes, at most 1,440
//! (24 hours), its longest. Its failures come as `X-Error-Description`
//! (Oxylabs' response codes).

use std::time::Duration;

use goodfetch_protocol::page::proxy::{CountryCode, ProxyKind, ProxyProviderConfiguration};

use super::failure::{ProviderAnswer, ProviderFailure, Unrecognized};
use super::{Offer, ProxyProvider, Sticky, account, hosted, sticky_session};

/// The adapter's name, as `proxy.provider` takes it.
pub(super) const NAME: &str = "oxylabs";

/// Oxylabs' Residential Proxies entry.
const PUBLIC: &str = "http://pr.oxylabs.io:7777";

/// The longest `sesstime` Oxylabs takes.
const LONGEST: Duration = Duration::from_hours(24);

/// The `oxylabs` adapter of one account.
pub(super) struct Oxylabs {
    offer: Offer,
    customer: String,
    sticky_ip_lock: bool,
}

impl Oxylabs {
    /// The adapter of `configuration`'s account, its proxy user.
    ///
    /// # Errors
    ///
    /// What is missing, for `setting_invalid`.
    pub(super) fn new(configuration: &ProxyProviderConfiguration) -> Result<Self, String> {
        let customer = account(configuration, NAME, "the proxy user's name")?;
        Ok(Self {
            offer: hosted(configuration, PUBLIC, &[(ProxyKind::Residential, LONGEST)]),
            customer,
            sticky_ip_lock: configuration.sticky_ip_lock,
        })
    }
}

impl ProxyProvider for Oxylabs {
    fn offer(&self) -> &Offer {
        &self.offer
    }

    fn username(&self, sticky: &Sticky<'_>) -> Option<String> {
        let country = sticky
            .country
            .map(|country| format!("-cc-{}", CountryCode::as_str(country).to_ascii_uppercase()))
            .unwrap_or_default();
        let lifetime = sticky
            .lifetime
            .as_ref()
            .map(|minutes| format!("-sesstime-{minutes}"))
            .unwrap_or_default();
        let session_flag = if self.sticky_ip_lock {
            "sessid_oneip"
        } else {
            "sessid"
        };
        Some(format!(
            "customer-{}{country}-{session_flag}-{}{lifetime}",
            self.customer,
            sticky_session(sticky.session)
        ))
    }

    /// Whole minutes, rounded up, at least one.
    fn format_lifetime(&self, lifetime: Duration) -> String {
        lifetime.as_secs().div_ceil(60).max(1).to_string()
    }
}

/// Oxylabs' failure in `answer` (ADR 0127's translation point).
pub(super) fn failure(answer: &ProviderAnswer) -> ProviderFailure {
    let description = answer
        .header("x-error-description")
        .map(str::to_ascii_lowercase);
    match description.as_deref() {
        Some(text) if text.contains("authentication") => ProviderFailure::BadCredentials,
        Some(text) if text.contains("traffic limit") => ProviderFailure::QuotaExhausted,
        Some(text) if text.contains("session") => ProviderFailure::StickySessionExpired,
        Some(text) if answer.status == 502 && is_peer_offline(text) => {
            ProviderFailure::StickySessionExpired
        }
        None if answer.status == 407 => ProviderFailure::BadCredentials,
        text => ProviderFailure::Unrecognized(Unrecognized::new(
            NAME,
            format!("{} {}", answer.status, text.unwrap_or("-")),
        )),
    }
}

/// Whether an Oxylabs `502` `X-Error-Description` (already lower-cased)
/// reports an offline or unavailable residential exit peer, such as under
/// `-sessid_oneip-` hard IP-lock.
fn is_peer_offline(text: &str) -> bool {
    let names_peer =
        text.contains("exit node") || text.contains("exit-node") || text.contains("peer");
    let peer_gone = text.contains("offline")
        || text.contains("unavailable")
        || text.contains("not found")
        || text.contains("disconnected")
        || text.contains("not available")
        || (text.contains("no ") && text.contains("available"));
    names_peer && peer_gone
}
