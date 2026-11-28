//! The cookies of a Session's own HTTP transport (RFC 6265; ADR 0021;
//! issue 1605): each Session that sends its HTTP itself keeps one jar, so
//! a cookie a hop's answer sets is sent by the Session's later hops, a
//! redirect's next hop first, and by no other Session's. A Session that
//! may move to the browser keeps its cookies in its browser context
//! instead, which browser-fetch sends from (`transports`).
//!
//! The storage model is `cookie_store`'s: the domain and path a cookie is
//! set for, `Secure`, its expiry. The jar adds what a browser adds: a
//! cookie whose `Domain` is a public suffix is kept for its own host alone
//! when the host is that suffix, and dropped otherwise, so no site sets a
//! cookie for every site of `.com`; and it is bounded as a browser's is
//! (STYLE.md, bounded memory), a `Set-Cookie` past [`MAX_SIZE`] bytes or
//! past [`MAX_COOKIES`] kept being dropped.
#![expect(
    clippy::disallowed_types,
    reason = "a jar and the table of jars are each read or written in one step, never across an `.await` or under another lock, so there is no lock order to test under loom (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use cookie_store::{Cookie, RawCookie};
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::page::SessionId;
use url::Url;

use crate::driver::{Hop, Reuse, Sending, Sent, Transport};
use crate::headers::Headers;

/// The longest `Set-Cookie` value kept, in bytes: RFC 6265bis's limit on a
/// cookie's name and value, which browsers apply.
const MAX_SIZE: usize = 4096;

/// The most cookies one jar keeps: Chrome's own bound on a profile's jar
/// is of this order.
const MAX_COOKIES: usize = 3000;

/// Uniquely identifies one stored cookie in a jar: `(domain, path, name)`.
type CookieKey = (String, String, String);

/// A stored cookie together with its expiry time (UTC nanoseconds since the
/// Unix epoch), judged exclusively against the Run's [`Clock`] rather than
/// `cookie_store`'s internal system clock (ADR 0059; issue 2537).
struct Stored {
    cookie: Cookie<'static>,
    /// `None` for a session cookie; `Some(at)` for a persistent cookie whose
    /// expiry is `at` (expired when `at <= now`).
    expires_nanos: Option<i128>,
}

impl Stored {
    fn is_expired(&self, now_nanos: i128) -> bool {
        self.expires_nanos.is_some_and(|at| at <= now_nanos)
    }
}

/// One Session's cookie jar, reading time solely through its [`Clock`].
pub(crate) struct Jar {
    clock: Clock,
    cookies: Mutex<BTreeMap<CookieKey, Stored>>,
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "Debug reports only the cookie count, never secrets or clock details (STYLE.md, secrets)"
)]
impl fmt::Debug for Jar {
    /// How many cookies it holds, never one of them (STYLE.md, secrets).
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self
            .cookies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("Jar")
            .field("cookies", &held)
            .finish()
    }
}

impl Jar {
    /// An empty jar reading time on `clock`.
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            clock,
            cookies: Mutex::new(BTreeMap::new()),
        }
    }

    /// The `Cookie` header a request to `url` carries: the jar's cookies
    /// that match it and have not expired on [`Self::clock`], those of the
    /// longest path first, then by name; none when none matches.
    pub(crate) fn cookie(&self, url: &Url) -> Option<String> {
        let now = now_nanos(&self.clock);
        let jar = self.cookies.lock().unwrap_or_else(PoisonError::into_inner);
        let mut matching: Vec<(usize, &str, &str)> = jar
            .values()
            .filter(|stored| !stored.is_expired(now) && stored.cookie.matches(url))
            .map(|stored| {
                (
                    stored.cookie.path().map_or(0, str::len),
                    stored.cookie.name(),
                    stored.cookie.value(),
                )
            })
            .collect();
        matching.sort_by(|(path, name, _), (other_path, other_name, _)| {
            other_path.cmp(path).then(name.cmp(other_name))
        });
        let pairs: Vec<String> = matching
            .into_iter()
            .map(|(_, name, value)| format!("{name}={value}"))
            .collect();
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }

    /// Keeps the cookies the answer from `url` sets in `headers`: one a
    /// browser would refuse is dropped, and every `Max-Age` or `Expires`
    /// check reads [`Self::clock`].
    pub(crate) fn keep(&self, url: &Url, headers: &Headers) {
        let now = now_nanos(&self.clock);
        let mut jar = self.cookies.lock().unwrap_or_else(PoisonError::into_inner);
        for value in headers.all("set-cookie") {
            if value.len() > MAX_SIZE {
                continue;
            }
            let Ok(mut raw) = RawCookie::parse(value) else {
                continue;
            };
            if let Some(domain) = raw.domain().map(|domain| {
                domain
                    .trim_start_matches('.')
                    .trim_end_matches('.')
                    .to_ascii_lowercase()
            }) && psl::domain_str(&domain).is_none()
                && !domain.is_empty()
            {
                // A public suffix: the host's own cookie when the host is
                // that suffix, no cookie otherwise (RFC 6265 §5.3 step 5).
                let host = url.host_str().map(|host| host.trim_end_matches('.'));
                if host != Some(domain.as_str()) {
                    continue;
                }
                raw.unset_domain();
            }
            let expires_nanos = expiry_of(&raw, now);
            // Strip Max-Age and Expires before handing to `cookie_store` so
            // `try_from_raw_cookie` never reads the system clock for Max-Age.
            raw.set_max_age(None);
            raw.unset_expires();
            // A cookie the storage model refuses, such as one for another
            // domain, is no cookie.
            let Ok(cookie) = Cookie::try_from_raw_cookie(&raw, url) else {
                continue;
            };
            let key = (
                String::from(&cookie.domain),
                cookie.path.to_string(),
                cookie.name().to_owned(),
            );
            if expires_nanos.is_some_and(|at| at <= now) {
                jar.remove(&key);
                continue;
            }
            if !make_room(&mut jar, &key, now) {
                continue;
            }
            jar.insert(
                key,
                Stored {
                    cookie: cookie.into_owned(),
                    expires_nanos,
                },
            );
        }
    }
}

