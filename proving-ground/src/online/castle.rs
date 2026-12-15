//! Castle.io Free browser-SDK telemetry verifier (`#4632`, internal Rung-2
//! telemetry only).

use data_encoding::BASE64;
use hyper::StatusCode;
use hyper::header::HeaderMap;
use serde::Deserialize;

use super::config::CastleSection;
use super::{Outcome, Vendor, Verdict, js_string_literal, read_bounded_body};

/// Castle's default server-side filter endpoint.
const CASTLE_DEFAULT_ENDPOINT: &str = "https://api.castle.io/v1/filter";

/// Safe request headers forwarded into Castle's `context.headers` object
/// (never cookies or authorization headers).
const CASTLE_FORWARDED_HEADERS: [&str; 9] = [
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

/// Configured Castle.io Free verifier (`#4632`, internal Rung-2 telemetry only).
pub(super) struct Castle {
    publishable_key: String,
    api_secret: String,
    endpoint: String,
    max_risk_score: Option<f64>,
}

#[derive(Deserialize)]
struct CastleFilterResponse {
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
                .unwrap_or_else(|| CASTLE_DEFAULT_ENDPOINT.to_owned()),
            max_risk_score: section.max_risk_score,
        }
    }

    pub(super) fn widget(&self) -> String {
        let pk = js_string_literal(&self.publishable_key);
        format!(
            r#"<script src="https://cdn.jsdelivr.net/npm/@castleio/castle-js@2.2.0/dist/castle.browser.js"></script><input type="hidden" name="castle_request_token" value=""><script>(function(){{if(window.Castle&&typeof window.Castle.configure==="function"){{window.Castle.configure({{pk:{pk}}});}}document.currentScript.closest("form").addEventListener("submit",function(e){{var f=this,i=f.querySelector('input[name="castle_request_token"]');if(i.value||!window.Castle||typeof window.Castle.createRequestToken!=="function")return;e.preventDefault();window.Castle.createRequestToken().then(function(t){{i.value=t;f.submit();}});}});}})();</script>"#
        )
    }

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
        let payload = serde_json::json!({
            "type": "$custom",
            "name": "proving_ground_verify",
            "request_token": request_token,
            "context": {
                "ip": castle_client_ip(headers),
                "headers": castle_forwarded_headers(headers),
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
            if serde_json::from_slice::<CastleFilterResponse>(&bytes)
                .ok()
                .and_then(|parsed| parsed.error_type)
                .as_deref()
                .is_some_and(is_castle_quota_error_type)
            {
                return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "out_of_quota");
            }
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, &reason);
        }
        let Ok(answer) = serde_json::from_slice::<CastleFilterResponse>(&bytes) else {
            return Verdict::new(Vendor::Castle, Outcome::Inconclusive, "malformed_answer");
        };
        self.judge(answer)
    }

    fn judge(&self, answer: CastleFilterResponse) -> Verdict {
        if answer
            .error_type
            .as_deref()
            .is_some_and(is_castle_quota_error_type)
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

fn is_castle_quota_error_type(error_type: &str) -> bool {
    let lower = error_type.to_ascii_lowercase();
    lower.contains("rate_limit") || lower.contains("quota") || lower.contains("limit_exceeded")
}

fn castle_client_ip(headers: &HeaderMap) -> String {
    if let Some(ip) = headers
        .get("cf-connecting-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<std::net::IpAddr>().ok())
    {
        return ip.to_string();
    }
    if let Some(ip) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .and_then(|value| value.trim().parse::<std::net::IpAddr>().ok())
    {
        return ip.to_string();
    }
    "127.0.0.1".to_owned()
}

fn castle_forwarded_headers(headers: &HeaderMap) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for name in CASTLE_FORWARDED_HEADERS {
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            map.insert(name.to_owned(), serde_json::Value::String(value.to_owned()));
        }
    }
    serde_json::Value::Object(map)
}
