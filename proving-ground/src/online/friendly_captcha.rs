//! Friendly Captcha v2 Free server-side verifier (`#4632`).

use hyper::StatusCode;
use serde::Deserialize;

use super::config::FriendlyCaptchaSection;
use super::{Outcome, Vendor, Verdict, escape, read_bounded_body};

/// Friendly Captcha v2's default global verification endpoint.
const FRIENDLY_CAPTCHA_DEFAULT_ENDPOINT: &str =
    "https://global.frcapi.com/api/v2/captcha/siteverify";

/// Token-side error codes for Friendly Captcha v2.
const FRIENDLY_CAPTCHA_TOKEN_ERRORS: [&str; 4] = [
    "response_invalid",
    "response_missing",
    "response_timeout",
    "response_duplicate",
];

/// Vendor/configuration error codes for Friendly Captcha v2.
const FRIENDLY_CAPTCHA_VENDOR_ERRORS: [&str; 4] = [
    "auth_required",
    "auth_invalid",
    "bad_request",
    "internal_error",
];

/// Configured Friendly Captcha v2 Free verifier (`#4632`).
pub(super) struct FriendlyCaptcha {
    site_key: String,
    api_key: String,
    endpoint: String,
}

#[derive(Deserialize)]
struct FriendlyCaptchaResponse {
    success: Option<bool>,
    error: Option<FriendlyCaptchaError>,
}

#[derive(Deserialize)]
struct FriendlyCaptchaError {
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
                .unwrap_or_else(|| FRIENDLY_CAPTCHA_DEFAULT_ENDPOINT.to_owned()),
        }
    }

    pub(super) fn widget(&self) -> String {
        let key = escape(&self.site_key);
        format!(
            r#"<script type="module" src="https://cdn.jsdelivr.net/npm/@friendlycaptcha/sdk@0.1.33/site.min.js" async defer></script><div class="frc-captcha" data-sitekey="{key}"></div>"#
        )
    }

    pub(super) async fn verify(&self, client: &reqwest::Client, token: &str) -> Verdict {
        let body = serde_json::json!({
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
            if let Ok(parsed) = serde_json::from_slice::<FriendlyCaptchaResponse>(&bytes)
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
                if FRIENDLY_CAPTCHA_TOKEN_ERRORS.contains(&code) {
                    return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, code);
                }
                if FRIENDLY_CAPTCHA_VENDOR_ERRORS.contains(&code) {
                    return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Inconclusive, code);
                }
            }
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Inconclusive, &reason);
        }
        let Ok(answer) = serde_json::from_slice::<FriendlyCaptchaResponse>(&bytes) else {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "malformed_answer",
            );
        };
        judge_friendly_captcha(answer)
    }
}

fn judge_friendly_captcha(answer: FriendlyCaptchaResponse) -> Verdict {
    if let Some(error) = answer.error {
        let code = error.error_code.as_deref().unwrap_or("vendor_error");
        if code == "too_many_requests" {
            return Verdict::new(
                Vendor::FriendlyCaptcha,
                Outcome::Inconclusive,
                "out_of_quota",
            );
        }
        if FRIENDLY_CAPTCHA_TOKEN_ERRORS.contains(&code) {
            return Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, code);
        }
        if FRIENDLY_CAPTCHA_VENDOR_ERRORS.contains(&code) || answer.success != Some(false) {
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
