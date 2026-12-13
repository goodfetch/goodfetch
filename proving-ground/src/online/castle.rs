//! Castle.io Free (`/v1/filter`) adapter (#4632): internal Rung-2 ML
//! telemetry only (excluded from published verdict tables). Submits a client
//! `request_token` and request context with HTTP Basic auth (`:<secret>`) and
//! grades `policy.action` (`allow` vs. `challenge`/`deny`) plus optional
//! `max_risk_score`, failing closed on quota (`429`/`402`), auth, network, or
//! malformed responses.

use data_encoding::BASE64;
use hyper::StatusCode;
use hyper::header::{HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::config::CastleSection;
use super::{Outcome, Vendor, Verdict, escape, read_bounded_body};

/// Castle's default server-side filter endpoint.
const DEFAULT_ENDPOINT: &str = "https://api.castle.io/v1/filter";

/// Safe request headers forwarded into Castle's `context.headers` object
/// (never cookies or authorization headers).
const FORWARDED_HEADERS: [&str; 9] = [
    "user-agent",
    "accept",
    "accept-language",
    "accept-encoding",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "referer",
    "origin",
];

/// Configured Castle.io Free verifier.
pub(super) struct Castle {
    publishable_key: String,
    api_secret: String,
    endpoint: String,
    max_risk_score: Option<f64>,
}

#[derive(Deserialize)]
struct FilterResponse {
    #[serde(alias = "risk_score")]
    risk: Option<f64>,
    scores: Option<CastleScores>,
    policy: Option<CastlePolicy>,
    #[serde(rename = "type")]
    error_type: Option<String>,
}

#[derive(Deserialize)]
struct CastleScores {
    bot: Option<CastleScore>,
}

#[derive(Deserialize)]
struct CastleScore {
    score: Option<f64>,
}

#[derive(Deserialize)]
struct CastlePolicy {
    action: Option<String>,
}

impl Castle {
    pub(super) fn new(section: &CastleSection, api_secret: String) -> Self {
        Self {
            publishable_key: section.publishable_key.clone(),
            api_secret,
            endpoint: section
                .endpoint
                .clone()
                .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned()),
            max_risk_score: section.max_risk_score,
        }
    }

    /// Renders the Castle Browser SDK snippet and hidden `castle_request_token`
    /// form input populated on submit before posting to `/castle/verify`.
    pub(super) fn widget(&self) -> String {
        let key = escape(&self.publishable_key);
        format!(
            r#"<script src="https://d2t77mnxyo7adj.cloudfront.net/v1/c.js?{key}" async defer></script><input type="hidden" name="castle_request_token" value=""><script>document.currentScript.closest("form").addEventListener("submit",function(e){{var f=this,i=f.querySelector('input[name="castle_request_token"]');if(i.value||!window.Castle||typeof window.Castle.createRequestToken!=="function")return;e.preventDefault();window.Castle.createRequestToken().then(function(t){{i.value=t;f.submit();}});}});</script>"#
        )
    }

    /// Calls Castle `/v1/filter` with HTTP Basic auth (`:<secret>`) and grades
    /// the returned policy and risk score fail-closed.
    pub(super) async fn verify(
        &self,
        client: &reqwest::Client,
        request_token: &str,
        headers: &HeaderMap,
    ) -> Verdict {
        let auth = format!(
            "Basic {}",
            BASE64.encode(format!(":{}", self.api_secret).as_bytes())
        );
        let payload = json!({
            "type": "$custom",
            "name": "proving_ground_verify",
            "request_token": request_token,
            "context": {
                "ip": client_ip(headers),
                "headers": forwarded_headers(headers),
            },
        });
        let request = client
            .post(&self.endpoint)
            .header("authorization", auth)
            .header("content-type", "application/json")
            .body(payload.to_string());
        let Ok(response) = request.send().await else {
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "unreachable");
        };
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::PAYMENT_REQUIRED {
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "out_of_quota");
        }
        let bytes = match read_bounded_body(response, Vendor::Castle).await {
            Ok(bytes) => bytes,
            Err(verdict) => return verdict,
        };
        if !status.is_success() {
            if serde_json::from_slice::<FilterResponse>(&bytes)
                .ok()
                .and_then(|parsed| parsed.error_type)
                .as_deref()
                .is_some_and(is_quota_error_type)
            {
                return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "out_of_quota");
            }
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, &reason);
        }
        let Ok(answer) = serde_json::from_slice::<FilterResponse>(&bytes) else {
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "malformed_answer");
        };
        self.judge(answer)
    }

    fn judge(&self, answer: FilterResponse) -> Verdict {
        if answer
            .error_type
            .as_deref()
            .is_some_and(is_quota_error_type)
        {
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "out_of_quota");
        }
        let score = answer.risk.or_else(|| {
            answer
                .scores
                .and_then(|scores| scores.bot)
                .and_then(|bot| bot.score)
        });
        let action = answer
            .policy
            .and_then(|policy| policy.action)
            .map(|action| action.to_ascii_lowercase());
        match action.as_deref() {
            Some("allow") => {
                if let Some(max_risk) = self.max_risk_score {
                    let Some(risk_score) = score else {
                        return Verdict::new(
                            Vendor::Castle,
                            Outcome::Inconclusive,
                            "missing_score",
                        );
                    };
                    if risk_score > max_risk {
                        return Verdict {
                            score: Some(risk_score),
                            ..Verdict::new(
                                Vendor::Castle,
                                Outcome::Failed,
                                "risk_score_above_threshold",
                            )
                        };
                    }
                }
                Verdict {
                    score,
                    ..Verdict::passed(Vendor::Castle)
                }
            }
            Some("challenge") => Verdict {
                score,
                ..Verdict::new(Vendor::Castle, Outcome::Failed, "challenge")
            },
            Some("deny") => Verdict {
                score,
                ..Verdict::new(Vendor::Castle, Outcome::Failed, "deny")
            },
            _ => Verdict::new(Vendor::Castle, Outcome::Inconclusive, "malformed_answer"),
        }
    }
}

fn is_quota_error_type(error_type: &str) -> bool {
    let lower = error_type.to_ascii_lowercase();
    lower.contains("rate_limit") || lower.contains("quota") || lower.contains("limit_exceeded")
}

fn client_ip(headers: &HeaderMap) -> String {
    if let Some(ip) = headers
        .get("cf-connecting-ip")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return ip.to_owned();
    }
    if let Some(ip) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return ip.to_owned();
    }
    "127.0.0.1".to_owned()
}

fn forwarded_headers(headers: &HeaderMap) -> Value {
    let mut map = Map::new();
    for name in FORWARDED_HEADERS {
        if let Some(value) = headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
        {
            map.insert(name.to_owned(), Value::String(value.to_owned()));
        }
    }
    Value::Object(map)
}
