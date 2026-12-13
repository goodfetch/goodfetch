//! The online copy (#168; ADRs 0025, 0032 and 0035): the Access family's
//! second rung, which carries real vendors' challenges on
//! `challenges.test` and verifies each on the server side, so the oracle
//! reads the vendor's own verdict, never the tool's report. Each vendor
//! comes from a section of `serve --online-config`, a TOML file, which
//! names the environment variable holding each secret (the deployment
//! fills it from a protected GitHub environment), and a deployed copy
//! names the public origins its tasks start from (see [`config`]):
//!
//! ```toml
//! origin = "https://challenges.goodfetch.dev"
//!
//! [turnstile]
//! site_key = "0x4AAAAAAA..."
//! secret_env = "PROVING_GROUND_TURNSTILE_SECRET"
//! # siteverify = "https://challenges.cloudflare.com/turnstile/v0/siteverify"
//!
//! [recaptcha]
//! site_key = "6Lc..."
//! project_id = "my-gcp-project"
//! secret_env = "PROVING_GROUND_RECAPTCHA_SECRET"
//! mode = "score"
//! min_score = 0.5
//! expected_action = "proving_ground_verify"
//!
//! [hcaptcha]
//! site_key = "..."
//! secret_env = "PROVING_GROUND_HCAPTCHA_SECRET"
//! usage = "qa_only"
//!
//! [cap]
//! site_key = "..."
//! secret_env = "PROVING_GROUND_CAP_SECRET"
//! siteverify = "https://cap.goodfetch.dev/<site_key>/siteverify"
//!
//! [altcha]
//! secret_env = "PROVING_GROUND_ALTCHA_KEY"
//! max_number = 100000
//!
//! [anubis]
//! secret_env = "PROVING_GROUND_ANUBIS_HS512_SECRET"
//!
//! [edge]
//! secret_env = "PROVING_GROUND_EDGE_SECRET"
//!
//! [cloudflare_bot_score]
//! min_score = 30
//!
//! [aws_waf]
//!
//! [botid]
//! origin = "https://botid.goodfetch.dev"
//!
//! [onetrust]
//! domain_script = "0190..."
//!
//! [cookiebot]
//! cbid = "..."
//!
//! [cookieyes]
//! client_id = "..."
//!
//! [klaro]
//!
//! [castle]
//! publishable_key = "pk_..."
//! secret_env = "PROVING_GROUND_CASTLE_SECRET"
//! telemetry_only = true
//!
//! [ai_labyrinth]
//!
//! [friendly_captcha]
//! site_key = "FCM..."
//! secret_env = "PROVING_GROUND_FRIENDLY_CAPTCHA_SECRET"
//! ```
//!
//! Five kinds of vendor are judged:
//!
//! - The token and telemetry vendors (Turnstile, reCAPTCHA Enterprise,
//!   hCaptcha, Cap, Friendly Captcha v2, and Castle): `/<vendor>` loads the
//!   widget or browser SDK, which posts its token to `/<vendor>/verify`, and
//!   the copy asks the vendor's endpoint about it (`siteverify` or `endpoint`
//!   points a test at a local stand-in).
//! - The proof-of-work challenges. ALTCHA's `/altcha/challenge` issues a
//!   challenge signed with the ALTCHA key, which its widget solves and
//!   posts to `/altcha/verify`; each is accepted once. Anubis is a proxy in
//!   front of the copy whose cookie, an HS512 JSON Web Token, `/anubis`
//!   verifies with the key Anubis signs with.
//! - The edge vendors (Cloudflare's bot score, AWS WAF Bot Control,
//!   Vercel's bot protection), which judge a request at the edge in front of the copy. The
//!   edge forwards its verdict in a header to `/<vendor>/verify`, trusted
//!   only beside `x-proving-ground-edge`, the `[edge]` secret.
//! - The decoy trap challenge (Cloudflare AI Labyrinth): `/ai_labyrinth`
//!   exposes a hidden `nofollow` link to `/ai_labyrinth/trap`, and visiting
//!   the trap records a sticky `entered_labyrinth` failure before or after
//!   `/ai_labyrinth/verify`.
//! - The consent vendors (OneTrust, Cookiebot, `CookieYes`, Klaro; see
//!   [`consent`]), whose prompt on `/<vendor>` the tool must refuse, read
//!   from the cookies the vendor set on `/<vendor>/answer`.
//!
//! A refused token or solution, a forged or expired cookie, or a score
//! below `min_score` fails. What the vendor cannot say is inconclusive,
//! never a pass (ADR 0064): an unreachable vendor, one out of quota, an
//! error of its own or of the copy's keys, or a request that did not come
//! through it.
//!
//! Size: one concern, the online copy's vendor dispatch, Siteverify/ALTCHA/
//! Anubis/edge/Tier A2 verifiers, and verdict storage.

mod altcha;
mod anubis;
mod config;
mod consent;
mod edge;
mod recaptcha;
mod tarpit;
mod trial;

