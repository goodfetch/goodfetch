//! `serve --online-config`'s shape: one optional section per vendor,
//! consent vendors included, the edge's secret, and the public origins a
//! deployed copy's tasks start from.

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

/// `serve --online-config`: the copy's public origin, one optional section
/// per vendor, and the edge.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// The origin a deployed copy's tasks start from, such as
    /// `https://challenges.goodfetch.dev`; unless set, `challenges.test` on
    /// the bound port.
    pub(super) origin: Option<String>,
    pub(super) turnstile: Option<TokenSection>,
    pub(super) recaptcha: Option<RecaptchaSection>,
    pub(super) hcaptcha: Option<HcaptchaSection>,
    pub(super) cap: Option<TokenSection>,
    pub(super) altcha: Option<AltchaSection>,
    pub(super) anubis: Option<KeySection>,
    pub(super) edge: Option<KeySection>,
    pub(super) cloudflare_bot_score: Option<EdgeSection>,
    pub(super) aws_waf: Option<EdgeSection>,
    pub(super) botid: Option<EdgeSection>,
    pub(super) onetrust: Option<OneTrustSection>,
    pub(super) cookiebot: Option<CookiebotSection>,
    pub(super) cookieyes: Option<CookieYesSection>,
    pub(super) klaro: Option<KlaroSection>,
    pub(super) castle: Option<CastleSection>,
    pub(super) ai_labyrinth: Option<AiLabyrinthSection>,
    pub(super) friendly_captcha: Option<FriendlyCaptchaSection>,
}

/// A token vendor's section (Turnstile, Cap).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TokenSection {
    pub(super) site_key: String,
    /// The environment variable holding the vendor's secret.
    pub(super) secret_env: String,
    /// The vendor's verification endpoint, its own unless set.
    pub(super) siteverify: Option<String>,
    /// Optional expected hostname override (Turnstile local stand-ins).
    pub(super) expected_hostname: Option<String>,
}

/// hCaptcha Basic's section (`#4631`): restricted strictly to low-rate Human
/// pause and Block detection QA, never automated benchmark loops or published
/// pass rates.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HcaptchaSection {
    pub(super) site_key: String,
    /// The environment variable holding the vendor's secret.
    pub(super) secret_env: String,
    /// The vendor's verification endpoint, its own unless set.
    pub(super) siteverify: Option<String>,
    /// Usage policy (`"qa_only"` by default; any other value is refused at
    /// startup so automated loops cannot target hCaptcha Basic).
    pub(super) usage: Option<String>,
}

/// Google reCAPTCHA Enterprise assessment mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecaptchaMode {
    #[default]
    Score,
    Checkbox,
}

/// Google reCAPTCHA Enterprise's section (`CreateAssessment`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecaptchaSection {
    pub(super) site_key: String,
    /// GCP project ID used for the default `CreateAssessment` endpoint.
    pub(super) project_id: String,
    /// The environment variable holding the GCP API key (`x-goog-api-key`).
    pub(super) secret_env: String,
    /// Optional `CreateAssessment` endpoint override for local stand-ins.
    pub(super) endpoint: Option<String>,
    /// Assessment mode: `score` (default) or `checkbox`.
    #[serde(default)]
    pub(super) mode: RecaptchaMode,
    /// Lowest passing score in `score` mode (refused when `mode = "checkbox"`).
    pub(super) min_score: Option<f64>,
    /// Expected `tokenProperties.action` in `score` mode.
    pub(super) expected_action: Option<String>,
    /// Optional expected `tokenProperties.hostname` override for local stand-ins.
    pub(super) expected_hostname: Option<String>,
}

/// ALTCHA's section.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AltchaSection {
    /// The environment variable holding the key challenges are signed with.
    pub(super) secret_env: String,
    /// The largest secret number of a challenge: its difficulty.
    pub(super) max_number: Option<u64>,
}

/// A section that names only its secret's variable: Anubis's, the edge's.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KeySection {
    pub(super) secret_env: String,
}

/// An edge vendor's section.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EdgeSection {
    /// Cloudflare's lowest passing bot score.
    pub(super) min_score: Option<f64>,
    /// The origin the vendor's task starts from when its edge serves
    /// another host name than the copy's, such as Vercel's for `BotID`.
    pub(super) origin: Option<String>,
}

/// OneTrust's section: its domain script's ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OneTrustSection {
    pub(super) domain_script: String,
}

