//! The Fetch backend's cases (`conformance/fetch-backend/cases.toml`): the
//! request each case sends with `fetch.request`, and the checks of what an
//! implementation answers for it.

use goodfetch_protocol::plugin::net::{NetFetchBody, NetFetchHeader};
use goodfetch_protocol::result_document::CaseCheck;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::foxhound::FETCH_KIND;

/// The Plugin kind name, validated at compile time against `foxhound_names`.
pub(super) const KIND: &str = FETCH_KIND;

/// The method every case calls.
pub(super) const METHOD: &str = "fetch.request";

/// The target URL sent to `fetch.request`.
const URL: &str = "https://shop.test/kettle";

/// Local wire shape matching `goodfetch_protocol::foxhound::fetch::FetchRequestResult`
/// without importing the `foxhound` module outside `crates/foxhound/` (ADR 0099).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultShape {
    status: u16,
    #[expect(
        dead_code,
        reason = "deserialized to enforce that `headers` is present and well-typed"
    )]
    headers: Vec<NetFetchHeader>,
    body: NetFetchBody,
}

/// The params of `fetch.request`, with a field a newer engine adds when
/// `newer`.
pub(super) fn params(newer: bool) -> Value {
    let mut params = json!({
        "url": URL,
        "method": "GET",
        "headers": [{ "name": "accept", "value": "text/html" }],
    });
    if newer {
        params["added_in_a_minor"] = json!(1);
    }
    params
}

/// The checks of `answer`, what an implementation answered for
/// `fetch.request`.
pub(super) fn checks(answer: &Value) -> Vec<CaseCheck> {
    let result = answer
        .get("result")
        .and_then(|result| ResultShape::deserialize(result).ok());
    vec![
        CaseCheck {
            name: "the answer is `{ status, headers, body }` and no other field".to_owned(),
            passed: result.is_some(),
        },
        CaseCheck {
            name: "the status is a valid HTTP status code and the body is present".to_owned(),
            passed: result.as_ref().is_some_and(|result| {
                (100..=599).contains(&result.status) && !result.body.bytes().is_empty()
            }),
        },
    ]
}
