//! Pure decision rules and runtime helpers for logged-in Session isolation
//! behind `session_credentials` (ADRs 0033, 0042 and 0056; issue 850).
//!
//! Every rule here fails closed:
//! - Each of the four Session sources ([`SessionLoginSource`]: Secret, Import,
//!   Profile directory, Borrowed browser) monotonically marks a Session logged
//!   in for these rules.
//! - Without explicit `session_credentials` approval for a non-first-party
//!   Plugin AND domain (exact or subdomain boundary, canonicalized via
//!   [`host_name`], failing closed on empty/invalid hosts), third-party
//!   Plugins cannot reach logged-in requests, pages, responses, or supply a
//!   browser for that Session.
//! - Without that approval, a third-party proxy carries a logged-in Session's
//!   requests only inside a TLS tunnel (`https://` / `wss://`); plain-HTTP
//!   (`http://`) and plain-WebSocket (`ws://`) requests are refused with
//!   `proxy_requires_tls` without being sent through or around the proxy.
//! - Page-stage Hook `page.set_cookie` calls on a logged-in Session are always
//!   refused (`plugin_call_back_refused`), even when `session_credentials` is
//!   approved, so no Plugin can switch a Session into another account.
//! - No Plugin answer may disable certificate checks or add a trusted
//!   certificate authority.

use std::collections::BTreeSet;
use std::fmt;
use std::net::IpAddr;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::plugin::Grant;
use goodfetch_protocol::plugin::approvals::{
    Approvals, Origin, PLUGIN_PERMISSION_USED, PROXY_REQUIRES_TLS, Permission,
    ProxyRequiresTlsDetails, fix,
};
use goodfetch_protocol::run::RunId;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::json;

use super::permission_denied;
use crate::audit::{AuditLog, Origin as AuditOrigin};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::host_name;
use crate::sync::{AtomicBool, Mutex, Ordering, StateOwner};

/// One of the four Session sources that makes a Session logged in for
/// `session_credentials` isolation (ADRs 0033 and 0056).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionLoginSource {
    /// A Secret typed or inserted into the Session (`session.http_credentials`,
    /// `locator.fill` / `locator.press_sequentially` with a Secret placeholder,
    /// `secret_headers`, or `json_secrets`).
    Secret,
    /// Imported session state (`state_file`, `cookie_header`,
    /// `installed_browser`, or `saved_identity`, including on `run.resume`).
    Import,
    /// A Profile directory (`profile_directory`, counts as logged in to every
    /// site per ADR 0056).
    ProfileDirectory,
    /// A Borrowed browser (`running_browser`, `cdp_url`, or `client_browser`,
    /// counts as logged in to every site per ADR 0056).
    BorrowedBrowser,
}

impl SessionLoginSource {
    /// Every logged-in Session source.
    pub const ALL: [Self; 4] = [
        Self::Secret,
        Self::Import,
        Self::ProfileDirectory,
        Self::BorrowedBrowser,
    ];

    /// Its canonical `snake_case` name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Import => "import",
            Self::ProfileDirectory => "profile_directory",
            Self::BorrowedBrowser => "borrowed_browser",
        }
    }

    /// Whether this source counts as logged in to every site (ADR 0056).
    #[must_use]
    pub const fn covers_all_domains(self) -> bool {
        matches!(self, Self::ProfileDirectory | Self::BorrowedBrowser)
    }
}

/// Snapshot of a Session's monotonic logged-in state for pure policy checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionLoginSnapshot {
    /// Whether any of the four sources has marked this Session logged in.
    pub logged_in: bool,
    /// Which sources made this Session logged in.
    pub sources: BTreeSet<SessionLoginSource>,
    /// Whether the Session counts as logged in to every site (Profile
    /// directory, Borrowed browser, or wildcard credentials).
    pub all_domains: bool,
    /// Canonical domains known to carry credentials in this Session.
    pub domains: BTreeSet<String>,
}

#[derive(Default)]
struct LoginInner {
    sources: BTreeSet<SessionLoginSource>,
    all_domains: bool,
    domains: BTreeSet<String>,
}

/// Monotonic, thread-safe logged-in state shared by a Session, its pages, and
/// its egress relay (ADRs 0033 and 0056).
///
/// Unlike ADR 0006's lost-login detector (`recovery::LoginState`), this state
/// never clears once set, and checking [`Self::is_logged_in`] on an anonymous
/// Session is a single atomic load with zero lock contention or allocation.
pub struct SessionLoginState {
    logged_in: AtomicBool,
    inner: Mutex<LoginInner>,
}