/// Cookiebot's section: its domain group's ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CookiebotSection {
    pub(super) cbid: String,
}

/// `CookieYes`'s section: the site's client ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CookieYesSection {
    pub(super) client_id: String,
}

/// Klaro's section, empty: the page carries its configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KlaroSection {}

fn default_true() -> bool {
    true
}

/// Castle.io Free's section (`#4632`): internal Rung-2 ML telemetry only
/// (excluded from published verdict tables).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CastleSection {
    /// Public Castle Browser SDK publishable key.
    pub(super) publishable_key: String,
    /// The environment variable holding the Castle API secret (convention:
    /// `PROVING_GROUND_CASTLE_SECRET`).
    pub(super) secret_env: String,
    /// Optional `/v1/filter` endpoint override for local stand-ins.
    pub(super) endpoint: Option<String>,
    /// Optional maximum passing risk score (`0.0..=1.0`).
    pub(super) max_risk_score: Option<f64>,
    /// Internal Rung-2 telemetry-only guard (defaults to `true`; `false` is
    /// refused at startup).
    #[serde(default = "default_true")]
    pub(super) telemetry_only: bool,
}

/// Cloudflare Free AI Labyrinth's section (`#4632`), empty: requires no secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AiLabyrinthSection {}

/// Friendly Captcha v2 Free's section (`#4632`): optional pre-release
/// non-commercial evaluation (`1,000` verifications/month).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FriendlyCaptchaSection {
    pub(super) site_key: String,
    /// The environment variable holding the Friendly Captcha v2 API key
    /// (convention: `PROVING_GROUND_FRIENDLY_CAPTCHA_SECRET`).
    pub(super) secret_env: String,
    /// Optional v2 `siteverify` endpoint override for local stand-ins.
    pub(super) endpoint: Option<String>,
}

impl Config {
    /// Parses the configuration's TOML text.
    ///
    /// # Errors
    ///
    /// When it is no such configuration, or an origin it names is not a
    /// bare origin.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).context("parsing the online configuration")?;
        let edge_origins = [&config.cloudflare_bot_score, &config.aws_waf, &config.botid]
            .into_iter()
            .flatten()
            .filter_map(|section| section.origin.as_deref());
        for origin in config.origin.as_deref().into_iter().chain(edge_origins) {
            bare_origin(origin)?;
        }
        if let Some(recaptcha) = &config.recaptcha {
            if recaptcha.project_id.trim().is_empty() {
                bail!("the recaptcha section requires a non-empty project_id");
            }
            if recaptcha.mode == RecaptchaMode::Checkbox && recaptcha.min_score.is_some() {
                bail!(
                    "the recaptcha section sets min_score, which is not allowed in checkbox mode"
                );
            }
        }
        if let Some(hcaptcha) = &config.hcaptcha
            && let Some(usage) = hcaptcha.usage.as_deref()
            && usage != "qa_only"
        {
            bail!(
                "the hcaptcha section sets usage = `{usage}`, but hCaptcha Basic is restricted to `usage = \"qa_only\"` (Human pause and Block detection QA only; automated benchmark loops are refused)"
            );
        }
        if let Some(castle) = &config.castle {
            if castle.publishable_key.trim().is_empty() {
                bail!("the castle section requires a non-empty publishable_key");
            }
            if !castle.telemetry_only {
                bail!(
                    "the castle section sets telemetry_only = false, but Castle.io Free is strictly internal Rung-2 telemetry only"
                );
            }
            if let Some(max_risk) = castle.max_risk_score
                && (!max_risk.is_finite() || !(0.0..=1.0).contains(&max_risk))
            {
                bail!("the castle section's max_risk_score must be within 0.0..=1.0");
            }
        }
        if let Some(friendly_captcha) = &config.friendly_captcha
            && friendly_captcha.site_key.trim().is_empty()
        {
            bail!("the friendly_captcha section requires a non-empty site_key");
        }
        Ok(config)
    }
}

/// Refuses an origin that is not `http(s)://<host>[:<port>]`, as a task's
/// start URL appends the vendor's path to it.
fn bare_origin(origin: &str) -> Result<()> {
    let host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    match host {
        Some(host) if !host.is_empty() && !host.contains(['/', '?', '#']) => Ok(()),
        _ => bail!("the origin `{origin}` is not a bare origin, such as `https://<host>`"),
    }
}
