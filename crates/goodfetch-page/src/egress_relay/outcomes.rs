//! Bounded per-authority tracking (`ByAuthority`) and upstream proxy outcomes
//! (`Outcomes`) kept by a Session's egress and proxy relays.

use std::collections::VecDeque;

use crate::sync::{Mutex, MutexGuard};

use super::head;
use super::serve::Met;

/// The most authorities a relay keeps what its connections met for.
const KEPT_OUTCOMES: usize = 64;

/// `url`'s host and port, as the relay keys its refusals.
pub(crate) fn authority_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = match url.host()? {
        url::Host::Ipv6(address) => address.to_string(),
        host => host.to_string(),
    };
    Some(head::authority(&host, url.port_or_known_default()?))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// The latest value of each authority a relay's connections asked for, at
/// most [`KEPT_OUTCOMES`], the oldest dropped first (STYLE.md: every buffer
/// is bounded).
pub(crate) struct ByAuthority<T>(Mutex<VecDeque<(String, T)>>);

impl<T> Default for ByAuthority<T> {
    fn default() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }
}

impl<T: Clone> ByAuthority<T> {
    /// Keeps `value` as `authority`'s latest.
    pub(crate) fn keep(&self, authority: &str, value: T) {
        let mut kept = lock(&self.0);
        kept.retain(|(kept, _)| kept != authority);
        if kept.len() >= KEPT_OUTCOMES {
            kept.pop_front();
        }
        kept.push_back((authority.to_owned(), value));
    }

    /// Forgets `authority`'s value.
    pub(crate) fn forget(&self, authority: &str) {
        lock(&self.0).retain(|(kept, _)| kept != authority);
    }

    /// `authority`'s latest value.
    pub(crate) fn get(&self, authority: &str) -> Option<T> {
        lock(&self.0)
            .iter()
            .find(|(kept, _)| kept == authority)
            .map(|(_, value)| value.clone())
    }
}

/// What a Session's relays met on their connections to its upstream proxy,
/// by the authority each connection asked for: whether it reached no proxy,
/// whether the proxy refused the Session's credentials, and whether the
/// relay answered it itself, which a request's proxy failures are read
/// from (deep review finding 577-5).
#[derive(Default)]
pub(crate) struct Outcomes(ByAuthority<Met>);

impl Outcomes {
    /// Keeps `met`, the latest connection's to `authority`.
    pub(crate) fn record(&self, authority: &str, met: Met) {
        self.0.keep(authority, met);
    }

    /// What the latest connection for `url` met, none when no connection
    /// for its authority met the proxy.
    fn of(&self, url: &str) -> Option<Met> {
        self.0.get(&authority_of(url)?)
    }

    /// Whether the latest connection for `url` reached no proxy.
    pub(crate) fn unreachable(&self, url: &str) -> bool {
        self.of(url) == Some(Met::Unreachable)
    }

    /// Whether the proxy refused the credentials on the latest connection
    /// for `url`.
    pub(crate) fn refused(&self, url: &str) -> bool {
        self.of(url) == Some(Met::CredentialsRefused)
    }

    /// Whether the relay answered the latest connection for `url` itself:
    /// a proxy it could not reach, or one that refused what it asked.
    pub(crate) fn answered(&self, url: &str) -> bool {
        self.of(url).is_some_and(|met| met != Met::Reached)
    }
}