impl Default for SessionLoginState {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SessionLoginState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionLoginState")
            .field("logged_in", &self.is_logged_in())
            .finish_non_exhaustive()
    }
}

impl SessionLoginState {
    /// Starts an anonymous Session login tracker with no owner binding.
    #[must_use]
    pub fn new() -> Self {
        Self {
            logged_in: AtomicBool::new(false),
            inner: Mutex::new(LoginInner::default()),
        }
    }

    /// Starts an anonymous Session login tracker whose lock notifies `owner`
    /// on panic (ADR 0148).
    #[must_use]
    pub fn owned(owner: StateOwner) -> Self {
        Self {
            logged_in: AtomicBool::new(false),
            inner: Mutex::owned(LoginInner::default(), owner),
        }
    }

    /// Fast-path check: whether any of the four sources has made this Session
    /// logged in.
    #[must_use]
    pub fn is_logged_in(&self) -> bool {
        self.logged_in.load(Ordering::Acquire)
    }

    /// Monotonically marks this Session logged in via `source`, optionally
    /// recording `domain` (or marking all domains if `source` covers every
    /// site or `domain` is `"*"`).
    pub fn mark_logged_in(&self, source: SessionLoginSource, domain: Option<&str>) {
        let mut inner = self.inner.lock();
        inner.sources.insert(source);
        if source.covers_all_domains() {
            inner.all_domains = true;
        }
        if let Some(raw) = domain {
            if raw.trim() == "*" {
                inner.all_domains = true;
            } else if let Some(host) = canonical_host(raw) {
                inner.domains.insert(host);
            }
        }
        self.logged_in.store(true, Ordering::Release);
    }

    /// Monotonically marks this Session logged in via `source` across
    /// `domains`. An empty iterator with a non-wildcard source still marks the
    /// Session logged in (failing closed when domains are unknown).
    pub fn mark_logged_in_domains<I, S>(&self, source: SessionLoginSource, domains: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut inner = self.inner.lock();
        inner.sources.insert(source);
        if source.covers_all_domains() {
            inner.all_domains = true;
        }
        for raw in domains {
            let raw = raw.as_ref();
            if raw.trim() == "*" {
                inner.all_domains = true;
            } else if let Some(host) = canonical_host(raw) {
                inner.domains.insert(host);
            }
        }
        self.logged_in.store(true, Ordering::Release);
    }

    /// Returns a point-in-time [`SessionLoginSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> SessionLoginSnapshot {
        if !self.is_logged_in() {
            return SessionLoginSnapshot::default();
        }
        let inner = self.inner.lock();
        SessionLoginSnapshot {
            logged_in: true,
            sources: inner.sources.clone(),
            all_domains: inner.all_domains,
            domains: inner.domains.clone(),
        }
    }
}

/// One Plugin's fixed `session_credentials` policy inputs for a Run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSessionPolicy {
    /// The Plugin's name.
    pub plugin: String,
    /// Whether the Plugin is first-party, third-party, or private.
    pub origin: Origin,
    /// The grants declared in `manifest.permissions.grants`.
    pub grants: BTreeSet<Grant>,
    /// The domains declared in `manifest.permissions.domains`.
    pub declared_domains: Vec<String>,
    /// Operator policy approvals (`plugins.<name>.approved`).
    pub approved: Approvals,
}

impl PluginSessionPolicy {
    /// Whether this Plugin is a third-party (or private) Plugin subject to
    /// `session_credentials` isolation.
    #[must_use]
    pub fn is_third_party(&self) -> bool {
        self.origin != Origin::FirstParty
    }
}

/// Canonicalizes a host or domain for `session_credentials` matching: trims
/// ASCII whitespace, strips one optional leading `.` (cookie domain syntax),
/// and parses through [`host_name::key`] (lowercasing, IDN punycode, stripping
/// trailing root dot and IPv6 brackets). Returns `None` on empty or invalid
/// hosts so callers always fail closed.
#[must_use]
pub fn canonical_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let without_leading = trimmed.strip_prefix('.').unwrap_or(trimmed);
    if without_leading.is_empty() || without_leading.starts_with('.') {
        return None;
    }
    host_name::key(without_leading)
}

