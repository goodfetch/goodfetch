//! Path, query, and optional `hello` header parsing for the HTTP listener's
//! Records route (`GET /v1/runs/<run>/datasets/<dataset>/records`, ADRs 0027
//! and 0049; spec #611, issue 1525).

use std::collections::BTreeMap;

use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product, ProtocolVersion};
use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_protocol::http_listener::{
    HEADER_FORM, HEADER_PRODUCT, HEADER_PROTOCOL, parse_product,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;
use hyper::header::HeaderMap;
use serde_json::Map;

use crate::call_error::CallError;

use super::{header_str, parse_form_header};

/// Matches `/v1/runs/<run>/datasets/<dataset>/records` and returns the raw
/// `<run>` and `<dataset>` path segments when neither contains `/`.
pub(super) fn parse_records_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/runs/")?;
    let rest = rest.strip_suffix("/records")?;
    let (run, dataset) = rest.split_once("/datasets/")?;
    if run.is_empty() || dataset.is_empty() || run.contains('/') || dataset.contains('/') {
        return None;
    }
    Some((run, dataset))
}

fn percent_decode_segment(raw: &str, label: &str) -> Result<String, CallError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid percent-encoding in `{label}` path segment"),
                ));
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).map_err(|_| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid percent-encoding in `{label}` path segment"),
                )
            })?;
            let value = u8::from_str_radix(hex, 16).map_err(|_| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid percent-encoding in `{label}` path segment"),
                )
            })?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`{label}` path segment is not valid UTF-8"),
        )
    })
}

pub(super) fn parse_records_segments(
    raw_run: &str,
    raw_dataset: &str,
) -> Result<(RunId, String), CallError> {
    let run_text = percent_decode_segment(raw_run, "run")?;
    let run_id = RunId::parse(&run_text).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("invalid `run` path segment: {error}"),
        )
    })?;
    let dataset = percent_decode_segment(raw_dataset, "dataset")?;
    if dataset.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`dataset` path segment must not be empty",
        ));
    }
    Ok((run_id, dataset))
}

pub(super) fn parse_records_query(query: Option<&str>) -> Result<(u64, Option<u64>), CallError> {
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "from" => {
                    let parsed = value.parse::<u64>().map_err(|_| {
                        CallError::protocol(
                            ProtocolFailure::InvalidParams,
                            format!("invalid `from` query parameter `{value}`"),
                        )
                    })?;
                    if parsed < 1 {
                        return Err(CallError::protocol(
                            ProtocolFailure::InvalidParams,
                            "`from` must be a whole Record number from 1",
                        ));
                    }
                    from = Some(parsed);
                }
                "to" => {
                    let parsed = value.parse::<u64>().map_err(|_| {
                        CallError::protocol(
                            ProtocolFailure::InvalidParams,
                            format!("invalid `to` query parameter `{value}`"),
                        )
                    })?;
                    if parsed < 1 {
                        return Err(CallError::protocol(
                            ProtocolFailure::InvalidParams,
                            "`to` must be a whole Record number from 1",
                        ));
                    }
                    to = Some(parsed);
                }
                _ => {}
            }
        }
    }
    let from = from.unwrap_or(1);
    if let Some(to_val) = to
        && to_val < from
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("`to` ({to_val}) must be at least `from` ({from})"),
        ));
    }
    Ok((from, to))
}

/// Parses optional `Goodfetch-Protocol`, `Goodfetch-Product` and
/// `Goodfetch-Form` headers on `GET /v1/runs/<run>/datasets/<dataset>/records`:
/// returns `Ok(None)` when none of those headers is sent, and validates any
/// subset that is present.
pub(super) fn parse_optional_hello_headers(
    headers: &HeaderMap,
    product_version: &ProductVersion,
) -> Result<Option<HelloParams>, CallError> {
    let has_protocol = headers.contains_key(HEADER_PROTOCOL);
    let has_product = headers.contains_key(HEADER_PRODUCT);
    let has_form = headers.contains_key(HEADER_FORM);
    if !has_protocol && !has_product && !has_form {
        return Ok(None);
    }
    let protocol_version = if has_protocol {
        let text = header_str(headers, HEADER_PROTOCOL)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "invalid `Goodfetch-Protocol` header",
                )
            })?;
        text.parse::<ProtocolVersion>().map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("invalid `Goodfetch-Protocol` header: {error}"),
            )
        })?
    } else {
        PROTOCOL_VERSION
    };
    let needs = if has_product {
        let text = header_str(headers, HEADER_PRODUCT)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "invalid `Goodfetch-Product` header",
                )
            })?;
        Some(parse_product(text).ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("invalid `Goodfetch-Product` header `{text}`"),
            )
        })?)
    } else {
        Some(Product::Foxhound)
    };
    let form = parse_form_header(headers)?;
    Ok(Some(HelloParams {
        protocol_version,
        surface: Surface::HttpListener,
        client_surface: None,
        needs,
        product_version: product_version.clone(),
        token: None,
        form: Some(form),
        log_level: None,
        settings: Map::new(),
        handlers: BTreeMap::new(),
        keep_daemon_alive: false,
    }))
}
