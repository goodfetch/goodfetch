//! The Fetch backend's cases (`conformance/fetch-backend/cases.toml`): the
//! request each case sends with `fetch.request`, and the checks of what an
//! implementation answers for it and what the Proving ground observed
//! (ADR 0033; spec #597, issues 1103 and 1124).

use goodfetch_protocol::plugin::net::{NetFetchBody, NetFetchHeader};
use goodfetch_protocol::result_document::CaseCheck;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::foxhound::FETCH_KIND;
use crate::proving_ground::{HarnessAnswer, HarnessCall, ProvingGround, ReceivedRequests};

/// The Plugin kind name, validated at compile time against `foxhound_names`.
pub(super) const KIND: &str = FETCH_KIND;

/// The method every case calls.
pub(super) const METHOD: &str = "fetch.request";

/// The target URL sent to `fetch.request` for the basic `transport` capability.
const URL: &str = "https://shop.test/kettle";

/// The Proving ground's HTTP/2 host (ADR 0118).
const HTTP2_HOST: &str = "h2.fetch-edge.test";

/// The Proving ground's fetch-edge host used for forward-proxy verification.
const PROXY_TARGET_HOST: &str = "fetch-edge.test";

/// Path probed on [`HTTP2_HOST`] to prove HTTP/2 negotiation.
const HTTP2_PATH: &str = "/capability/http2";

/// Path probed on [`PROXY_TARGET_HOST`] to prove forward-proxy relay.
const PROXIES_PATH: &str = "/capability/proxies";

/// Path probed on [`HTTP2_HOST`] to prove browser TLS impersonation.
const TLS_IMPERSONATION_PATH: &str = "/capability/tls-impersonation";

/// TLS extensions characteristic of browser TLS impersonation (Chrome, Firefox,
/// Safari, and `wreq` profiles) that stock libraries such as rustls do not
/// advertise: SCT (18), `compress_certificate` (27), `delegated_credentials`
/// (34), and ALPS (17513 / 17613).
const BROWSER_TLS_EXTENSIONS: [u64; 5] = [18, 27, 34, 17513, 17613];

/// Minimum cipher-suite count advertised by modern browser TLS `ClientHello`s
/// (stock rustls advertises 9; Chrome/Firefox/Safari advertise 15 or more).
const MIN_BROWSER_CIPHERS: usize = 15;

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

/// Extracts the TCP port from a Proving ground `host:port` address.
fn proving_ground_port(proving_ground: Option<&ProvingGround>) -> Option<String> {
    let HarnessAnswer::Address(address) = proving_ground?.harness(HarnessCall::Address).ok()?
    else {
        return None;
    };
    address.rsplit_once(':').map(|(_, port)| port.to_owned())
}

