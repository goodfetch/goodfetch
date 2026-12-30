//! HTTP-tier 401 Basic and Digest authentication for `session.http_credentials`
//! (ADRs 0042, 0067, 0092 and 0140; spec #565, ticket #689).
//!
//! When a crawl request, handler navigation, or `page.request` on an HTTP
//! transport receives `401 Unauthorized` without already carrying an
//! `Authorization` header, [`HttpAuth::retry_if_challenged`] parses every
//! `WWW-Authenticate` challenge (RFC 9110 §11.6.1), prefers supported Digest
//! (`SHA-256`/`SHA-256-sess` over `MD5`/`MD5-sess`, `qop` absent or containing
//! `auth`) over Basic, matches the request host against `session.http_credentials`
//! bound domains, enforces HTTPS-only / `other_code_may_read` / TLS-exception
//! guards before resolving any Secret, and retries once on a cloned hop through
//! the uncached secret transport so credentials never enter a Fetch backend,
//! Response cache, or redirect state.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_engine::CallError;
use goodfetch_engine::hostile_input::check_header_value;
use goodfetch_engine::mask::Reach;
use goodfetch_engine::secrets::{self, Purpose, SecretError, secret_error};
use goodfetch_engine::settings::Values;
use goodfetch_page::BrowserRun;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::SecretInputRefusedReason;
use goodfetch_protocol::settings::http_credentials::HttpCredential;
use goodfetch_protocol::settings::{
    SESSION_HTTP_CREDENTIALS, SETTING_INVALID, SettingInvalidDetails, SettingsLayer,
};
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

use super::calls::secrets::label_settings_error;
use super::http_tier::{HttpTier, SecretHopAccess};
use crate::driver::{Fetched, Hop};
use crate::headers::Headers;

#[cfg(test)]
mod tests;

/// Bound `session.http_credentials` for an HTTP-tier request or navigation.
#[derive(Clone)]
pub(in crate::tiers) struct HttpAuth {
    entries: Arc<[BoundCredential]>,
    layer: Option<SettingsLayer>,
}

struct BoundCredential {
    username: String,
    password: SecretReference,
    domains: Vec<String>,
}

impl HttpAuth {
    /// Binds `session.http_credentials` for `tier` against `label_settings`
    /// layered over `run`'s settings (`Label > Run`).
    ///
    /// Fast-paths to `Ok(None)` with zero allocations when `tier` sends
    /// through a Session's browser context (`browser_fetch`, where CDP
    /// `Fetch.authRequired` answers 401s) or when neither `label_settings` nor
    /// `run` sets any `session.http_credentials` entry (ADR 0140 F1).
    ///
    /// # Errors
    ///
    /// `setting_locked` / `setting_invalid` when `label_settings` violates an
    /// Operator lock or holds an invalid `session.http_credentials` value.
    pub(in crate::tiers) fn bind(
        run: &BrowserRun,
        label_settings: &Values,
        tier: &HttpTier,
    ) -> Result<Option<Self>, CallError> {
        if tier.is_in_browser() {
            return Ok(None);
        }
        Self::bind_resolved(run, label_settings)
    }

    fn bind_resolved(run: &BrowserRun, label_settings: &Values) -> Result<Option<Self>, CallError> {
        let label_override = label_settings.get(SESSION_HTTP_CREDENTIALS.name);
        if label_override.is_none() {
            let Some(run_settings) = run.identity.settings() else {
                return Ok(None);
            };
            let Some(effective) = run_settings.resolved().effective(&SESSION_HTTP_CREDENTIALS)
            else {
                return Ok(None);
            };
            if effective.value.as_array().is_none_or(Vec::is_empty) {
                return Ok(None);
            }
            return parse_bound(&effective.value, Some(effective.layer));
        }
        if let Some(run_settings) = run.identity.settings() {
            let resolved = run_settings
                .resolved()
                .beneath(label_settings)
                .map_err(label_settings_error)?;
            let Some(effective) = resolved.effective(&SESSION_HTTP_CREDENTIALS) else {
                return Ok(None);
            };
            if effective.value.as_array().is_none_or(Vec::is_empty) {
                return Ok(None);
            }
            parse_bound(&effective.value, Some(effective.layer))
        } else if let Some(value) = label_override {
            if value.as_array().is_none_or(Vec::is_empty) {
                return Ok(None);
            }
            parse_bound(value, Some(SettingsLayer::Run))
        } else {
            Ok(None)
        }
    }