/// Current wall time on `clock`, in UTC nanoseconds since the Unix epoch.
fn now_nanos(clock: &Clock) -> i128 {
    clock.timestamp().as_nanosecond()
}

/// Expiry time of `raw` on a clock at `now_nanos` (RFC 6265 §5.3 step 3):
/// `Max-Age` takes precedence over `Expires`; neither means session-only.
fn expiry_of(raw: &RawCookie<'_>, now_nanos: i128) -> Option<i128> {
    if let Some(max_age) = raw.max_age() {
        let delta = max_age.whole_nanoseconds();
        return Some(if delta <= 0 {
            i128::MIN
        } else {
            now_nanos.saturating_add(delta)
        });
    }
    raw.expires_datetime()
        .map(cookie_store::CookieExpiration::from)
        .and_then(|expiration| match expiration {
            cookie_store::CookieExpiration::AtUtc(at) => Some(at.unix_timestamp_nanos()),
            cookie_store::CookieExpiration::SessionEnd => None,
        })
}

/// Whether `jar` may take `key`: it holds it already, or holds fewer than
/// [`MAX_COOKIES`] once those expired at `now_nanos` are dropped, which a
/// full jar does first.
fn make_room(jar: &mut BTreeMap<CookieKey, Stored>, key: &CookieKey, now_nanos: i128) -> bool {
    if jar.contains_key(key) || jar.len() < MAX_COOKIES {
        return true;
    }
    jar.retain(|_, stored| !stored.is_expired(now_nanos));
    jar.len() < MAX_COOKIES
}

/// The jars of a Run's Sessions that send their HTTP themselves, each
/// made at its Session's first hop and dropped as the Session retires.
#[derive(Debug)]
pub(crate) struct Jars {
    clock: Clock,
    by_session: Mutex<BTreeMap<SessionId, Arc<Jar>>>,
}

impl Jars {
    /// Empty jar table whose jars read time on `clock`.
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            clock,
            by_session: Mutex::new(BTreeMap::new()),
        }
    }

    /// The jar of `session`, empty at its first use.
    pub(crate) fn of(&self, session: &SessionId) -> Arc<Jar> {
        Arc::clone(
            self.by_session
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(session.clone())
                .or_insert_with(|| Arc::new(Jar::new(self.clock))),
        )
    }

    /// Drops the jar of `session`, retired: its cookies end with it.
    pub(crate) fn forget(&self, session: &SessionId) {
        self.by_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
    }
}

/// A transport as one Session sends on it: each hop presents the
/// Session's cookies after the transport's own headers, where the browser
/// places `Cookie`, and each answer's cookies are kept in its jar.
pub(crate) struct WithJar {
    pub(crate) transport: Arc<dyn Transport>,
    pub(crate) jar: Arc<Jar>,
}

impl Transport for WithJar {
    fn tier(&self) -> FetchTier {
        self.transport.tier()
    }

    fn proxy(&self) -> Option<Url> {
        self.transport.proxy()
    }

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let sent = self.transport.send(hop, reuse).await?;
            self.jar.keep(&hop.url, &sent.headers);
            Ok(sent)
        })
    }

    fn presents(&self, url: &Url) -> Headers {
        let mut headers = self.transport.presents(url);
        if let Some(cookie) = self.jar.cookie(url) {
            headers.push("cookie", cookie);
        }
        headers
    }

    fn sign(&self, url: &Url) -> Option<goodfetch_engine::request_signing::SignedHeaders> {
        self.transport.sign(url)
    }
}

#[cfg(test)]
mod tests;