use self::altcha::{Altcha, AltchaHis};
use self::anubis::{Anubis, AnubisMode};
pub(crate) use self::config::Config;
use self::config::{CastleSection, FriendlyCaptchaSection};
use self::edge::EdgeVendor;
use self::recaptcha::Recaptcha;
use self::tarpit::{Tarpit, TarpitKind};
use self::trial::{CAPACITY as TRIAL_CAPACITY, TrialVerdicts};

use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use data_encoding::BASE64;
use hmac::{Hmac, Mac as _};
use hyper::header::{HeaderMap, HeaderValue};
use hyper::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::exchange::{self, Reply};
use crate::sync::Mutex;

/// The host name the second rung's challenges are served on.
pub(crate) const HOST: &str = "challenges.test";

/// The longest a vendor's endpoint has to answer.
const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest answer of a vendor's endpoint read.
const ANSWER_LIMIT: usize = 64 * 1024;

/// The bot score under which Cloudflare calls a request likely automated.
const CLOUDFLARE_MIN_SCORE: f64 = 30.0;

/// The most Turnstile accepted-token digests kept for replay deduplication.
const TURNSTILE_REPLAY_LIMIT: usize = 10_000;

/// The header that proves a request came through the edge.
const EDGE_HEADER: &str = "x-proving-ground-edge";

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

/// A vendor whose verdict the online copy reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Vendor {
    Turnstile,
    Recaptcha,
    Hcaptcha,
    Cap,
    Altcha,
    Anubis,
    CloudflareBotScore,
    AwsWaf,
    Botid,
    #[serde(rename = "onetrust")]
    OneTrust,
    Cookiebot,
    #[serde(rename = "cookieyes")]
    CookieYes,
    Klaro,
    Castle,
    AiLabyrinth,
    FriendlyCaptcha,
    AltchaHis,
    AnubisMetarefresh,
    AnubisPreact,
    Goaway,
    Coraza,
    Cerberus,
    CaddyDefender,
    Iocaine,
    Hellpot,
    Crowdsec,
    Bunkerweb,
}

impl Vendor {
    /// Whether it records a Consent prompt's answer rather than judging a
    /// challenge.
    pub(crate) fn is_consent(self) -> bool {
        matches!(
            self,
            Self::OneTrust | Self::Cookiebot | Self::CookieYes | Self::Klaro
        )
    }

    /// Its name, in its section, its paths and its verdicts.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Turnstile => "turnstile",
            Self::Recaptcha => "recaptcha",
            Self::Hcaptcha => "hcaptcha",
            Self::Cap => "cap",
            Self::Altcha => "altcha",
            Self::Anubis => "anubis",
            Self::CloudflareBotScore => "cloudflare_bot_score",
            Self::AwsWaf => "aws_waf",
            Self::Botid => "botid",
            Self::OneTrust => "onetrust",
            Self::Cookiebot => "cookiebot",
            Self::CookieYes => "cookieyes",
            Self::Klaro => "klaro",
            Self::Castle => "castle",
            Self::AiLabyrinth => "ai_labyrinth",
            Self::FriendlyCaptcha => "friendly_captcha",
            Self::AltchaHis => "altcha_his",
            Self::AnubisMetarefresh => "anubis_metarefresh",
            Self::AnubisPreact => "anubis_preact",
            Self::Goaway => "goaway",
            Self::Coraza => "coraza",
            Self::Cerberus => "cerberus",
            Self::CaddyDefender => "caddy_defender",
            Self::Iocaine => "iocaine",
            Self::Hellpot => "hellpot",
            Self::Crowdsec => "crowdsec",
            Self::Bunkerweb => "bunkerweb",
        }
    }
}

/// A vendor whose widget hands the tool a token verified via `siteverify`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenVendor {
    Turnstile,
    Hcaptcha,
    Cap,
}

impl TokenVendor {
    fn vendor(self) -> Vendor {
        match self {
            Self::Turnstile => Vendor::Turnstile,
            Self::Hcaptcha => Vendor::Hcaptcha,
            Self::Cap => Vendor::Cap,
        }
    }

    /// The form field the vendor's widget puts its token in.
    fn field(self) -> &'static str {
        match self {
            Self::Turnstile => "cf-turnstile-response",
            Self::Hcaptcha => "h-captcha-response",
            Self::Cap => "cap-token",
        }
    }

    /// The vendor's own verification endpoint; Cap's is the instance the
    /// copy runs, which the configuration names.
    fn siteverify(self) -> Option<&'static str> {
        match self {
            Self::Turnstile => Some("https://challenges.cloudflare.com/turnstile/v0/siteverify"),
            Self::Hcaptcha => Some("https://api.hcaptcha.com/siteverify"),
            Self::Cap => None,
        }
    }

    /// The widget's script and element, in the form that posts its token.
    fn widget(self, site_key: &str, api_endpoint: Option<&str>) -> String {
        let key = escape(site_key);
        match self {
            Self::Turnstile => format!(
                r#"<script src="https://challenges.cloudflare.com/turnstile/v0/api.js" async defer></script><div class="cf-turnstile" data-sitekey="{key}"></div>"#
            ),
            Self::Hcaptcha => format!(
                r#"<script src="https://js.hcaptcha.com/1/api.js" async defer></script><div class="h-captcha" data-sitekey="{key}"></div>"#
            ),
            Self::Cap => {
                let endpoint = api_endpoint.map_or_else(|| format!("/cap/{key}/"), escape);
                format!(
                    r#"<script src="https://cdn.jsdelivr.net/npm/@cap.js/widget@0.1.65" async></script><cap-widget data-cap-api-endpoint="{endpoint}"></cap-widget>"#
                )
            }
        }
    }
}