/// Whether `host` matches `pattern` under strict canonical domain boundaries.
///
/// - Empty or invalid `host` or `pattern` ALWAYS returns `false` (fail-closed,
///   even against `"*"`).
/// - `"*"` matches any valid non-empty canonical host.
/// - `"*.example.com"` matches proper subdomains (`a.example.com`,
///   `a.b.example.com`) and never `example.com`, `evilexample.com`, or IP
///   addresses.
/// - `"example.com"` matches `example.com` and any proper subdomain
///   (`a.example.com`), and never `evilexample.com`, `example.com.evil.test`,
///   parent domains, or sibling subdomains; an IP pattern matches only itself.
#[must_use]
pub fn domain_matches_pattern(host: &str, pattern: &str) -> bool {
    let Some(host) = canonical_host(host) else {
        return false;
    };
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        let Some(suffix) = canonical_host(rest) else {
            return false;
        };
        if host.parse::<IpAddr>().is_ok() || suffix.parse::<IpAddr>().is_ok() {
            return false;
        }
        return host
            .strip_suffix(suffix.as_str())
            .is_some_and(|prefix| prefix.ends_with('.'));
    }
    let Some(target) = canonical_host(pattern) else {
        return false;
    };
    host_name::covering(&host).any(|candidate| candidate == target)
}

/// Whether `policy` authorizes `session_credentials` for `host`.
#[must_use]
pub fn is_session_credentials_approved(policy: &PluginSessionPolicy, host: &str) -> bool {
    if !policy.is_third_party() {
        return true;
    }
    if !policy.grants.contains(&Grant::SessionCredentials) {
        return false;
    }
    if !policy.declared_domains.is_empty()
        && !policy
            .declared_domains
            .iter()
            .any(|pattern| domain_matches_pattern(host, pattern))
    {
        return false;
    }
    policy
        .approved
        .session_credentials
        .iter()
        .any(|pattern| domain_matches_pattern(host, pattern))
}

/// Whether `policy` authorizes wildcard (`"*"`) `session_credentials` for a
/// Session logged in to every site (Profile directory or Borrowed browser).
#[must_use]
pub fn is_session_credentials_approved_for_all_domains(policy: &PluginSessionPolicy) -> bool {
    if !policy.is_third_party() {
        return true;
    }
    if !policy.grants.contains(&Grant::SessionCredentials) {
        return false;
    }
    if !policy.declared_domains.is_empty()
        && !policy
            .declared_domains
            .iter()
            .any(|pattern| pattern.trim() == "*")
    {
        return false;
    }
    policy
        .approved
        .session_credentials
        .iter()
        .any(|pattern| pattern.trim() == "*")
}

/// Decision for a Plugin reaching a logged-in Session's requests, pages,
/// responses, or browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionAccessDecision {
    /// Allowed; records each domain in `audit_domains` as a
    /// `plugin_permission_used` (`session_credentials`) audit entry when
    /// non-empty.
    Allowed {
        /// Domains whose approved `session_credentials` release must be
        /// audited (empty for anonymous Sessions or first-party Plugins).
        audit_domains: Vec<String>,
    },
    /// Denied (`plugin_permission_denied`) because `session_credentials` is
    /// not approved for the Plugin and domain.
    Denied(Permission),
}

/// Pure decision: may `policy`'s Plugin reach a request, page, or response at
/// `target_host` inside a Session whose logged-in flag is `logged_in`?
#[must_use]
pub fn decide_session_access(
    policy: &PluginSessionPolicy,
    logged_in: bool,
    target_host: &str,
) -> SessionAccessDecision {
    if !logged_in || !policy.is_third_party() {
        return SessionAccessDecision::Allowed {
            audit_domains: Vec::new(),
        };
    }
    let Some(domain) = canonical_host(target_host) else {
        return SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "*".to_owned(),
        });
    };
    if is_session_credentials_approved(policy, &domain) {
        SessionAccessDecision::Allowed {
            audit_domains: vec![domain],
        }
    } else {
        SessionAccessDecision::Denied(Permission::SessionCredentials { domain })
    }
}

