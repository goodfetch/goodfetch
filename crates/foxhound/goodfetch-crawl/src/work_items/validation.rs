//! Request header and seed validation before admission into `work_items`
//! (ADRs 0033, 0092, 0103 and 0104): checking HTTP header names/values and
//! Secret headers, validating seeds, and compiling sitemap/syndication rules
//! and Payloads once before admission.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::CallError;
use goodfetch_engine::hostile_input;
use goodfetch_frontier::payload::Payload;
use goodfetch_protocol::foxhound::crawl::{Seed, SitemapSeed};
use goodfetch_protocol::foxhound::hook::is_allowed_crawl_secret_header;
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HeaderForbiddenDetails, is_forbidden_request_header,
};
use goodfetch_protocol::page::request::SecretHeader;

use crate::invariants::Invariants;

/// Whether `byte` is an RFC 9110 / RFC 7230 HTTP header name token byte (`tchar`).
pub(crate) fn is_http_token_byte(byte: u8) -> bool {
    matches!(
        byte,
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
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Checks `headers` on a seed or enqueue: refuses invalid HTTP header names,
/// ADR 0033's forbidden headers (`Host`, `Cookie`, `Authorization`, `Proxy-*`,
/// method overrides) with `header_forbidden`, and CR/LF/NUL characters with
/// `header_value_invalid`.
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_headers(headers: &BTreeMap<String, String>) -> Result<(), CallError> {
    for (name, value) in headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if is_forbidden_request_header(name) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: remove it and use the engine's session, proxy or method APIs instead."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        hostile_input::check_header_value(name, value).map_err(|invalid| invalid.error())?;
    }
    Ok(())
}

/// Checks `secret_headers` on a seed or enqueue (ADRs 0033, 0092 and 0104):
/// refuses invalid HTTP header names, case-insensitive duplicates or overlap
/// with `plain_headers` (`invalid_params`), CR/LF/NUL characters
/// (`header_value_invalid`), and forbidden headers other than `Authorization`
/// carrying a Secret placeholder optionally after an auth scheme
/// (`header_forbidden`).
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_request_secret_headers(
    plain_headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let mut seen: Vec<&str> = Vec::with_capacity(secret_headers.len());
    for (name, header) in secret_headers {
        hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header name `{name}` is not a valid HTTP header token."),
            ));
        }
        if seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!("The header `{name}` is named twice in `secret_headers`."),
            ));
        }
        if plain_headers
            .keys()
            .any(|plain| plain.eq_ignore_ascii_case(name))
        {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                format!(
                    "The header `{name}` cannot appear in both `headers` and `secret_headers`."
                ),
            ));
        }
        if !is_allowed_crawl_secret_header(name, header) {
            return Err(CallError::new(
                &HEADER_FORBIDDEN,
                format!(
                    "The header `{name}` is forbidden on a crawl request: only `Authorization` with a Secret placeholder value (optionally after an auth scheme such as `Bearer `) is allowed."
                ),
                &HeaderForbiddenDetails { name: name.clone() },
            ));
        }
        match header {
            SecretHeader::Value {
                prefix: Some(prefix),
                ..
            } => {
                hostile_input::check_header_value(name, prefix)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Basic { username, .. } => {
                hostile_input::check_header_value(name, username)
                    .map_err(|invalid| invalid.error())?;
            }
            SecretHeader::Value { prefix: None, .. } => {}
        }
        seen.push(name);
    }
    Ok(())
}

/// A seed checked as [`check_seed`] does, its Payload serialized once,
/// for its check and for the run file (#1896).
#[derive(Clone, Debug)]
pub(crate) struct CheckedSeed {
    /// The seed, its Payload taken out into `payload`.
    seed: Seed,
    payload: Option<Arc<Payload>>,
}

impl CheckedSeed {
    /// A sitemap seed the engine adds beside the Client's, which carries
    /// no Payload and whose rules the engine wrote.
    pub(crate) const fn sitemap(seed: SitemapSeed) -> Self {
        Self {
            seed: Seed::Sitemap(seed),
            payload: None,
        }
    }

    /// The seed, its Payload taken out.
    pub(crate) const fn seed(&self) -> &Seed {
        &self.seed
    }

    /// The checked seed and its serialized Payload, if any.
    pub(super) fn parts(&self) -> (&Seed, Option<&Arc<Payload>>) {
        (&self.seed, self.payload.as_ref())
    }
}

/// Checks each of `seeds` as [`check_seed`] does, failing at the first
/// that does not hold.
pub(crate) fn check_seeds(
    invariants: &Invariants,
    seeds: impl IntoIterator<Item = Seed>,
    work: &CountedWork,
) -> Result<Vec<CheckedSeed>, CallError> {
    seeds
        .into_iter()
        .map(|seed| check_seed(invariants, seed, work))
        .collect()
}

/// Checks `seed` before it is admitted: a request's Label, one the crawl
/// declares, and its Payload, serialized once, against its Label's schema
/// and the cap the Run's `invariants` hold, and a sitemap seed's rules,
/// each pattern one the engine matches (`pattern_unsupported`), kept
/// compiled for its sitemaps' reads, and each Label one the crawl declares
/// that takes no Payload, since an entry carries none.
///
/// # Errors
///
/// `label_unknown`, `payload_invalid` or `pattern_unsupported`.
pub(crate) fn check_seed(
    invariants: &Invariants,
    mut seed: Seed,
    work: &CountedWork,
) -> Result<CheckedSeed, CallError> {
    let payloads = invariants.payloads();
    match &mut seed {
        Seed::Request(request) => {
            check_request_headers(&request.headers)?;
            check_request_secret_headers(&request.headers, &request.secret_headers)?;
            let payload = request
                .payload
                .take()
                .map(|payload| Arc::new(Payload::of(payload, work)));
            payloads.check(&request.label, payload.as_deref(), work)?;
            Ok(CheckedSeed { seed, payload })
        }
        Seed::Sitemap(sitemap) => {
            invariants
                .frontier()
                .know_sitemap_rules(&sitemap.rules)
                .map_err(CallError::from)?;
            sitemap
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
        Seed::Syndication(syndication) => {
            invariants
                .frontier()
                .know_sitemap_rules(&syndication.rules)
                .map_err(CallError::from)?;
            syndication
                .rules
                .iter()
                .try_for_each(|rule| payloads.check(&rule.label, None, work))?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
    }
}