    /// Whether any bound credential applies to `url`'s host (ADR 0092).
    pub(in crate::tiers) fn covers(&self, url: &url::Url) -> bool {
        url.host_str().is_some_and(|host| {
            self.entries
                .iter()
                .any(|entry| secrets::allowed(host, &entry.domains))
        })
    }

    /// Retries `hop` once with an `Authorization` header if `fetched` is a 401
    /// challenge for a listed domain on a safe HTTPS connection; otherwise
    /// returns `fetched` unchanged.
    ///
    /// Never mutates `hop` (redirect state stays clean) and never loops on a
    /// second 401.
    pub(in crate::tiers) async fn retry_if_challenged<E, F, Fut>(
        &self,
        run: &BrowserRun,
        tier: &HttpTier,
        hop: &Hop,
        fetched: Fetched,
        send_retry: F,
    ) -> Result<Fetched, E>
    where
        E: From<CallError>,
        F: FnOnce(Hop) -> Fut,
        Fut: Future<Output = Result<Fetched, E>>,
    {
        let access = tier.secret_hop_access(&hop.url);
        self.retry_with_access(run, access, hop, fetched, send_retry)
            .await
    }

    async fn retry_with_access<E, F, Fut>(
        &self,
        run: &BrowserRun,
        access: SecretHopAccess,
        hop: &Hop,
        fetched: Fetched,
        send_retry: F,
    ) -> Result<Fetched, E>
    where
        E: From<CallError>,
        F: FnOnce(Hop) -> Fut,
        Fut: Future<Output = Result<Fetched, E>>,
    {
        if fetched.status != 401 || hop.headers.contains("authorization") {
            return Ok(fetched);
        }
        let Some(challenge) = select_challenge(&fetched.headers) else {
            return Ok(fetched);
        };
        let host = hop.url.host_str().unwrap_or_default();
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| secrets::allowed(host, &entry.domains))
        else {
            return Ok(fetched);
        };
        let refuse = |reason| {
            E::from(secret_error(&SecretError::InputRefused {
                placeholder: SESSION_HTTP_CREDENTIALS.name.to_owned(),
                reference: entry.password.clone(),
                domain: host.to_owned(),
                reason,
            }))
        };
        if hop.url.scheme() != "https" {
            return Err(refuse(SecretInputRefusedReason::PlainHttp));
        }
        if access.other_code_may_read {
            return Err(refuse(SecretInputRefusedReason::OtherCodeMayRead));
        }
        if access.tls_exception || fetched.certificate_exception.is_some() {
            return Err(refuse(
                SecretInputRefusedReason::InvalidCertificateException,
            ));
        }
        let auth_header = self
            .build_authorization(run, host, hop, entry, &challenge)
            .await
            .map_err(E::from)?;
        let mut wire_hop = hop.clone();
        wire_hop.headers.push("Authorization", auth_header);
        send_retry(wire_hop).await
    }

    async fn build_authorization(
        &self,
        run: &BrowserRun,
        host: &str,
        hop: &Hop,
        entry: &BoundCredential,
        challenge: &SelectedChallenge,
    ) -> Result<String, CallError> {
        check_header_value("Authorization", &entry.username).map_err(|err| err.error())?;
        if matches!(challenge, SelectedChallenge::Basic) && entry.username.contains(':') {
            return Err(setting_invalid(
                self.layer,
                "HTTP Basic username must not contain `:`".to_owned(),
            ));
        }
        let purpose = Purpose {
            placeholder: SESSION_HTTP_CREDENTIALS.name,
            domain: Some(host),
            domains: &entry.domains,
            layer: self.layer,
            run_id: Some(run.identity.id()),
        };
        let password = run
            .keys
            .secrets()
            .resolve(&entry.password, &purpose)
            .await
            .map_err(|error| secret_error(&error))?;
        check_header_value("Authorization", password.expose_secret()).map_err(|err| err.error())?;
        match challenge {
            SelectedChallenge::Basic => {
                let pair =
                    Zeroizing::new(format!("{}:{}", entry.username, password.expose_secret()));
                let encoded = Zeroizing::new(BASE64.encode(pair.as_bytes()));
                let basic = SecretString::from(encoded.as_str());
                run.keys
                    .secrets()
                    .mask()
                    .join(SESSION_HTTP_CREDENTIALS.name, &basic, Reach::Value);
                Ok(format!("Basic {}", encoded.as_str()))
            }
            SelectedChallenge::Digest(digest) => {
                let cnonce = if digest.qop == DigestQop::Auth || digest.algorithm.is_sess() {
                    let mut rng = run.entropy.fork().await;
                    let hi = rng.next_u64();
                    let lo = rng.next_u64();
                    Some(format!("{hi:016x}{lo:016x}"))
                } else {
                    None
                };
                let uri = request_target(&hop.url);
                let header = format_digest_header(
                    &entry.username,
                    password.expose_secret(),
                    hop.method.as_str(),
                    &uri,
                    digest,
                    cnonce.as_deref(),
                );
                check_header_value("Authorization", &header).map_err(|err| err.error())?;
                Ok(header)
            }
        }
    }
}