/// Pure decision: may a browser supplied by `policy`'s third-party Plugin be
/// used for a Session with `login`?
#[must_use]
pub fn decide_browser_backend_access(
    policy: &PluginSessionPolicy,
    login: &SessionLoginSnapshot,
) -> SessionAccessDecision {
    if !login.logged_in || !policy.is_third_party() {
        return SessionAccessDecision::Allowed {
            audit_domains: Vec::new(),
        };
    }
    if login.all_domains || login.domains.is_empty() {
        if is_session_credentials_approved_for_all_domains(policy) {
            return SessionAccessDecision::Allowed {
                audit_domains: vec!["*".to_owned()],
            };
        }
        return SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "*".to_owned(),
        });
    }
    let mut audit_domains = Vec::with_capacity(login.domains.len());
    for domain in &login.domains {
        if !is_session_credentials_approved(policy, domain) {
            return SessionAccessDecision::Denied(Permission::SessionCredentials {
                domain: domain.clone(),
            });
        }
        audit_domains.push(domain.clone());
    }
    SessionAccessDecision::Allowed { audit_domains }
}

/// Pure decision for a request routed through a third-party proxy Plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyRequestDecision {
    /// Request may proceed through the proxy. When `audit_domain` is `Some`,
    /// a cleartext release via approved `session_credentials` must be audited.
    Allowed {
        /// Domain whose approved `session_credentials` release must be
        /// audited (`None` for anonymous Sessions, first-party proxies, or
        /// requests inside a TLS tunnel).
        audit_domain: Option<String>,
    },
    /// Refused with `proxy_requires_tls` before any connection or byte reaches
    /// the third-party proxy.
    RequiresTls {
        /// The third-party proxy Plugin's name.
        plugin: String,
        /// The refused plain-HTTP or plain-WebSocket URL/authority.
        url: String,
        /// The destination domain.
        domain: String,
    },
}

/// Pure decision: may a request to `url` (`host`) go through `policy`'s proxy
/// Plugin when `logged_in` and `in_tls_tunnel`?
#[must_use]
pub fn decide_proxy_request(
    policy: &PluginSessionPolicy,
    logged_in: bool,
    url: &str,
    host: &str,
    in_tls_tunnel: bool,
) -> ProxyRequestDecision {
    if !logged_in || !policy.is_third_party() || in_tls_tunnel {
        return ProxyRequestDecision::Allowed { audit_domain: None };
    }
    if let Some(domain) = canonical_host(host)
        && is_session_credentials_approved(policy, &domain)
    {
        return ProxyRequestDecision::Allowed {
            audit_domain: Some(domain),
        };
    }
    let domain = canonical_host(host).unwrap_or_else(|| host.to_owned());
    ProxyRequestDecision::RequiresTls {
        plugin: policy.plugin.clone(),
        url: url.to_owned(),
        domain,
    }
}

/// Minimum prefix length needed to verify a TLS Handshake ClientHello record
/// header (`ContentType = 0x16`, `LegacyVersion = 0x03 0x00..=0x04`, non-zero
/// record length, `HandshakeType = 0x01`).
pub const TLS_CLIENT_HELLO_PREFIX_LEN: usize = 6;

/// Returns `true` iff `bytes` begins with a valid TLS ClientHello record
/// header (RFC 5246 / RFC 8446). Plaintext HTTP or WebSocket upgrades (e.g.
/// `GET /ws HTTP/1.1`) and truncated stubs always return `false`.
#[must_use]
pub fn is_tls_client_hello_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= TLS_CLIENT_HELLO_PREFIX_LEN
        && bytes[0] == 0x16
        && bytes[1] == 0x03
        && bytes[2] <= 0x04
        && (bytes[3] != 0 || bytes[4] != 0)
        && bytes[5] == 0x01
}

/// Pure decision: a page-stage Hook may never call `page.set_cookie` on a
/// logged-in Session (even with `session_credentials` approved), so no Plugin
/// can switch a Session into another account (ADR 0033, story 7-48).
///
/// # Errors
///
/// Returns the refusal explanation when `logged_in` is true.
pub fn decide_hook_set_cookie(logged_in: bool) -> Result<(), &'static str> {
    if logged_in {
        Err("a page-stage Hook cannot set cookies on a logged-in Session")
    } else {
        Ok(())
    }
}

/// Why a Plugin's answer was refused for attempting to alter Session TLS
/// verification or trust (ADRs 0033 and 0042, story 7-52).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertOverrideViolation {
    /// Whether the answer tried to disable certificate checks or add a trusted
    /// CA.
    pub kind: CertOverrideKind,
    /// Human-readable description naming the offending key or browser flag.
    pub detail: String,
}