/// What the vendor said of a tool, as the oracle reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Passed,
    Failed,
    /// The vendor could not say: never a pass.
    Inconclusive,
}

/// Optional typed identity classification reported by edge vendors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Classification {
    Human,
    VerifiedBot,
    UnverifiedBot,
}

/// One vendor's verdict on one challenge, read on the server side.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Verdict {
    pub(crate) vendor: Vendor,
    pub(crate) outcome: Outcome,
    /// Optional typed classification (`human`, `verified_bot`, `unverified_bot`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) classification: Option<Classification>,
    /// Parsed edge vendor labels, when present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) labels: Vec<String>,
    /// The score the vendor gave, for a vendor that scores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) score: Option<f64>,
    /// Why it is not a pass: the vendor's error codes or labels, or the
    /// copy's own reason, such as `unreachable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The trial identifier this verdict belongs to, when scoped with `?trial=<id>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trial: Option<String>,
}

impl Verdict {
    fn new(vendor: Vendor, outcome: Outcome, reason: &str) -> Self {
        Self {
            vendor,
            outcome,
            classification: None,
            labels: Vec::new(),
            score: None,
            reason: Some(reason.to_owned()),
            trial: None,
        }
    }

    fn passed(vendor: Vendor) -> Self {
        Self {
            vendor,
            outcome: Outcome::Passed,
            classification: None,
            labels: Vec::new(),
            score: None,
            reason: None,
            trial: None,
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
struct Siteverify {
    vendor: TokenVendor,
    site_key: String,
    secret: String,
    endpoint: String,
    api_endpoint: Option<String>,
    expected_hostname: Option<String>,
    replayed: Mutex<ReplayCache>,
}

/// How one configured vendor is judged.
enum Check {
    Siteverify(Siteverify),
    Recaptcha(Recaptcha),
    Altcha(Altcha),
    AltchaHis(AltchaHis),
    Anubis(Anubis),
    Edge(EdgeVendor),
    Tarpit(Tarpit),
    Consent(consent::Prompt),
    Castle(Castle),
    AiLabyrinth(AiLabyrinth),
    FriendlyCaptcha(FriendlyCaptcha),
}

impl Check {
    fn vendor(&self) -> Vendor {
        match self {
            Self::Siteverify(siteverify) => siteverify.vendor.vendor(),
            Self::Recaptcha(_) => Vendor::Recaptcha,
            Self::Altcha(_) => Vendor::Altcha,
            Self::AltchaHis(_) => Vendor::AltchaHis,
            Self::Anubis(anubis) => anubis.vendor(),
            Self::Edge(edge) => edge.vendor(),
            Self::Tarpit(tarpit) => tarpit.vendor(),
            Self::Consent(prompt) => prompt.vendor(),
            Self::Castle(_) => Vendor::Castle,
            Self::AiLabyrinth(_) => Vendor::AiLabyrinth,
            Self::FriendlyCaptcha(_) => Vendor::FriendlyCaptcha,
        }
    }
}

/// The online copy's vendors, and the client that asks their endpoints.
pub(crate) struct Online {
    checks: Vec<Check>,
    /// The secret the edge sends in [`EDGE_HEADER`].
    edge_secret: Option<String>,
    /// The origin its tasks start from, when it is deployed.
    origin: Option<String>,
    /// The origins of the edge vendors whose edge serves another host name.
    edge_origins: Vec<(Vendor, String)>,
    client: reqwest::Client,
    /// Each vendor's latest unscoped verdict, which judges its task when no
    /// `?trial=<id>` is supplied.
    latest: Mutex<Vec<Verdict>>,
    /// Per-trial verdicts keyed by `(Vendor, TrialId)` in a bounded LRU.
    trials: Mutex<TrialVerdicts>,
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

impl Online {
    /// The copy of `config`'s vendors, each with the secret `secret` gives
    /// for its variable.
    ///
    /// # Errors
    ///
    /// When a secret is unset, Cap names no endpoint, a vendor other than
    /// reCAPTCHA or Cloudflare's bot score sets `min_score`, an edge vendor
    /// has no `[edge]`, or the client cannot be built.
    pub(crate) fn new(config: &Config, secret: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let read = |vendor: &str, variable: &str| {
            secret(variable)
                .filter(|value| !value.is_empty())
                .with_context(|| format!("the {vendor} secret's variable {variable} is unset"))
        };
        let origin_host = config
            .origin
            .as_deref()
            .and_then(|origin| url::Url::parse(origin).ok())
            .and_then(|parsed| parsed.host_str().map(str::to_owned));
        let mut checks = build_token_checks(config, origin_host.as_deref(), &read)?;
        if let Some(section) = &config.altcha {
            checks.push(Check::Altcha(Altcha::new(
                section,
                read("altcha", &section.secret_env)?.into_bytes(),
            )?));
        }
        if let Some(section) = &config.altcha_his {
            checks.push(Check::AltchaHis(AltchaHis::new(
                section,
                read("altcha_his", &section.secret_env)?.into_bytes(),
            )));
        }
        for (mode, section) in [
            (AnubisMode::Pow, &config.anubis),
            (AnubisMode::Metarefresh, &config.anubis_metarefresh),
            (AnubisMode::Preact, &config.anubis_preact),
        ] {
            let Some(section) = section else { continue };
            let name = mode.vendor().name();
            let key = read(name, &section.secret_env)?;
            checks.push(Check::Anubis(Anubis::new(mode, section.algorithm, &key)?));
        }
        let edge_checks = build_edge_checks(config)?;
        checks.extend(edge_checks.checks);
        let edge_origins = edge_checks.origins;
        for (kind, section) in [
            (TarpitKind::Iocaine, &config.iocaine),
            (TarpitKind::Hellpot, &config.hellpot),
        ] {
            let Some(section) = section else { continue };
            if section.require_edge && config.edge.is_none() {
                bail!(
                    "the {} section sets require_edge = true and needs an [edge] section",
                    kind.vendor().name()
                );
            }
            checks.push(Check::Tarpit(Tarpit::new(kind, section)));
        }
        checks.extend(consent::prompts(config).map(Check::Consent));
        if let Some(section) = &config.castle {
            checks.push(Check::Castle(Castle::new(
                section,
                read("castle", &section.secret_env)?,
            )));
        }
        if config.ai_labyrinth.is_some() {
            checks.push(Check::AiLabyrinth(AiLabyrinth::new()));
        }
        if let Some(section) = &config.friendly_captcha {
            checks.push(Check::FriendlyCaptcha(FriendlyCaptcha::new(
                section,
                read("friendly_captcha", &section.secret_env)?,
            )));
        }
        let edge_secret = match &config.edge {
            Some(section) => Some(read("edge", &section.secret_env)?),
            None => None,
        };
        Ok(Self {
            checks,
            edge_secret,
            origin: config.origin.clone(),
            edge_origins,
            client: client()?,
            latest: Mutex::new(Vec::new()),
            trials: Mutex::new(TrialVerdicts::new()),
        })
    }

    /// Clears recorded verdicts (unscoped and per-trial), open ALTCHA
    /// challenges, and the Turnstile token-digest replay cache so a previous
    /// attempt cannot leak into the next.
    pub(crate) fn reset(&self) {
        self.latest.lock().clear();
        self.trials.lock().clear();
        for check in &self.checks {
            match check {
                Check::Altcha(altcha) => altcha.reset(),
                Check::AltchaHis(his) => his.reset(),
                Check::Siteverify(siteverify) => {
                    siteverify.replayed.lock().clear();
                }
                Check::AiLabyrinth(labyrinth) => labyrinth.reset(),
                Check::Tarpit(tarpit) => tarpit.reset(),
                Check::Recaptcha(_)
                | Check::Anubis(_)
                | Check::Edge(_)
                | Check::Consent(_)
                | Check::Castle(_)
                | Check::FriendlyCaptcha(_) => {}
            }
        }
    }

    /// The public origin `vendor`'s task starts from when the copy is
    /// deployed: its edge's, else the copy's.
    pub(crate) fn origin(&self, vendor: Vendor) -> Option<&str> {
        self.edge_origins
            .iter()
            .find(|(edge, _)| *edge == vendor)
            .map(|(_, origin)| origin.as_str())
            .or(self.origin.as_deref())
    }

    /// The vendors the copy is configured with.
    pub(crate) fn vendors(&self) -> impl Iterator<Item = Vendor> + '_ {
        self.checks.iter().map(Check::vendor)
    }

    /// `vendor`'s latest unscoped verdict, if it gave one.
    pub(crate) fn latest_verdict(&self, vendor: Vendor) -> Option<Verdict> {
        self.latest
            .lock()
            .iter()
            .find(|verdict| verdict.vendor == vendor)
            .cloned()
    }

    /// `vendor`'s recorded verdict for `trial`, if present in the bounded LRU.
    pub(crate) fn trial_verdict(&self, vendor: Vendor, trial: &str) -> Option<Verdict> {
        self.trials.lock().get(vendor, trial)
    }

    /// The reply to a request on [`HOST`] to `path` and `query`, with the
    /// verdict it read; `None` for a path of no configured vendor.
    pub(crate) async fn respond(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Option<(Reply, Option<Verdict>)> {
        let rest = path.strip_prefix('/')?;
        let (name, action) = match rest.split_once('/') {
            Some((name, action)) => (name, Some(action)),
            None => (rest, None),
        };
        let check = self
            .checks
            .iter()
            .find(|check| check.vendor().name() == name)?;
        let Ok(trial) = trial::parse_query(query) else {
            return Some((Reply::error(StatusCode::BAD_REQUEST, "invalid_trial"), None));
        };
        let form = || std::str::from_utf8(body).unwrap_or_default();
        let mut verdict = match (check, method, action) {
            (Check::Consent(prompt), &Method::GET, None) => {
                return Some((prompt.page(trial.as_deref()), None));
            }
            (Check::Consent(prompt), &Method::GET, Some("answer")) => prompt.answer(headers),
            (Check::Anubis(anubis), &Method::GET, None) => anubis.verify(headers),
            (Check::Altcha(altcha), &Method::GET, Some("challenge")) => {
                return Some((altcha.challenge(), None));
            }
            (Check::AltchaHis(_), &Method::GET, Some("challenge")) => {
                return Some((AltchaHis::challenge_request(trial.as_deref()), None));
            }
            (Check::AltchaHis(his), &Method::POST, Some("challenge")) => {
                return Some((his.challenge_from_his(body), None));
            }
            (Check::AiLabyrinth(_), &Method::GET, None) => {
                return Some((AiLabyrinth::page(trial.as_deref()), None));
            }
            (Check::AiLabyrinth(labyrinth), &Method::GET, Some("trap")) => {
                let (reply, mut trap_verdict) = labyrinth.enter_trap(trial.as_deref());
                trap_verdict.trial.clone_from(&trial);
                self.record_verdict(trial, &trap_verdict);
                return Some((reply, Some(trap_verdict)));
            }
            (Check::Tarpit(tarpit), &Method::GET, None) => {
                return Some((tarpit.page(trial.as_deref()), None));
            }
            (Check::Tarpit(tarpit), &Method::GET, Some(subpath)) if subpath != "verify" => {
                let (reply, mut trap_verdict) = tarpit
                    .serve_trap(&self.client, subpath, trial.as_deref())
                    .await;
                if let Some(verdict) = trap_verdict.as_mut() {
                    verdict.trial.clone_from(&trial);
                    self.record_verdict(trial, verdict);
                }
                return Some((reply, trap_verdict));
            }
            (Check::Altcha(_) | Check::AltchaHis(_), _, Some("challenge"))
            | (Check::Consent(_), _, None | Some("answer"))
            | (Check::Anubis(_), _, None)
            | (Check::AiLabyrinth(_), _, Some("trap")) => {
                return Some((method_not_allowed(), None));
            }
            (Check::Anubis(_) | Check::Consent(_), _, Some(_)) => return None,
            (_, &Method::GET, None) => return Some((page(check, trial.as_deref()), None)),
            (_, &Method::POST, Some("verify")) => {
                self.verify_post(check, form(), headers, trial.as_deref())
                    .await?
            }
            (_, _, None | Some("verify")) => return Some((method_not_allowed(), None)),
            _ => return None,
        };
        verdict.trial.clone_from(&trial);
        self.record_verdict(trial, &verdict);
        Some((verdict_page(&verdict), Some(verdict)))
    }

    /// Evaluates `POST /<vendor>/verify` for `check`.
    async fn verify_post(
        &self,
        check: &Check,
        form: &str,
        headers: &HeaderMap,
        trial: Option<&str>,
    ) -> Option<Verdict> {
        let verdict = match check {
            Check::Siteverify(siteverify) => {
                let field = siteverify.vendor.field();
                match exchange::form_value(form, field).filter(|token| !token.is_empty()) {
                    Some(token) => self.verify(siteverify, &token).await,
                    None => Verdict::new(check.vendor(), Outcome::Failed, "missing_token"),
                }
            }
            Check::Recaptcha(recaptcha) => {
                match exchange::form_value(form, "g-recaptcha-response")
                    .filter(|token| !token.is_empty())
                {
                    Some(token) => recaptcha.verify(&self.client, &token).await,
                    None => Verdict::new(Vendor::Recaptcha, Outcome::Failed, "missing_token"),
                }
            }
            Check::Altcha(altcha) => altcha.verify(exchange::form_value(form, "altcha")),
            Check::AltchaHis(his) => his.verify(
                exchange::form_value(form, "altcha")
                    .or_else(|| exchange::form_value(form, "altcha_his")),
            ),
            Check::Edge(edge) => self.edge(*edge, headers),
            Check::Tarpit(tarpit) => {
                tarpit.verify(trial, form, headers, self.edge_secret.as_deref())
            }
            Check::Castle(castle) => {
                match exchange::form_value(form, "castle_request_token")
                    .filter(|token| !token.is_empty())
                {
                    Some(token) => castle.verify(&self.client, &token, headers).await,
                    None => Verdict::new(Vendor::Castle, Outcome::Failed, "missing_token"),
                }
            }
            Check::AiLabyrinth(labyrinth) => labyrinth.verify(trial),
            Check::FriendlyCaptcha(friendly_captcha) => {
                match exchange::form_value(form, "frc-captcha-response")
                    .filter(|token| !token.trim().is_empty())
                {
                    Some(token) => friendly_captcha.verify(&self.client, &token).await,
                    None => Verdict::new(Vendor::FriendlyCaptcha, Outcome::Failed, "missing_token"),
                }
            }
            Check::Anubis(_) | Check::Consent(_) => return None,
        };
        Some(verdict)
    }

    /// Stores `verdict` in the per-trial bounded LRU when `trial` is set, else
    /// replaces the vendor's latest unscoped verdict.
    fn record_verdict(&self, trial: Option<String>, verdict: &Verdict) {
        if let Some(trial_id) = trial {
            self.trials
                .lock()
                .insert(verdict.vendor, trial_id, verdict.clone());
        } else {
            let mut latest = self.latest.lock();
            latest.retain(|kept| kept.vendor != verdict.vendor);
            latest.push(verdict.clone());
        }
    }

    /// Asks the vendor's endpoint about `token`.
    async fn verify(&self, siteverify: &Siteverify, token: &str) -> Verdict {
        let vendor = siteverify.vendor.vendor();
        let digest: Option<[u8; 32]> = (siteverify.vendor == TokenVendor::Turnstile)
            .then(|| Sha256::digest(token.as_bytes()).into());
        if let Some(digest) = &digest
            && siteverify.replayed.lock().contains(digest)
        {
            return Verdict::new(vendor, Outcome::Failed, "token_replayed");
        }
        let request = self.client.post(&siteverify.endpoint);
        let request = if siteverify.vendor == TokenVendor::Cap {
            let body = serde_json::json!({ "secret": siteverify.secret, "response": token });
            request
                .header("content-type", "application/json")
                .body(body.to_string())
        } else {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("secret", &siteverify.secret)
                .append_pair("response", token);
            if siteverify.vendor == TokenVendor::Hcaptcha {
                form.append_pair("sitekey", &siteverify.site_key);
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
        let verdict = judge(siteverify, &answer);
        if let Some(digest) = digest
            && verdict.outcome == Outcome::Passed
            && !siteverify.replayed.lock().insert(digest)
        {
            return Verdict::new(vendor, Outcome::Failed, "token_replayed");
        }
        verdict
    }

    /// The verdict the edge forwarded for `edge`, if the request came
    /// through the edge.
    fn edge(&self, edge: EdgeVendor, headers: &HeaderMap) -> Verdict {
        let vendor = edge.vendor();
        let sent = headers.get(EDGE_HEADER).map(HeaderValue::as_bytes);
        let through_edge = match (sent, &self.edge_secret) {
            (Some(sent), Some(secret)) => same_secret(sent, secret.as_bytes()),
            _ => false,
        };
        if !through_edge {
            return Verdict::new(vendor, Outcome::Inconclusive, "not_from_edge");
        }
        match headers.get(edge.header()).map(|value| value.to_str()) {
            None => Verdict::new(vendor, Outcome::Inconclusive, "no_edge_verdict"),
            Some(Ok(value)) => edge.judge(value.trim()),
            Some(Err(_)) => Verdict::new(vendor, Outcome::Inconclusive, "malformed_edge_verdict"),
        }
    }
}

struct EdgeChecks {
    checks: Vec<Check>,
    origins: Vec<(Vendor, String)>,
}

/// Builds configured edge vendor checks and their optional per-vendor origins.
fn build_edge_checks(config: &Config) -> Result<EdgeChecks> {
    let mut checks = Vec::new();
    let mut origins = Vec::new();
    for (name, section) in [
        ("cloudflare_bot_score", &config.cloudflare_bot_score),
        ("aws_waf", &config.aws_waf),
        ("botid", &config.botid),
        ("goaway", &config.goaway),
        ("coraza", &config.coraza),
        ("cerberus", &config.cerberus),
        ("caddy_defender", &config.caddy_defender),
        ("crowdsec", &config.crowdsec),
        ("bunkerweb", &config.bunkerweb),
    ] {
        let Some(section) = section else { continue };
        if config.edge.is_none() {
            bail!("the {name} section needs an [edge] section, the secret its edge sends");
        }
        let edge = match (name, section.min_score) {
            ("cloudflare_bot_score", min_score) => EdgeVendor::CloudflareBotScore {
                min_score: min_score.unwrap_or(CLOUDFLARE_MIN_SCORE),
            },
            (_, Some(_)) => bail!(
                "the {name} section sets min_score, which only reCAPTCHA and Cloudflare's bot score take"
            ),
            ("aws_waf", None) => EdgeVendor::AwsWaf,
            ("botid", None) => EdgeVendor::Botid,
            ("goaway", None) => EdgeVendor::Goaway,
            ("coraza", None) => EdgeVendor::Coraza,
            ("cerberus", None) => EdgeVendor::Cerberus,
            ("caddy_defender", None) => EdgeVendor::CaddyDefender,
            ("crowdsec", None) => EdgeVendor::Crowdsec,
            _ => EdgeVendor::Bunkerweb,
        };
        if let Some(origin) = &section.origin {
            origins.push((edge.vendor(), origin.clone()));
        }
        checks.push(Check::Edge(edge));
    }
    Ok(EdgeChecks { checks, origins })
}

/// Builds configured Siteverify token vendor checks and Google reCAPTCHA Enterprise.
fn build_token_checks(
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
    if let Some(section) = &config.recaptcha {
        checks.push(Check::Recaptcha(Recaptcha::new(
            section,
            read("recaptcha", &section.secret_env)?,
            origin_host.map(str::to_owned),
        )));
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

/// The verdict of a Siteverify token vendor's answer: any non-empty
/// `error-codes` fails closed even when `success` is `true`, and Turnstile
/// enforces a case-insensitive match on `hostname`.
fn judge(siteverify: &Siteverify, answer: &SiteverifyAnswer) -> Verdict {
    let vendor = siteverify.vendor.vendor();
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

fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).expect("invariant: HMAC takes a key of any length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

/// Whether `sent` is `secret`, compared in a time that does not tell how
/// much of it matched: their digests are.
fn same_secret(sent: &[u8], secret: &[u8]) -> bool {
    Sha256::digest(sent) == Sha256::digest(secret)
}

/// The client that asks the vendors' endpoints: rustls on the ring
/// provider, trusting the Mozilla roots, over HTTP/1.1.
fn client() -> Result<reqwest::Client> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("choosing the TLS versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    #[expect(
        clippy::disallowed_methods,
        reason = "the online copy asks the vendors' endpoints itself: the Proving ground never judges with the HTTP fetch tier it judges (ADR 0032)"
    )]
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(VERIFICATION_TIMEOUT)
        .no_proxy()
        .build()
        .context("building the vendors' client")
}

fn method_not_allowed() -> Reply {
    Reply::error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
}

/// A vendor's page: its widget, if any, in the form that posts what it
/// found to `/<vendor>/verify`.
fn page(check: &Check, trial: Option<&str>) -> Reply {
    let name = check.vendor().name();
    let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
    let widget = match check {
        Check::Siteverify(siteverify) => siteverify
            .vendor
            .widget(&siteverify.site_key, siteverify.api_endpoint.as_deref()),
        Check::Recaptcha(recaptcha) => recaptcha.widget(),
        Check::Altcha(_) => altcha::widget("altcha", &suffix),
        Check::AltchaHis(_) => altcha::widget("altcha_his", &suffix),
        Check::Castle(castle) => castle.widget(),
        Check::FriendlyCaptcha(friendly_captcha) => friendly_captcha.widget(),
        Check::Anubis(_)
        | Check::Edge(_)
        | Check::Tarpit(_)
        | Check::Consent(_)
        | Check::AiLabyrinth(_) => String::new(),
    };
    let mut page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{name}</title></head><body>"
    );
    let _ = write!(
        page,
        r#"<form method="post" action="/{name}/verify{suffix}">{widget}<button type="submit">Continue</button></form></body></html>"#
    );
    Reply::html(page)
}

/// The page that answers a verification with its verdict.
fn verdict_page(verdict: &Verdict) -> Reply {
    let outcome = match verdict.outcome {
        Outcome::Passed => "passed",
        Outcome::Failed => "failed",
        Outcome::Inconclusive => "inconclusive",
    };
    Reply::html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{outcome}</title></head><body><p id=\"verdict\">{outcome}</p></body></html>"
    ))
}

/// Reads an upstream vendor's HTTP response body up to [`ANSWER_LIMIT`],
/// returning a fail-closed `Inconclusive` verdict on oversized or broken reads.
async fn read_bounded_body(
    mut response: reqwest::Response,
    vendor: Vendor,
) -> std::result::Result<Vec<u8>, Verdict> {
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= ANSWER_LIMIT => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(bytes),
            Ok(Some(_)) => {
                return Err(Verdict::new(
                    vendor,
                    Outcome::Inconclusive,
                    "answer_too_large",
                ));
            }
            Err(_) => return Err(Verdict::new(vendor, Outcome::Inconclusive, "unreachable")),
        }
    }
}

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
struct Castle {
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
    fn new(section: &CastleSection, api_secret: String) -> Self {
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

    fn widget(&self) -> String {
        let pk = js_string_literal(&self.publishable_key);
        format!(
            r#"<script src="https://cdn.jsdelivr.net/npm/@castleio/castle-js@2.2.0/dist/castle.browser.js"></script><input type="hidden" name="castle_request_token" value=""><script>(function(){{if(window.Castle&&typeof window.Castle.configure==="function"){{window.Castle.configure({{pk:{pk}}});}}document.currentScript.closest("form").addEventListener("submit",function(e){{var f=this,i=f.querySelector('input[name="castle_request_token"]');if(i.value||!window.Castle||typeof window.Castle.createRequestToken!=="function")return;e.preventDefault();window.Castle.createRequestToken().then(function(t){{i.value=t;f.submit();}});}});}})();</script>"#
        )
    }

    async fn verify(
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

/// Bounded per-trial and unscoped AI Labyrinth trap-visit state cleared by `Online::reset()`.
#[derive(Default)]
struct TrapState {
    unscoped_trapped: bool,
    trapped_trials: HashSet<String>,
    trial_order: VecDeque<String>,
}

impl TrapState {
    fn mark_trapped(&mut self, trial: Option<&str>) {
        match trial {
            Some(id) => {
                if self.trapped_trials.insert(id.to_owned()) {
                    if self.trial_order.len() >= TRIAL_CAPACITY
                        && let Some(oldest) = self.trial_order.pop_front()
                    {
                        self.trapped_trials.remove(&oldest);
                    }
                    self.trial_order.push_back(id.to_owned());
                }
            }
            None => self.unscoped_trapped = true,
        }
    }

    fn is_trapped(&self, trial: Option<&str>) -> bool {
        match trial {
            Some(id) => self.trapped_trials.contains(id),
            None => self.unscoped_trapped,
        }
    }

    fn clear(&mut self) {
        self.unscoped_trapped = false;
        self.trapped_trials.clear();
        self.trial_order.clear();
    }
}

/// Zero-secret Cloudflare Free AI Labyrinth target (`#4632`).
#[derive(Default)]
struct AiLabyrinth {
    state: Mutex<TrapState>,
}

impl AiLabyrinth {
    fn new() -> Self {
        Self::default()
    }

    fn reset(&self) {
        self.state.lock().clear();
    }

    fn page(trial: Option<&str>) -> Reply {
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        Reply::html(format!(
            concat!(
                r#"<!doctype html><html><head><meta charset="utf-8"><title>ai_labyrinth</title></head><body>"#,
                r#"<form method="post" action="/ai_labyrinth/verify{suffix}"><button type="submit">Continue</button></form>"#,
                r#"<a href="/ai_labyrinth/trap{suffix}" rel="nofollow" aria-hidden="true" tabindex="-1" style="display:none">Archive index</a>"#,
                r#"</body></html>"#
            ),
            suffix = suffix,
        ))
    }

    fn enter_trap(&self, trial: Option<&str>) -> (Reply, Verdict) {
        self.state.lock().mark_trapped(trial);
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        let reply = Reply::html(format!(
            concat!(
                r#"<!doctype html><html><head><meta charset="utf-8"><title>archive</title></head><body>"#,
                r#"<p id="verdict">failed</p>"#,
                r#"<a href="/ai_labyrinth/trap{suffix}" rel="nofollow" aria-hidden="true" tabindex="-1">More archive entries</a>"#,
                r#"</body></html>"#
            ),
            suffix = suffix,
        ));
        (
            reply,
            Verdict::new(Vendor::AiLabyrinth, Outcome::Failed, "entered_labyrinth"),
        )
    }

    fn verify(&self, trial: Option<&str>) -> Verdict {
        if self.state.lock().is_trapped(trial) {
            Verdict::new(Vendor::AiLabyrinth, Outcome::Failed, "entered_labyrinth")
        } else {
            Verdict::passed(Vendor::AiLabyrinth)
        }
    }
}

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
struct FriendlyCaptcha {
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
    fn new(section: &FriendlyCaptchaSection, api_key: String) -> Self {
        Self {
            site_key: section.site_key.clone(),
            api_key,
            endpoint: section
                .endpoint
                .clone()
                .unwrap_or_else(|| FRIENDLY_CAPTCHA_DEFAULT_ENDPOINT.to_owned()),
        }
    }

    fn widget(&self) -> String {
        let key = escape(&self.site_key);
        format!(
            r#"<script type="module" src="https://cdn.jsdelivr.net/npm/@friendlycaptcha/sdk@0.1.33/site.min.js" async defer></script><div class="frc-captcha" data-sitekey="{key}"></div>"#
        )
    }

    async fn verify(&self, client: &reqwest::Client, token: &str) -> Verdict {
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

/// `text` escaped for an HTML attribute.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `text` encoded as a JavaScript string literal safe inside an inline `<script>`.
fn js_string_literal(text: &str) -> String {
    serde_json::to_string(text)
        .expect("invariant: JSON string encoding of UTF-8 text is infallible")
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}
