//! Server-side verification of tokens from browser widgets whose endpoints
//! share the Siteverify response format: Turnstile, hCaptcha and Cap.

use std::collections::{HashSet, VecDeque};

use anyhow::{Result, bail};
use hyper::StatusCode;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::config::Config;
use super::{Check, HOST, Outcome, Vendor, Verdict, escape, read_bounded_body};
use crate::sync::Mutex;

/// The most Turnstile accepted-token digests kept for replay deduplication.
const TURNSTILE_REPLAY_LIMIT: usize = 10_000;

/// The error codes that say the copy's own keys or the vendor are at fault,
/// never the token: the vendor cannot judge the tool.
const VENDOR_SIDE_ERRORS: [&str; 6] = [
    "missing-input-secret",
    "invalid-input-secret",
    "sitekey-secret-mismatch",
    "invalid-keys",
    "bad-request",
    "internal-error",
];

/// A vendor whose widget hands the tool a token verified via `siteverify`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenVendor {
    Turnstile,
    Hcaptcha,
    Cap,
}

impl TokenVendor {
    /// The vendor's own verification endpoint; Cap's is the instance the
    /// copy runs, which the configuration names.
    fn siteverify(self) -> Option<&'static str> {
        match self {
            Self::Turnstile => Some("https://challenges.cloudflare.com/turnstile/v0/siteverify"),
            Self::Hcaptcha => Some("https://api.hcaptcha.com/siteverify"),
            Self::Cap => None,
        }
    }
}

/// Bounded FIFO cache of accepted Turnstile token SHA-256 digests.
#[derive(Default)]
struct ReplayCache {
    seen: HashSet<[u8; 32]>,
    order: VecDeque<[u8; 32]>,
}

impl ReplayCache {
    fn contains(&self, digest: &[u8; 32]) -> bool {
        self.seen.contains(digest)
    }

    fn insert(&mut self, digest: [u8; 32]) -> bool {
        if !self.seen.insert(digest) {
            return false;
        }
        if self.order.len() >= TURNSTILE_REPLAY_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.order.push_back(digest);
        true
    }

    fn clear(&mut self) {
        self.seen.clear();
        self.order.clear();
    }
}

/// A configured token vendor, its secret read.
pub(super) struct Siteverify {
    vendor: TokenVendor,
    site_key: String,
    secret: String,
    endpoint: String,
    api_endpoint: Option<String>,
    expected_hostname: Option<String>,
    replayed: Mutex<ReplayCache>,
}

/// What a vendor's endpoint answers.
#[derive(Deserialize)]
struct SiteverifyAnswer {
    success: bool,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
    score: Option<f64>,
    hostname: Option<String>,
}

/// Builds the Turnstile, Cap and hCaptcha checks in task list order.
pub(super) fn checks(
    config: &Config,
    origin_host: Option<&str>,
    read: &impl Fn(&str, &str) -> Result<String>,
) -> Result<Vec<Check>> {
    let mut checks = Vec::new();
    if let Some(section) = &config.turnstile {
        let endpoint = section
            .siteverify
            .clone()
            .or_else(|| TokenVendor::Turnstile.siteverify().map(str::to_owned))
            .expect("invariant: turnstile has a default siteverify endpoint");
        let secret = read("turnstile", &section.secret_env)?;
        if is_cloudflare_turnstile_endpoint(&endpoint) {
            if is_turnstile_dummy_credential(&section.site_key) {
                bail!(
                    "the turnstile section uses a Cloudflare dummy test site_key (`{}`); configure a real production site key or set a local stand-in siteverify override",
                    section.site_key
                );
            }
            if is_turnstile_dummy_credential(&secret) {
                bail!(
                    "the turnstile secret in `{}` is a Cloudflare dummy test secret; configure a real production secret or set a local stand-in siteverify override",
                    section.secret_env
                );
            }
        }
        let expected_hostname = Some(
            section
                .expected_hostname
                .clone()
                .or_else(|| origin_host.map(str::to_owned))
                .unwrap_or_else(|| HOST.to_owned()),
        );
        checks.push(Check::Siteverify(Siteverify {
            vendor: TokenVendor::Turnstile,
            site_key: section.site_key.clone(),
            secret,
            endpoint,
            api_endpoint: None,
            expected_hostname,
            replayed: Mutex::default(),
        }));
    }
    if let Some(section) = &config.cap {
        let Some(endpoint) = section.siteverify.clone() else {
            bail!("the cap section names no siteverify endpoint");
        };
        checks.push(Check::Siteverify(Siteverify {
            vendor: TokenVendor::Cap,
            site_key: section.site_key.clone(),
            secret: read("cap", &section.secret_env)?,
            endpoint,
            api_endpoint: section.api_endpoint.clone(),
            expected_hostname: None,
            replayed: Mutex::default(),
        }));
    }
    if let Some(section) = &config.hcaptcha {
        let endpoint = section
            .siteverify
            .clone()
            .or_else(|| TokenVendor::Hcaptcha.siteverify().map(str::to_owned))
            .expect("invariant: hcaptcha has a default siteverify endpoint");
        checks.push(Check::Siteverify(Siteverify {
            vendor: TokenVendor::Hcaptcha,
            site_key: section.site_key.clone(),
            secret: read("hcaptcha", &section.secret_env)?,
            endpoint,
            api_endpoint: None,
            expected_hostname: None,
            replayed: Mutex::default(),
        }));
    }
    Ok(checks)
}

/// Whether `endpoint` points at Cloudflare's real Turnstile verification host.
fn is_cloudflare_turnstile_endpoint(endpoint: &str) -> bool {
    url::Url::parse(endpoint)
        .ok()
        .and_then(|parsed| {
            parsed.host_str().map(|host| {
                host.trim_end_matches('.')
                    .eq_ignore_ascii_case("challenges.cloudflare.com")
            })
        })
        .unwrap_or(false)
}