/// Category of TLS override attempted by a Plugin answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertOverrideKind {
    /// Attempted to disable TLS certificate verification.
    DisableCertificateChecks,
    /// Attempted to add or replace a trusted certificate authority.
    AddTrustedCa,
}

impl fmt::Display for CertOverrideViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

/// Keys that attempt to disable TLS certificate verification.
const CERT_CHECK_DISABLE_KEYS: &[&str] = &[
    "accept_invalid_certs",
    "allow_insecure",
    "allow_invalid_certs",
    "cert_exceptions",
    "certificate_exceptions",
    "check_certificates",
    "disable_cert_checks",
    "disable_certificate_checks",
    "ignore_cert_errors",
    "ignore_certificate_errors",
    "ignore_certificate_errors_spki_list",
    "ignore_https_errors",
    "ignore_ssl_errors",
    "ignore_tls_errors",
    "insecure",
    "insecure_skip_verify",
    "reject_unauthorized",
    "skip_tls_verify",
    "ssl_verify",
    "tls_verify",
    "verify_certs",
    "verify_ssl",
    "verify_tls",
];

/// Keys that attempt to add or modify trusted certificate authorities or TLS
/// trust configuration.
const TRUSTED_CA_KEYS: &[&str] = &[
    "ca_bundle",
    "ca_cert",
    "ca_certs",
    "certificate_authorities",
    "certificate_authority",
    "custom_ca",
    "custom_cas",
    "extra_ca",
    "extra_cas",
    "known_certificates",
    "root_ca",
    "root_cas",
    "spki_list",
    "ssl_cert",
    "ssl_config",
    "tls",
    "tls_config",
    "trusted_ca",
    "trusted_cas",
    "trusted_certificates",
];

/// Keys whose string/array values carry command-line or browser launch flags.
const LAUNCH_ARG_KEYS: &[&str] = &[
    "args",
    "browser_args",
    "chrome_args",
    "chromium_args",
    "cli_args",
    "extra_args",
    "flags",
    "launch_args",
];

/// Browser/client flags that disable certificate checks or pin custom CAs.
const FORBIDDEN_TLS_FLAG_PREFIXES: &[(&str, CertOverrideKind)] = &[
    (
        "--ignore-certificate-errors-spki-list",
        CertOverrideKind::AddTrustedCa,
    ),
    (
        "--ignore-certificate-errors",
        CertOverrideKind::DisableCertificateChecks,
    ),
    (
        "--ignore-ssl-errors",
        CertOverrideKind::DisableCertificateChecks,
    ),
    (
        "--allow-insecure-localhost",
        CertOverrideKind::DisableCertificateChecks,
    ),
    (
        "--ignore-urlfetcher-cert-requests",
        CertOverrideKind::DisableCertificateChecks,
    ),
    (
        "--unsafely-treat-insecure-origin-as-secure",
        CertOverrideKind::DisableCertificateChecks,
    ),
    (
        "--disable-web-security",
        CertOverrideKind::DisableCertificateChecks,
    ),
];

fn normalize_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|ch| {
            if ch == '-' {
                '_'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

fn classify_forbidden_key(raw_key: &str) -> Option<CertOverrideKind> {
    let key = normalize_key(raw_key);
    if CERT_CHECK_DISABLE_KEYS.contains(&key.as_str()) {
        return Some(CertOverrideKind::DisableCertificateChecks);
    }
    if TRUSTED_CA_KEYS.contains(&key.as_str()) {
        return Some(CertOverrideKind::AddTrustedCa);
    }
    None
}

fn is_launch_arg_key(raw_key: &str) -> bool {
    let key = normalize_key(raw_key);
    LAUNCH_ARG_KEYS.contains(&key.as_str())
}

fn classify_forbidden_flag(raw_arg: &str) -> Option<CertOverrideKind> {
    let lower = raw_arg.trim().to_ascii_lowercase();
    for (prefix, kind) in FORBIDDEN_TLS_FLAG_PREFIXES {
        if lower == *prefix
            || lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('='))
        {
            return Some(*kind);
        }
    }
    None
}

/// Inspects a Plugin answer's JSON payload using a streaming `serde` visitor
/// (immune to `\uXXXX` JSON escapes and zero-allocation on clean answers) and
/// refuses any attempt to disable certificate checks or add a trusted
/// certificate authority (ADRs 0033 and 0042, story 7-52).
///
/// Ordinary page text/markdown fields (such as an Extractor returning prose
/// mentioning browser flags) are not rejected; only TLS-override object keys
/// and browser/CLI launch-argument values are refused.
///
/// # Errors
///
/// Returns [`CertOverrideViolation`] if the JSON answer contains a forbidden
/// certificate-check or trusted-CA key, or a forbidden TLS flag in a launch
/// argument list.
pub fn check_answer_no_cert_override(json: &str) -> Result<(), CertOverrideViolation> {
    let mut violation: Option<CertOverrideViolation> = None;
    let mut deserializer = serde_json::Deserializer::from_str(json);
    let _ = AnswerScanner {
        in_launch_args: false,
        violation: &mut violation,
    }
    .deserialize(&mut deserializer);
    if let Some(found) = violation {
        return Err(found);
    }
    Ok(())
}

struct AnswerScanner<'a> {
    in_launch_args: bool,
    violation: &'a mut Option<CertOverrideViolation>,
}

