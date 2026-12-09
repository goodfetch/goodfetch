//! Google reCAPTCHA Enterprise `CreateAssessment` oracle (#4603): replaces
//! legacy fail-open `SiteVerify` with explicit `SCORE` and `CHECKBOX` modes,
//! API-key header authentication (`x-goog-api-key`), strict score/action/
//! hostname checks, and fail-closed `out_of_quota` handling on HTTP `429` or
//! `RESOURCE_EXHAUSTED`.

use hyper::StatusCode;
use serde::Deserialize;

use super::config::{RecaptchaMode, RecaptchaSection};
use super::{ANSWER_LIMIT, Outcome, Vendor, Verdict, escape};

/// reCAPTCHA's own threshold when the configuration sets none.
const RECAPTCHA_MIN_SCORE: f64 = 0.5;

/// Default `expectedAction` in `SCORE` mode when not overridden in config.
const DEFAULT_EXPECTED_ACTION: &str = "proving_ground_verify";

/// Configured Google reCAPTCHA Enterprise verifier.
pub(super) struct Recaptcha {
    site_key: String,
    api_key: String,
    endpoint: String,
    mode: RecaptchaMode,
    min_score: f64,
    expected_action: String,
    expected_hostname: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssessmentResponse {
    error: Option<GoogleApiError>,
    token_properties: Option<TokenProperties>,
    risk_analysis: Option<RiskAnalysis>,
}

#[derive(Deserialize)]
struct GoogleApiError {
    status: Option<String>,
    code: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenProperties {
    valid: bool,
    invalid_reason: Option<String>,
    action: Option<String>,
    hostname: Option<String>,
}

#[derive(Deserialize)]
struct RiskAnalysis {
    score: Option<f64>,
}

impl Recaptcha {
    /// Builds a reCAPTCHA Enterprise verifier from its config section, API key,
    /// and optional deployed public-origin hostname.
    pub(super) fn new(
        section: &RecaptchaSection,
        api_key: String,
        origin_hostname: Option<String>,
    ) -> Self {
        let endpoint = section.endpoint.clone().unwrap_or_else(|| {
            format!(
                "https://recaptchaenterprise.googleapis.com/v1/projects/{}/assessments",
                section.project_id
            )
        });
        Self {
            site_key: section.site_key.clone(),
            api_key,
            endpoint,
            mode: section.mode,
            min_score: section.min_score.unwrap_or(RECAPTCHA_MIN_SCORE),
            expected_action: section
                .expected_action
                .clone()
                .unwrap_or_else(|| DEFAULT_EXPECTED_ACTION.to_owned()),
            expected_hostname: section.expected_hostname.clone().or(origin_hostname),
        }
    }

    /// Renders the reCAPTCHA Enterprise widget HTML for `SCORE` or `CHECKBOX` mode.
    pub(super) fn widget(&self) -> String {
        let key = escape(&self.site_key);
        match self.mode {
            RecaptchaMode::Score => {
                let action = escape(&self.expected_action);
                format!(
                    r#"<script src="https://www.google.com/recaptcha/enterprise.js?render={key}" async defer></script><input type="hidden" name="g-recaptcha-response" value=""><script>document.currentScript.closest("form").addEventListener("submit",function(e){{var f=this,i=f.querySelector('input[name="g-recaptcha-response"]');if(i.value)return;e.preventDefault();grecaptcha.enterprise.ready(function(){{grecaptcha.enterprise.execute("{key}",{{action:"{action}"}}).then(function(t){{i.value=t;f.submit();}});}});}});</script>"#
                )
            }
            RecaptchaMode::Checkbox => format!(
                r#"<script src="https://www.google.com/recaptcha/enterprise.js" async defer></script><div class="g-recaptcha" data-sitekey="{key}"></div>"#
            ),
        }
    }

    /// Calls `CreateAssessment` for `token` with `x-goog-api-key` header auth
    /// and grades the resulting assessment fail-closed.
    pub(super) async fn verify(&self, client: &reqwest::Client, token: &str) -> Verdict {
        let event = match self.mode {
            RecaptchaMode::Score => serde_json::json!({
                "token": token,
                "siteKey": self.site_key,
                "expectedAction": self.expected_action,
            }),
            RecaptchaMode::Checkbox => serde_json::json!({
                "token": token,
                "siteKey": self.site_key,
            }),
        };
        let body = serde_json::json!({ "event": event }).to_string();
        let request = client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("x-goog-api-key", &self.api_key)
            .body(body);
        let Ok(mut response) = request.send().await else {
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "unreachable");
        };
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "out_of_quota");
        }
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= ANSWER_LIMIT => {
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Ok(Some(_)) => {
                    return Verdict::new(
                        Vendor::Recaptcha,
                        Outcome::Inconclusive,
                        "answer_too_large",
                    );
                }
                Err(_) => {
                    return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "unreachable");
                }
            }
        }
        if !status.is_success() {
            if serde_json::from_slice::<AssessmentResponse>(&bytes)
                .ok()
                .and_then(|parsed| parsed.error)
                .as_ref()
                .is_some_and(is_quota_error)
            {
                return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "out_of_quota");
            }
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, &reason);
        }
        let Ok(assessment) = serde_json::from_slice::<AssessmentResponse>(&bytes) else {
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "malformed_answer");
        };
        self.judge(assessment)
    }

    fn judge(&self, assessment: AssessmentResponse) -> Verdict {
        if let Some(error) = &assessment.error {
            if is_quota_error(error) {
                return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "out_of_quota");
            }
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "vendor_error");
        }
        let Some(properties) = assessment.token_properties else {
            return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "malformed_answer");
        };
        let score = assessment.risk_analysis.and_then(|risk| risk.score);
        if !properties.valid {
            let raw = properties.invalid_reason.as_deref().unwrap_or("INVALID");
            let outcome = if matches!(raw, "SITE_MISMATCH" | "INVALID_KEY") {
                Outcome::Inconclusive
            } else {
                Outcome::Failed
            };
            let reason = raw.to_ascii_lowercase();
            return Verdict {
                score,
                ..Verdict::new(Vendor::Recaptcha, outcome, &reason)
            };
        }
        if let Some(expected_host) = &self.expected_hostname
            && !properties
                .hostname
                .as_deref()
                .is_some_and(|host| host.eq_ignore_ascii_case(expected_host))
        {
            return Verdict {
                score,
                ..Verdict::new(Vendor::Recaptcha, Outcome::Failed, "hostname_mismatch")
            };
        }
        match self.mode {
            RecaptchaMode::Score => {
                if properties.action.as_deref() != Some(self.expected_action.as_str()) {
                    return Verdict {
                        score,
                        ..Verdict::new(Vendor::Recaptcha, Outcome::Failed, "action_mismatch")
                    };
                }
                let Some(score) = score else {
                    return Verdict::new(Vendor::Recaptcha, Outcome::Inconclusive, "missing_score");
                };
                if score < self.min_score {
                    Verdict {
                        score: Some(score),
                        ..Verdict::new(Vendor::Recaptcha, Outcome::Failed, "score_below_threshold")
                    }
                } else {
                    Verdict {
                        score: Some(score),
                        ..Verdict::passed(Vendor::Recaptcha)
                    }
                }
            }
            RecaptchaMode::Checkbox => Verdict {
                score,
                ..Verdict::passed(Vendor::Recaptcha)
            },
        }
    }
}

fn is_quota_error(error: &GoogleApiError) -> bool {
    error.code == Some(429)
        || error
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("RESOURCE_EXHAUSTED"))
}