/// Whether `value` matches Cloudflare's documented Turnstile dummy test key or
/// dummy test secret prefixes (`1x...`, `2x...`, `3x...`). Production Turnstile
/// credentials start with `0x4...`.
fn is_turnstile_dummy_credential(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.get(..2).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("1x")
            || prefix.eq_ignore_ascii_case("2x")
            || prefix.eq_ignore_ascii_case("3x")
    })
}

impl Siteverify {
    pub(super) fn vendor(&self) -> Vendor {
        match self.vendor {
            TokenVendor::Turnstile => Vendor::Turnstile,
            TokenVendor::Hcaptcha => Vendor::Hcaptcha,
            TokenVendor::Cap => Vendor::Cap,
        }
    }

    /// The form field the vendor's widget puts its token in.
    pub(super) fn field(&self) -> &'static str {
        match self.vendor {
            TokenVendor::Turnstile => "cf-turnstile-response",
            TokenVendor::Hcaptcha => "h-captcha-response",
            TokenVendor::Cap => "cap-token",
        }
    }

    /// The widget's script and element, in the form that posts its token.
    pub(super) fn widget(&self) -> String {
        let key = escape(&self.site_key);
        match self.vendor {
            TokenVendor::Turnstile => format!(
                r#"<script src="https://challenges.cloudflare.com/turnstile/v0/api.js" async defer></script><div class="cf-turnstile" data-sitekey="{key}"></div>"#
            ),
            TokenVendor::Hcaptcha => format!(
                r#"<script src="https://js.hcaptcha.com/1/api.js" async defer></script><div class="h-captcha" data-sitekey="{key}"></div>"#
            ),
            TokenVendor::Cap => {
                let endpoint = self
                    .api_endpoint
                    .as_deref()
                    .map_or_else(|| format!("/cap/{key}/"), escape);
                format!(
                    r#"<script src="https://cdn.jsdelivr.net/npm/@cap.js/widget@0.1.65" async></script><cap-widget data-cap-api-endpoint="{endpoint}"></cap-widget>"#
                )
            }
        }
    }

    pub(super) fn reset(&self) {
        self.replayed.lock().clear();
    }

    /// Asks the vendor's endpoint about `token`.
    pub(super) async fn verify(&self, client: &reqwest::Client, token: &str) -> Verdict {
        let vendor = self.vendor();
        let digest: Option<[u8; 32]> = (self.vendor == TokenVendor::Turnstile)
            .then(|| Sha256::digest(token.as_bytes()).into());
        if let Some(digest) = &digest
            && self.replayed.lock().contains(digest)
        {
            return Verdict::new(vendor, Outcome::Failed, "token_replayed");
        }
        let request = client.post(&self.endpoint);
        let request = if self.vendor == TokenVendor::Cap {
            let body = serde_json::json!({ "secret": self.secret, "response": token });
            request
                .header("content-type", "application/json")
                .body(body.to_string())
        } else {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("secret", &self.secret)
                .append_pair("response", token);
            if self.vendor == TokenVendor::Hcaptcha {
                form.append_pair("sitekey", &self.site_key);
            }
            request
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.finish())
        };
        let Ok(response) = request.send().await else {
            return Verdict::new(vendor, Outcome::Inconclusive, "unreachable");
        };
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Verdict::new(vendor, Outcome::Inconclusive, "out_of_quota");
        }
        if !status.is_success() {
            let reason = format!("status_{}", status.as_u16());
            return Verdict::new(vendor, Outcome::Inconclusive, &reason);
        }
        let bytes = match read_bounded_body(response, vendor).await {
            Ok(bytes) => bytes,
            Err(verdict) => return verdict,
        };
        let Ok(answer) = serde_json::from_slice::<SiteverifyAnswer>(&bytes) else {
            return Verdict::new(vendor, Outcome::Inconclusive, "malformed_answer");
        };
        let verdict = judge(self, &answer);
        if let Some(digest) = digest
            && verdict.outcome == Outcome::Passed
            && !self.replayed.lock().insert(digest)
        {
            return Verdict::new(vendor, Outcome::Failed, "token_replayed");
        }
        verdict
    }
}

/// The verdict of a Siteverify token vendor's answer: any non-empty
/// `error-codes` fails closed even when `success` is `true`, and Turnstile
/// enforces a case-insensitive match on `hostname`.
fn judge(siteverify: &Siteverify, answer: &SiteverifyAnswer) -> Verdict {
    let vendor = siteverify.vendor();
    if !answer.error_codes.is_empty() {
        let outcome = if answer
            .error_codes
            .iter()
            .any(|code| VENDOR_SIDE_ERRORS.contains(&code.as_str()))
        {
            Outcome::Inconclusive
        } else {
            Outcome::Failed
        };
        let reason = answer.error_codes.join(" ");
        return Verdict {
            score: answer.score,
            ..Verdict::new(vendor, outcome, &reason)
        };
    }
    if !answer.success {
        return Verdict {
            score: answer.score,
            ..Verdict::new(vendor, Outcome::Failed, "refused")
        };
    }
    if let Some(expected_host) = &siteverify.expected_hostname
        && !answer
            .hostname
            .as_deref()
            .is_some_and(|host| host.eq_ignore_ascii_case(expected_host))
    {
        return Verdict {
            score: answer.score,
            ..Verdict::new(vendor, Outcome::Failed, "hostname_mismatch")
        };
    }
    Verdict {
        score: answer.score,
        ..Verdict::passed(vendor)
    }
}