fn parse_bound(
    value: &serde_json::Value,
    layer: Option<SettingsLayer>,
) -> Result<Option<HttpAuth>, CallError> {
    let raw: Vec<HttpCredential> = serde_json::from_value(value.clone())
        .map_err(|error| setting_invalid(layer, error.to_string()))?;
    let mut entries = Vec::with_capacity(raw.len());
    for cred in raw {
        let password = SecretReference::parse(&cred.password)
            .map_err(|error| setting_invalid(layer, error.to_string()))?;
        entries.push(BoundCredential {
            username: cred.username,
            password,
            domains: cred.domains,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(HttpAuth {
        entries: Arc::from(entries),
        layer,
    }))
}

fn setting_invalid(layer: Option<SettingsLayer>, reason: String) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        format!("`{}` is invalid: {reason}", SESSION_HTTP_CREDENTIALS.name),
        &SettingInvalidDetails {
            key: SESSION_HTTP_CREDENTIALS.name.to_owned(),
            layer,
            reason,
            limit: None,
            fix: None,
        },
    )
}

fn request_target(url: &url::Url) -> String {
    match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DigestAlgorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl DigestAlgorithm {
    fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("SHA-256") {
            Some(Self::Sha256)
        } else if raw.eq_ignore_ascii_case("SHA-256-sess") {
            Some(Self::Sha256Sess)
        } else if raw.eq_ignore_ascii_case("MD5") {
            Some(Self::Md5)
        } else if raw.eq_ignore_ascii_case("MD5-sess") {
            Some(Self::Md5Sess)
        } else {
            None
        }
    }

    const fn canonical_name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    const fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    const fn preference(self) -> u8 {
        match self {
            Self::Sha256 | Self::Sha256Sess => 2,
            Self::Md5 | Self::Md5Sess => 1,
        }
    }

    fn hash_hex(self, data: &[u8]) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => HEXLOWER.encode(&md5(data)),
            Self::Sha256 | Self::Sha256Sess => HEXLOWER.encode(&Sha256::digest(data)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DigestQop {
    None,
    Auth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DigestChallenge {
    realm: String,
    nonce: String,
    algorithm: DigestAlgorithm,
    explicit_algorithm: bool,
    qop: DigestQop,
    opaque: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectedChallenge {
    Basic,
    Digest(DigestChallenge),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RawChallenge {
    scheme: String,
    params: BTreeMap<String, String>,
}

fn select_challenge(headers: &Headers) -> Option<SelectedChallenge> {
    let mut best_digest: Option<((u8, u8), DigestChallenge)> = None;
    let mut has_basic = false;

    for value in headers.all("www-authenticate") {
        for raw in parse_challenges(value) {
            if raw.scheme.eq_ignore_ascii_case("digest") {
                if let Some(digest) = parse_digest_challenge(&raw.params) {
                    let rank = (
                        digest.algorithm.preference(),
                        u8::from(digest.qop == DigestQop::Auth),
                    );
                    if best_digest
                        .as_ref()
                        .is_none_or(|(best_rank, _)| rank > *best_rank)
                    {
                        best_digest = Some((rank, digest));
                    }
                }
            } else if raw.scheme.eq_ignore_ascii_case("basic") {
                has_basic = true;
            }
        }
    }

    if let Some((_, digest)) = best_digest {
        Some(SelectedChallenge::Digest(digest))
    } else if has_basic {
        Some(SelectedChallenge::Basic)
    } else {
        None
    }
}

fn parse_digest_challenge(params: &BTreeMap<String, String>) -> Option<DigestChallenge> {
    let realm = params.get("realm")?.clone();
    let nonce = params.get("nonce").filter(|n| !n.is_empty())?.clone();
    let (algorithm, explicit_algorithm) = match params.get("algorithm") {
        Some(raw) => (DigestAlgorithm::parse(raw)?, true),
        None => (DigestAlgorithm::Md5, false),
    };
    let qop = match params.get("qop") {
        None => DigestQop::None,
        Some(raw) => {
            let supports_auth = raw
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("auth"));
            if supports_auth {
                DigestQop::Auth
            } else {
                return None;
            }
        }
    };
    let opaque = params.get("opaque").cloned();
    Some(DigestChallenge {
        realm,
        nonce,
        algorithm,
        explicit_algorithm,
        qop,
        opaque,
    })
}

fn format_digest_header(
    username: &str,
    password: &str,
    method: &str,
    uri: &str,
    challenge: &DigestChallenge,
    cnonce: Option<&str>,
) -> String {
    let a1_input = Zeroizing::new(format!("{username}:{}:{password}", challenge.realm));
    let base_ha1 = Zeroizing::new(challenge.algorithm.hash_hex(a1_input.as_bytes()));
    let ha1 = if challenge.algorithm.is_sess() {
        let cnonce_str = cnonce.unwrap_or_default();
        let sess_a1 = Zeroizing::new(format!(
            "{}:{}:{cnonce_str}",
            base_ha1.as_str(),
            challenge.nonce
        ));
        Zeroizing::new(challenge.algorithm.hash_hex(sess_a1.as_bytes()))
    } else {
        base_ha1
    };
    let a2 = format!("{method}:{uri}");
    let ha2 = challenge.algorithm.hash_hex(a2.as_bytes());
    let response = match challenge.qop {
        DigestQop::Auth => {
            let cnonce_str = cnonce.unwrap_or_default();
            let input = Zeroizing::new(format!(
                "{}:{}:00000001:{cnonce_str}:auth:{ha2}",
                ha1.as_str(),
                challenge.nonce
            ));
            challenge.algorithm.hash_hex(input.as_bytes())
        }
        DigestQop::None => {
            let input = Zeroizing::new(format!("{}:{}:{ha2}", ha1.as_str(), challenge.nonce));
            challenge.algorithm.hash_hex(input.as_bytes())
        }
    };

    let mut out = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\"",
        escape_quoted(username),
        escape_quoted(&challenge.realm),
        escape_quoted(&challenge.nonce),
        escape_quoted(uri),
    );
    if challenge.explicit_algorithm {
        out.push_str(", algorithm=");
        out.push_str(challenge.algorithm.canonical_name());
    }
    match challenge.qop {
        DigestQop::Auth => {
            let cnonce_str = cnonce.unwrap_or_default();
            out.push_str(", qop=auth, nc=00000001, cnonce=\"");
            out.push_str(&escape_quoted(cnonce_str));
            out.push('"');
        }
        DigestQop::None => {
            if let Some(cnonce_str) = cnonce {
                out.push_str(", cnonce=\"");
                out.push_str(&escape_quoted(cnonce_str));
                out.push('"');
            }
        }
    }
    out.push_str(", response=\"");
    out.push_str(&response);
    out.push('"');
    if let Some(opaque) = &challenge.opaque {
        out.push_str(", opaque=\"");
        out.push_str(&escape_quoted(opaque));
        out.push('"');
    }
    out
}

fn escape_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Parses RFC 9110 §11.6.1 `#challenge` list from a `WWW-Authenticate` header
/// value (multi-challenge comma separation, quoted strings with backslash
/// escapes, `token68`, and bare auth schemes).
fn parse_challenges(header: &str) -> Vec<RawChallenge> {
    let mut cursor = Parser::new(header);
    let mut out = Vec::new();
    loop {
        cursor.skip_commas_and_ws();
        let Some(scheme) = cursor.take_token() else {
            if cursor.is_eof() {
                break;
            }
            cursor.skip_to_next_comma();
            continue;
        };
        let had_ws = cursor.skip_ws() > 0;
        let mut params = BTreeMap::new();
        if had_ws && !cursor.is_eof() && cursor.peek() != Some(b',') {
            if let Some((name, value)) = cursor.try_auth_param() {
                params.entry(name).or_insert(value);
                loop {
                    cursor.skip_ws();
                    if cursor.peek() != Some(b',') {
                        break;
                    }
                    let saved = cursor.pos;
                    cursor.skip_commas_and_ws();
                    if let Some((name, value)) = cursor.try_auth_param() {
                        params.entry(name).or_insert(value);
                    } else {
                        // Next item starts a new challenge (or EOF).
                        cursor.pos = saved;
                        break;
                    }
                }
            } else {
                // `token68` or unrecognized challenge argument: consume to `,`.
                cursor.skip_token68_or_to_comma();
            }
        }
        out.push(RawChallenge { scheme, params });
    }
    out
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) -> usize {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.pos - start
    }

    fn skip_commas_and_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b',') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_to_next_comma(&mut self) {
        while let Some(b) = self.peek() {
            if b == b',' {
                self.pos += 1;
                break;
            }
            if b == b'"' {
                let _ = self.take_quoted_string();
            } else {
                self.pos += 1;
            }
        }
    }

    fn skip_token68_or_to_comma(&mut self) {
        while let Some(b) = self.peek() {
            if b == b',' {
                break;
            }
            if b == b'"' {
                let _ = self.take_quoted_string();
            } else {
                self.pos += 1;
            }
        }
    }

    fn take_token(&mut self) -> Option<String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_tchar(b) {
                self.pos += 1;
            } else {
                break;
            }
        }
        (self.pos > start)
            .then(|| String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
    }

    fn take_quoted_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut raw = Vec::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return Some(String::from_utf8_lossy(&raw).into_owned()),
                b'\\' => {
                    let escaped = self.peek()?;
                    self.pos += 1;
                    raw.push(escaped);
                }
                other => raw.push(other),
            }
        }
        None
    }

    fn try_auth_param(&mut self) -> Option<(String, String)> {
        let saved = self.pos;
        let mut name = self.take_token()?;
        self.skip_ws();
        if self.peek() != Some(b'=') {
            self.pos = saved;
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let value = if self.peek() == Some(b'"') {
            self.take_quoted_string()
        } else {
            self.take_token()
        };
        let Some(value) = value else {
            self.pos = saved;
            return None;
        };
        let after_val = self.pos;
        self.skip_ws();
        if !self.is_eof() && self.peek() != Some(b',') {
            self.pos = saved;
            return None;
        }
        self.pos = after_val;
        name.make_ascii_lowercase();
        Some((name, value))
    }
}

const fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_CONSTANTS: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

fn compress_md5_block(state: &mut [u32; 4], block: &[u8; 64]) {
    let (word_chunks, _) = block.as_chunks::<4>();
    let mut words = Zeroizing::new([0_u32; 16]);
    for (word, bytes) in words.iter_mut().zip(word_chunks) {
        *word = u32::from_le_bytes(*bytes);
    }
    let [mut lane_a, mut lane_b, mut lane_c, mut lane_d] = *state;
    for round in 0..64 {
        let (mix, word_idx) = match round {
            0..=15 => ((lane_b & lane_c) | (!lane_b & lane_d), round),
            16..=31 => ((lane_d & lane_b) | (!lane_d & lane_c), (5 * round + 1) % 16),
            32..=47 => (lane_b ^ lane_c ^ lane_d, (3 * round + 5) % 16),
            _ => (lane_c ^ (lane_b | !lane_d), (7 * round) % 16),
        };
        let next = lane_b.wrapping_add(
            lane_a
                .wrapping_add(mix)
                .wrapping_add(MD5_CONSTANTS[round])
                .wrapping_add(words[word_idx])
                .rotate_left(MD5_SHIFTS[round]),
        );
        lane_a = lane_d;
        lane_d = lane_c;
        lane_c = lane_b;
        lane_b = next;
    }
    state[0] = state[0].wrapping_add(lane_a);
    state[1] = state[1].wrapping_add(lane_b);
    state[2] = state[2].wrapping_add(lane_c);
    state[3] = state[3].wrapping_add(lane_d);
}

/// Pure-Rust RFC 1321 MD5 for HTTP Digest authentication (RFC 7616 / 2617).
fn md5(data: &[u8]) -> [u8; 16] {
    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        compress_md5_block(&mut state, block);
    }
    let mut tail = Zeroizing::new([0_u8; 128]);
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let tail_block_count = if rem.len() < 56 { 1 } else { 2 };
    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let len_offset = tail_block_count * 64 - 8;
    tail[len_offset..len_offset + 8].copy_from_slice(&bit_len.to_le_bytes());
    let (tail_blocks, _) = tail.as_chunks::<64>();
    for block in &tail_blocks[..tail_block_count] {
        compress_md5_block(&mut state, block);
    }

    let mut digest = [0_u8; 16];
    let (digest_words, _) = digest.as_chunks_mut::<4>();
    for (slot, word) in digest_words.iter_mut().zip(state) {
        *slot = word.to_le_bytes();
    }
    digest
}
