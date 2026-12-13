//! Friendly Captcha v2 Free adapter (#4632): optional pre-release non-commercial
//! evaluation (`1,000` verifications/month). Verifies `frc-captcha-response`
//! against Friendly Captcha's v2 `siteverify` endpoint with `X-API-Key` header
//! authentication and fail-closed verdict mapping.

use hyper::StatusCode;
use serde::Deserialize;
use serde_json::json;

use super::config::FriendlyCaptchaSection;
use super::{Outcome, Vendor, Verdict, escape, read_bounded_body};

/// Friendly Captcha v2's default global verification endpoint.
const DEFAULT_ENDPOINT: &str = "https://global.frcapi.com/api/v2/captcha/siteverify";

/// Token-side error codes that reflect a bad/expired/replayed client response.
const TOKEN_ERROR_CODES: [&str; 4] = [
    "response_invalid",
    "response_missing",
    "response_timeout",
    "response_duplicate",
];

/// Vendor/configuration error codes where the verifier cannot judge the client.
const VENDOR_ERROR_CODES: [&str; 4] = [
    "auth_required",
    "auth_invalid",
    "bad_request",
    "internal_error",
];

/// Configured Friendly Captcha v2 Free verifier.
pub(super) struct FriendlyCaptcha {
    site_key: String,
    api_key: String,
    endpoint: String,
}

#[derive(Deserialize)]
struct SiteverifyResponse {
    success: Option<bool>,
    error: Option<FriendlyError>,
}

#[derive(Deserialize)]
struct FriendlyError {
    error_code: Option<String>,
}

impl FriendlyCaptcha {
    pub(super) fn new(section: &FriendlyCaptchaSection, api_key: String) -> Self {
        Self {
            site_key: section.site_key.clone(),
            api_key,
            endpoint: section
                .endpoint
                .clone()
                .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned()),
        }
    }

    /// Renders the Friendly Captcha v2 widget that posts `frc-captcha-response`.
    pub(super) fn widget(&self) -> String {
        let key = escape(&self.site_key);
        format!(
            r#"<script type="module" src="https://cdn.jsdelivr.net/npm/@friendlycaptcha/sdk@0.1.33/site.min.js" async defer></script><div class="frc-captcha" data-sitekey="{key}"></div>"#
        )
    }

    /// Calls Friendly Captcha v2 `siteverify` with `X-API-Key` and grades the
    /// response fail-closed.
    pub(super) async fn verify(&self, client: &reqwest::Client, token: &str) -> Verdict {
        let body = json!({
            "response": token,
            "sitekey": self.site_key,
        });
        let request = client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("x-api-key", &self.api_key)
            .body(body.to_string());
        let Ok(response) = request.send().await else {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "unreachable",
            );
        };
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "out_of_quota",
            );
        }
        let bytes = match read_bounded_body(response, Vendor::FriendlyCaptcha).await {
            Ok(bytes) => bytes,
            Err(verdict) => return verdict,
        };
        if !status.is_success() {
            if let Ok(parsed) = serde_json::from_slice::<SiteverifyResponse>(&bytes)
                && let Some(error) = parsed.error
                && let Some(code) = error.error_code.as_deref()
            {
                if code == "too_many_requests" {
                    return Verdict::new(
                        Vendor::FriendlyCaptcha,
                        Outcome::Inconclusive,
                        "out_of_quota",
                    );
                }
                if VENDOR_ERROR_CODES.contains(&code) {
                    return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Inconclusive, code);
                }
            }
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Inconclusive, &reason);
        }
        let Ok(answer) = serde_json::from_slice::<SiteverifyResponse>(&bytes) else {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "malformed_answer",
            );
        };
        judge(answer)
    }
}

fn judge(answer: SiteverifyResponse) -> Verdict {
    if let Some(error) = answer.error {
        let code = error.error_code.as_deref().unwrap_or("vendor_error");
        if code == "too_many_requests" {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "out_of_quota",
            );
        }
        if TOKEN_ERROR_CODES.contains(&code) {
            return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, code);
        }
        if VENDOR_ERROR_CODES.contains(&code) || answer.success != Some(false) {
            return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Inconclusive, code);
        }
        return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, code);
    }
    match answer.success {
        Some(true) => Verdict::passed(Vendor::FriendlyCaptcha),
        Some(false) => Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, "refused"),
        None => Verdict::new(
            Vendor::FriendlyCaptcha,
            Outcome::Inconclusive,
            "malformed_answer",
        ),
    }
}