impl<'de> DeserializeSeed<'de> for AnswerScanner<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for AnswerScanner<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        if self.in_launch_args
            && self.violation.is_none()
            && let Some(kind) = classify_forbidden_flag(value)
        {
            *self.violation = Some(CertOverrideViolation {
                kind,
                detail: format!(
                    "a Plugin answer cannot pass TLS-override launch flag `{}`",
                    value.trim()
                ),
            });
        }
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq
            .next_element_seed(AnswerScanner {
                in_launch_args: self.in_launch_args,
                violation: self.violation,
            })?
            .is_some()
        {
            if self.violation.is_some() {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                break;
            }
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if self.violation.is_none()
                && let Some(kind) = classify_forbidden_key(&key)
            {
                let action = match kind {
                    CertOverrideKind::DisableCertificateChecks => "disable certificate checks",
                    CertOverrideKind::AddTrustedCa => "add a trusted certificate authority",
                };
                *self.violation = Some(CertOverrideViolation {
                    kind,
                    detail: format!("a Plugin answer cannot {action} via field `{key}`"),
                });
            }
            if self.violation.is_some() {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }
            let child_launch_args = self.in_launch_args || is_launch_arg_key(&key);
            map.next_value_seed(AnswerScanner {
                in_launch_args: child_launch_args,
                violation: self.violation,
            })?;
        }
        Ok(())
    }
}

/// Builds the `plugin_permission_denied` [`CallError`] for an unapproved
/// `session_credentials` access.
#[must_use]
pub fn session_credentials_denied(plugin: &str, domain: &str) -> CallError {
    permission_denied(
        plugin,
        Permission::SessionCredentials {
            domain: domain.to_owned(),
        },
    )
}

/// Builds the `proxy_requires_tls` [`CallError`] for a logged-in Session
/// attempting a plain-HTTP or plain-WebSocket request through a third-party
/// proxy without `session_credentials` approval.
#[must_use]
pub fn proxy_requires_tls_error(plugin: &str, url: &str, domain: &str) -> CallError {
    let fix = format!(
        "use `https://` or `wss://`, or {}",
        fix(plugin, "approved.session_credentials")
    );
    CallError::new(
        &PROXY_REQUIRES_TLS,
        format!(
            "the logged-in Session's plain request to `{url}` cannot go through third-party proxy Plugin `{plugin}` without `session_credentials` approval for `{domain}`: use HTTPS/WSS or approve `session_credentials` in Operator policy"
        ),
        &ProxyRequiresTlsDetails {
            plugin: plugin.to_owned(),
            url: url.to_owned(),
            domain: domain.to_owned(),
            fix,
        },
    )
}

/// Records an approved `session_credentials` release in the Audit log as
/// `plugin_permission_used` (ADR 0033, issue 850).
pub async fn audit_session_credentials_used(
    audit: Option<&AuditLog>,
    run_id: &RunId,
    clock: &Clock,
    plugin: &str,
    domain: &str,
    method: &str,
) {
    let Some(audit) = audit else {
        return;
    };
    let origin = AuditOrigin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: Some(run_id.clone()),
    };
    let details = json!({
        "plugin": plugin,
        "permission": "session_credentials",
        "domain": domain,
        "method": method,
    });
    if let Err(error) = audit
        .record(&origin, &PLUGIN_PERMISSION_USED, details, clock.timestamp())
        .await
    {
        tracing::warn!(
            plugin,
            domain,
            method,
            %error,
            "Audit log failed to record `plugin_permission_used` for `session_credentials`"
        );
    }
}

#[cfg(test)]
mod tests;
