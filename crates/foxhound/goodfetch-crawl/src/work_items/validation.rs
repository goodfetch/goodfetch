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
use goodfetch_protocol::foxhound::crawl::{Seed, SitemapRule, SitemapSeed};
use goodfetch_protocol::foxhound::hook::is_allowed_crawl_secret_header;
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HeaderForbiddenDetails, is_forbidden_request_header, is_http_token,
};
use goodfetch_protocol::page::request::SecretHeader;

use crate::invariants::Invariants;
use crate::partition::TransferredCrawlRequest;

/// Checks `headers` and `secret_headers` on a seed or enqueue (ADRs 0033,
/// 0092 and 0104): refuses invalid HTTP header names, forbidden headers,
/// case-insensitive duplicates or overlap between `headers` and
/// `secret_headers`, and CR/LF/NUL characters in header names or values.
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, or `header_forbidden`.
pub(crate) fn check_headers(
    headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    check_plain_headers(headers)?;
    check_secret_headers(headers, secret_headers)
}

/// Checks that `name` is a safe, syntactically valid RFC 9110 HTTP header token.
fn check_header_name(name: &str) -> Result<(), CallError> {
    hostile_input::check_header_value(name, name).map_err(|invalid| invalid.error())?;
    if !is_http_token(name) {
        return Err(CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
            format!("The header name `{name}` is not a valid HTTP header token."),
        ));
    }
    Ok(())
}

/// Checks plain `headers` on a seed or enqueue: refuses invalid HTTP header
/// names, ADR 0033's forbidden headers (`Host`, `Cookie`, `Authorization`,
/// `Proxy-*`, method overrides) with `header_forbidden`, and CR/LF/NUL
/// characters with `header_value_invalid`.
fn check_plain_headers(headers: &BTreeMap<String, String>) -> Result<(), CallError> {
    for (name, value) in headers {
        check_header_name(name)?;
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

/// Checks the non-secret prefix or Basic username of `header` for CR/LF/NUL
/// characters.
fn check_secret_header_value(name: &str, header: &SecretHeader) -> Result<(), CallError> {
    match header {
        SecretHeader::Value {
            prefix: Some(prefix),
            ..
        } => {
            hostile_input::check_header_value(name, prefix).map_err(|invalid| invalid.error())?;
        }
        SecretHeader::Basic { username, .. } => {
            hostile_input::check_header_value(name, username).map_err(|invalid| invalid.error())?;
        }
        SecretHeader::Value { prefix: None, .. } => {}
    }
    Ok(())
}

/// Checks `secret_headers` on a seed or enqueue (ADRs 0033, 0092 and 0104):
/// refuses invalid HTTP header names, case-insensitive duplicates or overlap
/// with `plain_headers` (`invalid_params`), CR/LF/NUL characters
/// (`header_value_invalid`), and forbidden headers other than `Authorization`
/// carrying a Secret placeholder optionally after an auth scheme
/// (`header_forbidden`).
fn check_secret_headers(
    plain_headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretHeader>,
) -> Result<(), CallError> {
    let mut seen: Vec<&str> = Vec::with_capacity(secret_headers.len());
    for (name, header) in secret_headers {
        check_header_name(name)?;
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
        check_secret_header_value(name, header)?;
        seen.push(name);
    }
    Ok(())
}

/// A seed checked as [`check_seeds`] does, its Payload serialized once,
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

/// A transferred Crawl request checked before admission on its owning
/// Partition, with its Payload serialized once.
#[derive(Clone, Debug)]
pub(crate) struct CheckedTransferred {
    request: TransferredCrawlRequest,
    payload: Option<Arc<Payload>>,
}

impl CheckedTransferred {
    /// The checked transferred request and its serialized Payload, if any.
    pub(super) fn parts(&self) -> (&TransferredCrawlRequest, Option<&Arc<Payload>>) {
        (&self.request, self.payload.as_ref())
    }
}

/// Validates each transferred Crawl request's headers, Secret headers, Label,
/// and Payload before Frontier admission on its owning Partition (ADRs 0054,
/// 0092, and 0093).
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, `header_forbidden`,
/// `label_unknown`, or `payload_invalid`.
pub(crate) fn check_transferred(
    invariants: &Invariants,
    requests: impl IntoIterator<Item = TransferredCrawlRequest>,
    work: &CountedWork,
) -> Result<Vec<CheckedTransferred>, CallError> {
    requests
        .into_iter()
        .map(|mut request| {
            check_headers(&request.headers, &request.secret_headers)?;
            let payload = request
                .payload
                .take()
                .map(|payload| Arc::new(Payload::of(payload, work)));
            invariants
                .payloads()
                .check(&request.label, payload.as_deref(), work)?;
            Ok(CheckedTransferred { request, payload })
        })
        .collect()
}

/// Checks each of `seeds` before admission, failing at the first that does not
/// hold: a request's headers, declared Label and serialized Payload against its
/// schema and cap, and a sitemap or syndication seed's rule patterns and
/// payload-free Labels.
///
/// # Errors
///
/// `header_value_invalid`, `invalid_params`, `header_forbidden`,
/// `label_unknown`, `payload_invalid` or `pattern_unsupported`.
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

/// Compiles and validates the URL rules and payload-free Labels of a sitemap
/// or syndication seed.
fn check_source_rules(
    invariants: &Invariants,
    rules: &[SitemapRule],
    work: &CountedWork,
) -> Result<(), CallError> {
    invariants
        .frontier()
        .know_sitemap_rules(rules)
        .map_err(CallError::from)?;
    let payloads = invariants.payloads();
    rules
        .iter()
        .try_for_each(|rule| payloads.check(&rule.label, None, work))
}

/// Checks one `seed` before admission.
fn check_seed(
    invariants: &Invariants,
    mut seed: Seed,
    work: &CountedWork,
) -> Result<CheckedSeed, CallError> {
    match &mut seed {
        Seed::Request(request) => {
            check_headers(&request.headers, &request.secret_headers)?;
            let payload = request
                .payload
                .take()
                .map(|payload| Arc::new(Payload::of(payload, work)));
            invariants
                .payloads()
                .check(&request.label, payload.as_deref(), work)?;
            Ok(CheckedSeed { seed, payload })
        }
        Seed::Sitemap(sitemap) => {
            check_source_rules(invariants, &sitemap.rules, work)?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
        Seed::Syndication(syndication) => {
            check_source_rules(invariants, &syndication.rules, work)?;
            Ok(CheckedSeed {
                seed,
                payload: None,
            })
        }
    }
}