/// Builds `scheme://host[:port]path` targeting the running Proving ground.
fn proving_ground_url(
    scheme: &str,
    host: &str,
    path: &str,
    proving_ground: Option<&ProvingGround>,
) -> String {
    match proving_ground_port(proving_ground) {
        Some(port) => format!("{scheme}://{host}:{port}{path}"),
        None => format!("{scheme}://{host}{path}"),
    }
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

/// The params of the `http2` capability case against the Proving ground's
/// HTTP/2 host (`h2.fetch-edge.test`).
pub(super) fn http2_params(proving_ground: Option<&ProvingGround>) -> Value {
    json!({
        "url": proving_ground_url("https", HTTP2_HOST, HTTP2_PATH, proving_ground),
        "method": "GET",
        "headers": [{ "name": "accept", "value": "text/html" }],
    })
}

/// The params of the `proxies` capability case through the Proving ground's
/// `open` forward proxy.
pub(super) fn proxies_params(proving_ground: Option<&ProvingGround>) -> Value {
    let open_proxy = proving_ground
        .and_then(|pg| pg.harness(HarnessCall::Bootstrap).ok())
        .and_then(|answer| match answer {
            HarnessAnswer::Bootstrap(bootstrap) => bootstrap.fixtures,
            _ => None,
        })
        .and_then(|fixtures| fixtures.proxies.get("open").cloned())
        .map(|address| format!("http://{address}"));
    let mut params = json!({
        "url": proving_ground_url("http", PROXY_TARGET_HOST, PROXIES_PATH, proving_ground),
        "method": "GET",
        "headers": [{ "name": "accept", "value": "text/html" }],
    });
    if let Some(proxy) = open_proxy {
        params["proxy"] = Value::String(proxy);
    }
    params
}

/// The params of the `tls_impersonation` capability case against the Proving
/// ground over TLS.
pub(super) fn tls_impersonation_params(proving_ground: Option<&ProvingGround>) -> Value {
    json!({
        "url": proving_ground_url("https", HTTP2_HOST, TLS_IMPERSONATION_PATH, proving_ground),
        "method": "GET",
        "headers": [{ "name": "accept", "value": "text/html" }],
    })
}

/// The checks of `answer`, what an implementation answered for
/// `fetch.request`.
pub(super) fn checks(answer: &Value) -> Vec<CaseCheck> {
    let result = parse_result(answer);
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

/// Checks that `answer` succeeded and the Proving ground observed an HTTP/2
/// request on [`HTTP2_HOST`] for [`HTTP2_PATH`].
pub(super) fn http2_checks(
    answer: &Value,
    proving_ground: Option<&ProvingGround>,
) -> Vec<CaseCheck> {
    let mut list = ok_response_checks(answer);
    let observed_h2 = proving_ground
        .and_then(|pg| pg.harness(HarnessCall::ReceivedRequests).ok())
        .is_some_and(|answer| {
            let HarnessAnswer::ReceivedRequests(requests) = answer else {
                return false;
            };
            requests.of_the_case().any(|request| {
                request.host == HTTP2_HOST
                    && request.target == HTTP2_PATH
                    && request.protocol == "h2"
                    && request.http2.is_some()
            })
        });
    list.push(CaseCheck {
        name: "the Proving ground's HTTP/2 host observed the request over `h2`".to_owned(),
        passed: observed_h2,
    });
    list
}

/// Checks that `answer` succeeded and the Proving ground observed the request
/// relayed through its `open` forward proxy.
pub(super) fn proxies_checks(
    answer: &Value,
    proving_ground: Option<&ProvingGround>,
) -> Vec<CaseCheck> {
    let mut list = ok_response_checks(answer);
    let observed_relayed = proving_ground
        .and_then(|pg| pg.harness(HarnessCall::Observations { fresh: false }).ok())
        .is_some_and(|answer| {
            let HarnessAnswer::Observations(observations) = answer else {
                return false;
            };
            request_arrived_via_open_proxy(&observations)
        });
    list.push(CaseCheck {
        name: "the Proving ground observed the request relayed through its `open` forward proxy"
            .to_owned(),
        passed: observed_relayed,
    });
    list
}

/// Checks that `answer` succeeded and the Proving ground observed a browser
/// TLS ClientHello fingerprint on [`HTTP2_HOST`] for [`TLS_IMPERSONATION_PATH`].
pub(super) fn tls_impersonation_checks(
    answer: &Value,
    proving_ground: Option<&ProvingGround>,
) -> Vec<CaseCheck> {
    let mut list = ok_response_checks(answer);
    let observed_impersonation = proving_ground
        .and_then(|pg| pg.harness(HarnessCall::ReceivedRequests).ok())
        .is_some_and(|answer| {
            let HarnessAnswer::ReceivedRequests(requests) = answer else {
                return false;
            };
            requests.of_the_case().any(|request| {
                request.host == HTTP2_HOST
                    && request.target == TLS_IMPERSONATION_PATH
                    && request.tls.as_ref().is_some_and(is_browser_tls_fingerprint)
            })
        });
    list.push(CaseCheck {
        name: "the Proving ground observed a browser TLS ClientHello fingerprint".to_owned(),
        passed: observed_impersonation,
    });
    list
}

fn parse_result(answer: &Value) -> Option<ResultShape> {
    answer
        .get("result")
        .and_then(|result| ResultShape::deserialize(result).ok())
}

fn ok_response_checks(answer: &Value) -> Vec<CaseCheck> {
    let result = parse_result(answer);
    vec![
        CaseCheck {
            name: "the answer is `{ status, headers, body }` and no other field".to_owned(),
            passed: result.is_some(),
        },
        CaseCheck {
            name: "the answer carries HTTP 200 and a non-empty body".to_owned(),
            passed: result
                .as_ref()
                .is_some_and(|result| result.status == 200 && !result.body.bytes().is_empty()),
        },
    ]
}

fn request_arrived_via_open_proxy(observations: &Value) -> bool {
    let Ok(requests) = ReceivedRequests::read(observations) else {
        return false;
    };
    let Some(connections) = observations.get("connections").and_then(Value::as_array) else {
        return false;
    };
    let Some(relays) = observations.get("relays").and_then(Value::as_array) else {
        return false;
    };
    requests.of_the_case().any(|request| {
        if request.host != PROXY_TARGET_HOST || request.target != PROXIES_PATH {
            return false;
        }
        let Some(relay_id) = connections
            .iter()
            .find(|conn| conn.get("id").and_then(Value::as_u64) == Some(request.connection))
            .and_then(|conn| conn.get("relay"))
            .and_then(Value::as_u64)
        else {
            return false;
        };
        relays.iter().any(|relay| {
            relay.get("id").and_then(Value::as_u64) == Some(relay_id)
                && relay.get("proxy").and_then(Value::as_str) == Some("open")
                && relay.get("outcome").and_then(Value::as_str) == Some("relayed")
        })
    })
}

fn is_browser_tls_fingerprint(tls: &Value) -> bool {
    let is_tls13 = tls.get("version").and_then(Value::as_str) == Some("13");
    let offers_h2 = tls
        .get("alpn")
        .and_then(Value::as_array)
        .is_some_and(|alpn| alpn.iter().any(|entry| entry.as_str() == Some("h2")));
    let has_browser_ciphers = tls
        .get("ciphers")
        .and_then(Value::as_array)
        .is_some_and(|ciphers| ciphers.len() >= MIN_BROWSER_CIPHERS);
    let has_browser_extension =
        tls.get("extensions")
            .and_then(Value::as_array)
            .is_some_and(|extensions| {
                extensions
                    .iter()
                    .filter_map(Value::as_u64)
                    .any(|ext| BROWSER_TLS_EXTENSIONS.contains(&ext))
            });
    is_tls13 && offers_h2 && has_browser_ciphers && has_browser_extension
}
