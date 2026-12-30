//! The tier each crawl request takes, and what a call its tier cannot
//! serve exactly leads to (spec #579's `tiers`; ADRs 0020, 0023 and 0093).
//!
//! `fetch.tier` forces a tier for the Run, or for one Label, whose own
//! value wins for its requests. Under `auto`, set for its Label or its
//! Run or left at the built-in default, the engine chooses: the crawl
//! learns the tier per Label on a domain (`goodfetch-crawl`'s
//! `tier_choice`), its HTTP leaving from where `fetch.http_from` says. A
//! Label also takes the other settings `setting_scopes::LABEL_SETTINGS`
//! lists, and is refused any other. A call the request's tier cannot serve exactly
//! escalates the request to the browser under `auto`, and fails with
//! `browser_required` under a forced tier, which nothing escalates.
//!
//! Size: one concern, parsing and resolving per-Label settings and tier
//! choices from `LABEL_SETTINGS`, kept together so every Label-scoped key
//! follows one validation and inheritance rule.

use std::collections::{BTreeMap, BTreeSet};

use encoding_rs::Encoding;
use goodfetch_engine::settings::{SettingsError, Values};
use goodfetch_engine::settings_error::below_registrable;
use goodfetch_engine::{CallError, named};
use goodfetch_extractor::BuiltIn;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::continuous::{
    LastmodHint, REVISIT_CHANGE_CHECK, REVISIT_CHANGE_CHECK_VALUES, REVISIT_GONE_AFTER,
    REVISIT_ON_ERROR, REVISIT_ON_UNCHANGED, REVISIT_ON_UNCHANGED_VALUES, REVISIT_POLICY,
    REVISIT_SITE_HINTS_CACHE_CONTROL, REVISIT_SITE_HINTS_CHANGEFREQ, REVISIT_SITE_HINTS_EXPIRES,
    REVISIT_SITE_HINTS_LASTMOD, REVISIT_SITE_HINTS_LASTMOD_VALUES, REVISIT_SITE_HINTS_PRIORITY,
    REVISIT_SITE_HINTS_RETRY_AFTER, RevisitChangeCheck, RevisitOnUnchanged, RevisitPolicy,
};
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_CONTENT_TYPES, CRAWL_FEED_DATASET, CRAWL_FEED_NODE_SELECTOR,
    CRAWL_HANDLE_STATUSES, CRAWL_RETRY_HANDLER_FAILED, LabelDeclaration,
};
use goodfetch_protocol::foxhound::fetch::{
    BROWSER_REQUIRED, BrowserRequiredDetails, FETCH_ENCODING, FETCH_HTTP_FROM,
    FETCH_KEPT_RESPONSES_MAX_SIZE, FETCH_KEPT_RESPONSES_URLS, FETCH_STRICT_HTTP, FETCH_TIER,
    FETCH_TIER_RACE, FETCH_TIERS, FetchTier, HTTP_FROM_VALUES, KeptResponseUrl,
};
use goodfetch_protocol::foxhound::frontier::{CRAWL_KEEP_URL_FRAGMENT, CRAWL_TRAP_LINKS_AVOID};
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::page::access_mode::BROWSER_ACCESS_MODE;
use goodfetch_protocol::page::{CONTENT_EXTRACTOR, CONTENT_EXTRACTORS};
use goodfetch_protocol::secrets::placeholders::{BoundPlaceholder, SECRETS_PLACEHOLDERS};
use goodfetch_protocol::setting_scopes::LABEL_SETTINGS;
use goodfetch_protocol::settings::http_credentials::HTTP_CREDENTIALS_SHAPE;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::{
    RunOrigin, SESSION_HTTP_CREDENTIALS, SESSION_PAGE_CHECK, SESSION_SOURCE, SETTING_INVALID,
    SETTING_NOT_APPLICABLE, SettingInvalidDetails, SettingNotApplicableDetails, SettingsLayer,
    TIMEOUT_HOOK,
};
use serde_json::{Map, Value, json};

use crate::content_types::ContentTypes;

/// What the keys inside a Label's `session.source` start with, once its
/// shape is spelled out key by key.
const SESSION_SOURCE_KEYS: &str = "session.source.";

/// What every `proxy.*` key starts with: the Run's own, never a Label's.
const PROXY_KEYS: &str = "proxy.";

/// What every `stealth.*` key starts with: the Run's own, never a Label's.
const STEALTH_KEYS: &str = "stealth.";

/// What every `identified.*` key starts with: the Run's own, never a Label's.
const IDENTIFIED_KEYS: &str = "identified.";

/// The Labels a crawl declares, each with what it sets of its own: its
/// `fetch.tier`, the `fetch.http_from`, the `fetch.encoding`, `crawl.content_types` (ADR 0119) and
/// `session.page_check` it sets, if any (ADR 0093), whether it keeps its URLs' fragments
/// (`crawl.keep_url_fragment`, ADR 0120) and whether it keeps responses
/// for its handler (`fetch.kept_responses.urls`, ADR 0110), when it says,
/// the main-content step its pages' `formats` read with
/// (`content.extractor`, spec #580), and how long each call of a Hook on its
/// requests may run (`timeout.hook`) and whether a failed handler or Hook
/// call is tried again (`crawl.retry.handler_failed`, ADR 0104). Its
/// `session.source` is the Session pool's to read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LabelSettings {
    tiers: BTreeMap<String, SetTier>,
    http_from: BTreeMap<String, HttpFrom>,
    encodings: BTreeMap<String, String>,
    content_types: BTreeMap<String, ContentTypes>,
    handle_statuses: BTreeMap<String, BTreeSet<u16>>,
    page_checks: BTreeMap<String, PageCheck>,
    fragments: BTreeMap<String, bool>,
    avoid_trap_links: BTreeMap<String, bool>,
    kept_responses: BTreeMap<String, Vec<KeptResponseUrl>>,
    kept_responses_max_size: BTreeMap<String, u64>,
    extractors: BTreeMap<String, BuiltIn>,
    hook_timeouts: BTreeMap<String, u64>,
    retries_handler_failed: BTreeMap<String, bool>,
    revisit_policies: BTreeMap<String, RevisitPolicy>,
    revisit_change_checks: BTreeMap<String, RevisitChangeCheck>,
    revisit_on_unchanged: BTreeMap<String, RevisitOnUnchanged>,
    revisit_on_error: BTreeMap<String, u64>,
    revisit_gone_after: BTreeMap<String, u32>,
    revisit_site_hints_cache_control: BTreeMap<String, bool>,
    revisit_site_hints_expires: BTreeMap<String, bool>,
    revisit_site_hints_retry_after: BTreeMap<String, bool>,
    revisit_site_hints_changefreq: BTreeMap<String, bool>,
    revisit_site_hints_priority: BTreeMap<String, bool>,
    revisit_site_hints_lastmod: BTreeMap<String, LastmodHint>,
    secret_placeholders: BTreeMap<String, Value>,
    http_credentials: BTreeMap<String, Value>,
}

/// HTTP response-header site-hint switches for revisit scheduling (ADR 0139).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevisitSiteHints {
    /// Whether `Cache-Control` headers inform revisit scheduling.
    pub cache_control: bool,
    /// Whether `Expires` headers inform revisit scheduling.
    pub expires: bool,
    /// Whether `Retry-After` headers inform revisit scheduling.
    pub retry_after: bool,
}

/// How a request's tier is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choosing {
    /// Under `auto`, set or the built-in default: the engine chooses.
    Engine,
    /// `fetch.tier` forces this tier.
    Forced(TierChoice),
}

/// Where a request's HTTP leaves from where the engine chooses its tier:
/// `fetch.http_from`, the Run's or a declared Label's own (ADR 0023).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HttpFrom {
    /// From inside the Session's browser, as `browser_fetch`.
    Browser,
    /// Learned per Label, the default (issue 3106); as
    /// [`HttpFrom::Transport`] until the engine learns which client a site
    /// accepts.
    #[default]
    Learned,
    /// From a Session's own HTTP transport, as `http`.
    Transport,
}

impl HttpFrom {
    /// The value `name` names, if it names one.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "browser" => Some(Self::Browser),
            "learned" => Some(Self::Learned),
            "transport" => Some(Self::Transport),
            _ => None,
        }
    }

    /// The Run's own `fetch.http_from` under `settings`.
    pub fn of_run(settings: &goodfetch_engine::settings::Resolved) -> Self {
        settings
            .value(&FETCH_HTTP_FROM)
            .as_str()
            .and_then(Self::named)
            .unwrap_or_default()
    }

    /// Whether the HTTP it chooses leaves from a Session's own transport
    /// rather than from inside its browser.
    pub const fn from_transport(self) -> bool {
        match self {
            Self::Browser => false,
            Self::Learned | Self::Transport => true,
        }
    }
}

/// The Run's own `fetch.tier`: automatic (whether set or by built-in default),
/// forced to one tier, or prohibited from every browser under
/// `fetch.strict_http` (issue 2511; spec #4754).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunTier {
    /// `auto`: set, or the built-in default.
    Auto,
    /// A tier the Run forces via `fetch.tier`.
    Forced(FetchTier),
    /// `fetch.strict_http: true`: resolves to `http` across every scope and
    /// prohibits every browser discovery, probe, download and launch.
    StrictHttp,
}

/// A declared Label's own `fetch.tier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetTier {
    /// None is set, for a Label: the Run's applies.
    Unset,
    /// `auto`: set for this Label.
    Auto,
    /// A tier this Label forces.
    Forced(FetchTier),
}

impl LabelSettings {
    /// The Labels `labels` declares, read from their settings.
    ///
    /// # Errors
    ///
    /// `setting_not_applicable` for a key a Label does not take here (every
    /// key but `fetch.tier`, `fetch.http_from`, `fetch.encoding`,
    /// `crawl.content_types`,
    /// `session.page_check`, `crawl.keep_url_fragment`,
    /// `fetch.kept_responses.urls`, `content.extractor`, `timeout.hook`,
    /// `crawl.retry.handler_failed` and
    /// `session.source`, which the Session pool reads; `fetch.tier_race`,
    /// `browser.access_mode`, and every `proxy.*`, `stealth.*`, and
    /// `identified.*` key, the pools' identity policy, are the Run's only), and
    /// `setting_invalid` for a `fetch.tier` that names no tier, a
    /// `fetch.http_from` that names no sender, a `fetch.encoding` that is
    /// no WHATWG Encoding label, a
    /// `crawl.content_types` that is no list of media ranges, a
    /// `session.page_check` that is no Page check, a
    /// `crawl.keep_url_fragment` that is no Boolean, a
    /// `fetch.kept_responses.urls` that is no list of patterns, a
    /// `content.extractor` that names no built-in, a `timeout.hook` that is
    /// no duration in milliseconds or a `crawl.retry.handler_failed` that
    /// is no Boolean.
    pub fn of(labels: &BTreeMap<String, LabelDeclaration>) -> Result<Self, CallError> {
        let mut settings = Self {
            tiers: BTreeMap::new(),
            http_from: BTreeMap::new(),
            encodings: BTreeMap::new(),
            content_types: BTreeMap::new(),
            handle_statuses: BTreeMap::new(),
            page_checks: BTreeMap::new(),
            fragments: BTreeMap::new(),
            avoid_trap_links: BTreeMap::new(),
            kept_responses: BTreeMap::new(),
            kept_responses_max_size: BTreeMap::new(),
            extractors: BTreeMap::new(),
            hook_timeouts: BTreeMap::new(),
            retries_handler_failed: BTreeMap::new(),
            revisit_policies: BTreeMap::new(),
            revisit_change_checks: BTreeMap::new(),
            revisit_on_unchanged: BTreeMap::new(),
            revisit_on_error: BTreeMap::new(),
            revisit_gone_after: BTreeMap::new(),
            revisit_site_hints_cache_control: BTreeMap::new(),
            revisit_site_hints_expires: BTreeMap::new(),
            revisit_site_hints_retry_after: BTreeMap::new(),
            revisit_site_hints_changefreq: BTreeMap::new(),
            revisit_site_hints_priority: BTreeMap::new(),
            revisit_site_hints_lastmod: BTreeMap::new(),
            secret_placeholders: BTreeMap::new(),
            http_credentials: BTreeMap::new(),
        };
        for (name, declaration) in labels {
            let mut keys = Vec::new();
            flatten("", &declaration.settings, &mut keys);
            let mut tier = SetTier::Unset;
            for (key, value) in keys {
                settings.apply_key(name, key, &value, &mut tier)?;
            }
            settings.tiers.insert(name.clone(), tier);
        }
        Ok(settings)
    }

    fn apply_key(
        &mut self,
        name: &str,
        key: String,
        value: &Value,
        tier: &mut SetTier,
    ) -> Result<(), CallError> {
        if key == FETCH_HTTP_FROM.name {
            self.http_from
                .insert(name.to_owned(), http_from_of(name, &key, value)?);
        } else if key == FETCH_ENCODING.name {
            if let Some(encoding) = encoding(name, value)? {
                self.encodings.insert(name.to_owned(), encoding);
            }
        } else if key == CRAWL_CONTENT_TYPES.name {
            let types =
                ContentTypes::of(value).map_err(|reason| invalid(name, &key, value, &reason))?;
            self.content_types.insert(name.to_owned(), types);
        } else if key == CRAWL_FEED_DATASET.name || key == CRAWL_FEED_NODE_SELECTOR.name {
            // `goodfetch-crawl::feed_staging::FeedStagingConfig` reads and validates
            // a Label's own feed staging target and XML node selector (#4857).
        } else if key == CRAWL_HANDLE_STATUSES.name {
            let statuses = handle_statuses_of(name, &key, value)?;
            self.handle_statuses.insert(name.to_owned(), statuses);
        } else if key == SESSION_PAGE_CHECK.name {
            if let Some(check) = page_check_of(name, value)? {
                self.page_checks.insert(name.to_owned(), check);
            }
        } else if key == CRAWL_KEEP_URL_FRAGMENT.name {
            self.fragments
                .insert(name.to_owned(), boolean(name, &key, value)?);
        } else if key == CRAWL_TRAP_LINKS_AVOID.name {
            self.avoid_trap_links
                .insert(name.to_owned(), boolean(name, &key, value)?);
        } else if key == FETCH_KEPT_RESPONSES_URLS.name {
            self.kept_responses
                .insert(name.to_owned(), kept_responses_of(name, &key, value)?);
        } else if key == FETCH_KEPT_RESPONSES_MAX_SIZE.name {
            self.kept_responses_max_size
                .insert(name.to_owned(), count(name, &key, value)?);
        } else if key == CONTENT_EXTRACTOR.name {
            self.extractors
                .insert(name.to_owned(), extractor_of(name, &key, value)?);
        } else if key == TIMEOUT_HOOK.name {
            self.hook_timeouts
                .insert(name.to_owned(), millis(name, &key, value)?);
        } else if key == CRAWL_RETRY_HANDLER_FAILED.name {
            self.retries_handler_failed
                .insert(name.to_owned(), boolean(name, &key, value)?);
        } else if key == SECRETS_PLACEHOLDERS.name {
            let placeholders = secret_placeholders_of(name, value)?;
            self.secret_placeholders
                .insert(name.to_owned(), placeholders);
        } else if key == SESSION_HTTP_CREDENTIALS.name {
            let credentials = http_credentials_of(name, value)?;
            self.http_credentials.insert(name.to_owned(), credentials);
        } else if self.apply_revisit_key(name, &key, value)? {
            // Handled by `apply_revisit_key`.
        } else if key == SESSION_SOURCE.name
            || key.starts_with(SESSION_SOURCE_KEYS)
            || key == SESSION_POOL_SOURCES.name
        {
            // The Session pool reads a Label's own Session source and pool sources.
        } else if key == FETCH_TIER.name {
            *tier = tier_of(name, key, value)?;
        } else {
            return Err(not_taken(name, key));
        }
        Ok(())
    }

    fn apply_revisit_key(
        &mut self,
        name: &str,
        key: &str,
        value: &Value,
    ) -> Result<bool, CallError> {
        if key == REVISIT_POLICY.name {
            let policy =
                RevisitPolicy::read(value).map_err(|reason| invalid(name, key, value, &reason))?;
            self.revisit_policies.insert(name.to_owned(), policy);
        } else if key == REVISIT_CHANGE_CHECK.name {
            let Some(check) = RevisitChangeCheck::read(value) else {
                return Err(invalid(
                    name,
                    key,
                    value,
                    &format!("is none of {}", REVISIT_CHANGE_CHECK_VALUES.join(", ")),
                ));
            };
            self.revisit_change_checks.insert(name.to_owned(), check);
        } else if key == REVISIT_ON_UNCHANGED.name {
            let Some(on_unchanged) = RevisitOnUnchanged::read(value) else {
                return Err(invalid(
                    name,
                    key,
                    value,
                    &format!("is none of {}", REVISIT_ON_UNCHANGED_VALUES.join(", ")),
                ));
            };
            self.revisit_on_unchanged
                .insert(name.to_owned(), on_unchanged);
        } else if key == REVISIT_ON_ERROR.name {
            self.revisit_on_error
                .insert(name.to_owned(), millis(name, key, value)?);
        } else if key == REVISIT_GONE_AFTER.name {
            let Some(count) = value
                .as_u64()
                .filter(|&count| count >= 1)
                .and_then(|count| u32::try_from(count).ok())
            else {
                return Err(invalid(
                    name,
                    key,
                    value,
                    "is not a whole number of at least 1",
                ));
            };
            self.revisit_gone_after.insert(name.to_owned(), count);
        } else if key == REVISIT_SITE_HINTS_CACHE_CONTROL.name {
            self.revisit_site_hints_cache_control
                .insert(name.to_owned(), boolean(name, key, value)?);
        } else if key == REVISIT_SITE_HINTS_EXPIRES.name {
            self.revisit_site_hints_expires
                .insert(name.to_owned(), boolean(name, key, value)?);
        } else if key == REVISIT_SITE_HINTS_RETRY_AFTER.name {
            self.revisit_site_hints_retry_after
                .insert(name.to_owned(), boolean(name, key, value)?);
        } else if key == REVISIT_SITE_HINTS_CHANGEFREQ.name {
            self.revisit_site_hints_changefreq
                .insert(name.to_owned(), boolean(name, key, value)?);
        } else if key == REVISIT_SITE_HINTS_PRIORITY.name {
            self.revisit_site_hints_priority
                .insert(name.to_owned(), boolean(name, key, value)?);
        } else if key == REVISIT_SITE_HINTS_LASTMOD.name {
            let Some(raw) = value.as_str() else {
                return Err(invalid(
                    name,
                    key,
                    value,
                    "is not one of `learned`, `always`, `off`",
                ));
            };
            if !REVISIT_SITE_HINTS_LASTMOD_VALUES.contains(&raw) {
                return Err(invalid(
                    name,
                    key,
                    value,
                    "is not one of `learned`, `always`, `off`",
                ));
            }
            self.revisit_site_hints_lastmod
                .insert(name.to_owned(), LastmodHint::from_setting(raw));
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// The `revisit.policy` of `label`, falling back to `run` when the Label
    /// sets none (ADR 0139).
    #[must_use]
    pub fn revisit_policy<'a>(&'a self, label: &str, run: &'a RevisitPolicy) -> &'a RevisitPolicy {
        self.revisit_policies.get(label).unwrap_or(run)
    }

    /// The `revisit.change_check` of `label`, falling back to `run` when the
    /// Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_change_check(&self, label: &str, run: RevisitChangeCheck) -> RevisitChangeCheck {
        self.revisit_change_checks
            .get(label)
            .copied()
            .unwrap_or(run)
    }

    /// The `revisit.on_unchanged` of `label`, falling back to `run` when the
    /// Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_on_unchanged(&self, label: &str, run: RevisitOnUnchanged) -> RevisitOnUnchanged {
        self.revisit_on_unchanged.get(label).copied().unwrap_or(run)
    }

    /// The `revisit.on_error` of `label` in milliseconds, falling back to `run`
    /// when the Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_on_error(&self, label: &str, run: u64) -> u64 {
        self.revisit_on_error.get(label).copied().unwrap_or(run)
    }

    /// The `revisit.gone_after` of `label`, falling back to `run` when the
    /// Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_gone_after(&self, label: &str, run: u32) -> u32 {
        self.revisit_gone_after.get(label).copied().unwrap_or(run)
    }

    /// The HTTP response-header site-hint switches of `label`, each falling
    /// back to `run` when the Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_site_hints(&self, label: &str, run: RevisitSiteHints) -> RevisitSiteHints {
        RevisitSiteHints {
            cache_control: self
                .revisit_site_hints_cache_control
                .get(label)
                .copied()
                .unwrap_or(run.cache_control),
            expires: self
                .revisit_site_hints_expires
                .get(label)
                .copied()
                .unwrap_or(run.expires),
            retry_after: self
                .revisit_site_hints_retry_after
                .get(label)
                .copied()
                .unwrap_or(run.retry_after),
        }
    }

    /// The `revisit.site_hints.changefreq` switch of `label`, falling back to
    /// `run` when the Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_site_hints_changefreq(&self, label: &str, run: bool) -> bool {
        self.revisit_site_hints_changefreq
            .get(label)
            .copied()
            .unwrap_or(run)
    }

    /// The `revisit.site_hints.priority` switch of `label`, falling back to
    /// `run` when the Label sets none (ADR 0139).
    #[must_use]
    pub fn revisit_site_hints_priority(&self, label: &str, run: bool) -> bool {
        self.revisit_site_hints_priority
            .get(label)
            .copied()
            .unwrap_or(run)
    }

    /// The `revisit.site_hints.lastmod` mode of `label`, falling back to `run`
    /// when the Label sets none (ADR 0139, spec #1836).
    #[must_use]
    pub fn revisit_site_hints_lastmod(&self, label: &str, run: LastmodHint) -> LastmodHint {
        self.revisit_site_hints_lastmod
            .get(label)
            .copied()
            .unwrap_or(run)
    }

    /// Each Label that declares `revisit.change_check`, with its value.
    pub fn revisit_change_checks(&self) -> impl Iterator<Item = (&str, RevisitChangeCheck)> {
        self.revisit_change_checks
            .iter()
            .map(|(name, check)| (name.as_str(), *check))
    }

    /// Each declared Label that sets `timeout.hook`, with its value in
    /// milliseconds.
    pub fn hook_timeouts(&self) -> impl Iterator<Item = (&str, u64)> {
        self.hook_timeouts
            .iter()
            .map(|(name, millis)| (name.as_str(), *millis))
    }

    /// The `crawl.retry.handler_failed` the Label `label` sets: `None` when
    /// it leaves it to the Run.
    pub fn retries_handler_failed(&self, label: &str) -> Option<bool> {
        self.retries_handler_failed.get(label).copied()
    }

    /// The main-content step the Label `label` chooses with
    /// `content.extractor`: `None` when it leaves it to the Run.
    pub fn extractor(&self, label: &str) -> Option<BuiltIn> {
        self.extractors.get(label).copied()
    }

    /// Each declared Label, with the `fetch.tier` it sets.
    pub fn tiers(&self) -> impl Iterator<Item = (&str, SetTier)> {
        self.tiers
            .iter()
            .map(|(name, tier)| (name.as_str(), tier.clone()))
    }

    /// Each declared Label that sets `crawl.keep_url_fragment`, with its
    /// value.
    pub fn fragments(&self) -> impl Iterator<Item = (&str, bool)> {
        self.fragments
            .iter()
            .map(|(name, keeps)| (name.as_str(), *keeps))
    }

    /// The `crawl.keep_url_fragment` the Label `label` sets: `None` when
    /// it leaves it to the Run.
    pub fn keeps_fragment(&self, label: &str) -> Option<bool> {
        self.fragments.get(label).copied()
    }

    /// Each declared Label that sets `crawl.trap_links.avoid`, with its value.
    pub fn avoid_trap_links(&self) -> impl Iterator<Item = (&str, bool)> {
        self.avoid_trap_links
            .iter()
            .map(|(name, avoids)| (name.as_str(), *avoids))
    }

    /// Whether the Label `label` sets `fetch.kept_responses.urls`, and to
    /// a list that keeps any: `None` when it leaves it to the Run.
    pub fn keeps_responses(&self, label: &str) -> Option<bool> {
        self.kept_responses
            .get(label)
            .map(|patterns| !patterns.is_empty())
    }

    /// The `fetch.kept_responses.urls` patterns declared by `label`, if any.
    pub fn kept_response_urls(&self, label: &str) -> Option<&[KeptResponseUrl]> {
        self.kept_responses.get(label).map(Vec::as_slice)
    }

    /// The `fetch.kept_responses.max_size` declared by `label`, if any.
    pub fn kept_response_max_size(&self, label: &str) -> Option<u64> {
        self.kept_responses_max_size.get(label).copied()
    }

    /// Compiles each declared Label's kept-response config against the Run's
    /// defaults (`run_urls`, `run_max_size`), once per crawl start (ADR 0140).
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` if any pattern is unsupported.
    pub fn compile_kept_responses(
        &self,
        run_urls: &[KeptResponseUrl],
        run_max_size: u64,
    ) -> Result<
        (
            crate::kept_responses::KeptResponsesConfig,
            BTreeMap<String, crate::kept_responses::KeptResponsesConfig>,
        ),
        CallError,
    > {
        let run_config =
            crate::kept_responses::KeptResponsesConfig::compile(run_urls, run_max_size)?;
        let mut by_label = BTreeMap::new();
        let labels: std::collections::BTreeSet<&str> = self
            .kept_responses
            .keys()
            .chain(self.kept_responses_max_size.keys())
            .map(String::as_str)
            .collect();
        for label in labels {
            let urls = self
                .kept_responses
                .get(label)
                .map_or(run_urls, Vec::as_slice);
            let max_size = self
                .kept_responses_max_size
                .get(label)
                .copied()
                .unwrap_or(run_max_size);
            let compiled = crate::kept_responses::KeptResponsesConfig::compile(urls, max_size)?;
            by_label.insert(label.to_owned(), compiled);
        }
        Ok((run_config, by_label))
    }

    /// Each declared Label that sets `fetch.http_from`, with its value.
    pub fn own_http_from(&self) -> impl Iterator<Item = (&str, HttpFrom)> {
        self.http_from
            .iter()
            .map(|(name, http_from)| (name.as_str(), *http_from))
    }

    /// Where the HTTP of a request of `label` leaves from where the engine
    /// chooses its tier: its Label's `fetch.http_from`, else `run`, the
    /// Run's.
    pub fn http_from(&self, label: &str, run: HttpFrom) -> HttpFrom {
        self.http_from.get(label).copied().unwrap_or(run)
    }

    /// The encoding `fetch.encoding` forces on the own document of a
    /// request of `label` (ADR 0119): its Label's, else `run`, the Run's
    /// label.
    pub fn encoding(&self, label: &str, run: Option<&str>) -> Option<&'static Encoding> {
        self.encodings
            .get(label)
            .map(String::as_str)
            .or(run)
            .and_then(|label| Encoding::for_label(label.as_bytes()))
    }

    /// The types `crawl.content_types` lets the own document of a request
    /// of `label` be (ADR 0119): its Label's, else `run`, the Run's.
    pub fn content_types(&self, label: &str, run: &ContentTypes) -> ContentTypes {
        self.content_types.get(label).unwrap_or(run).clone()
    }

    /// The statuses `crawl.handle_statuses` hands to the handler as they are
    /// for a request of `label` (ADRs 0093 and 0118): its Label's, else `run`,
    /// the Run's.
    pub fn handle_statuses(&self, label: &str, run: &BTreeSet<u16>) -> BTreeSet<u16> {
        self.handle_statuses.get(label).unwrap_or(run).clone()
    }

    /// The Page check the Label `label` declares of its own, if it does.
    pub fn page_check(&self, label: &str) -> Option<&PageCheck> {
        self.page_checks.get(label)
    }

    /// Each declared Label that declares a Page check of its own, with it.
    pub fn page_checks(&self) -> impl Iterator<Item = (&str, &PageCheck)> {
        self.page_checks
            .iter()
            .map(|(name, check)| (name.as_str(), check))
    }

    /// Each declared Label that forces a tier, with it.
    pub fn forced(&self) -> impl Iterator<Item = (&str, FetchTier)> {
        self.tiers.iter().filter_map(|(name, tier)| match tier {
            SetTier::Forced(tier) => Some((name.as_str(), tier.clone())),
            SetTier::Unset | SetTier::Auto => None,
        })
    }

    /// The Session-applicable settings (`secrets.placeholders` and
    /// `session.http_credentials`) that the Label `label` declares over its
    /// Run's settings (ADRs 0092 and 0093).
    pub fn session_values(&self, label: &str) -> Values {
        let mut table = Map::new();
        if let Some(placeholders) = self.secret_placeholders.get(label) {
            table.insert(SECRETS_PLACEHOLDERS.name.to_owned(), placeholders.clone());
        }
        if let Some(credentials) = self.http_credentials.get(label) {
            table.insert(
                SESSION_HTTP_CREDENTIALS.name.to_owned(),
                credentials.clone(),
            );
        }
        if table.is_empty() {
            return Values::default();
        }
        Values::read(SettingsLayer::Run, &table, Product::Foxhound)
            .expect(
                "invariant: Label `secrets.placeholders` and `session.http_credentials` were validated by `LabelSettings::of`",
            )
            .from_origin(RunOrigin::Settings)
    }

    /// Every declared Label that sets Session-applicable settings, with those
    /// settings ready to layer over the Run's resolved settings.
    pub fn labels_with_session_values(&self) -> impl Iterator<Item = (&str, Values)> + '_ {
        let names: BTreeSet<&str> = self
            .secret_placeholders
            .keys()
            .chain(self.http_credentials.keys())
            .map(String::as_str)
            .collect();
        names
            .into_iter()
            .map(|name| (name, self.session_values(name)))
    }

    /// How the tier of a request of `label` is chosen, the Run's own
    /// `fetch.tier` being `run`.
    pub fn choose(&self, label: &str, run: RunTier) -> Choosing {
        match (
            self.tiers.get(label).cloned().unwrap_or(SetTier::Unset),
            run,
        ) {
            (SetTier::Forced(FetchTier::Http), RunTier::StrictHttp) => {
                Choosing::Forced(TierChoice {
                    tier: FetchTier::Http,
                    forced: Some(Forced {
                        label: Some(label.to_owned()),
                        strict_http: true,
                    }),
                })
            }
            (SetTier::Forced(_) | SetTier::Auto | SetTier::Unset, RunTier::StrictHttp) => {
                Choosing::Forced(TierChoice {
                    tier: FetchTier::Http,
                    forced: Some(Forced {
                        label: None,
                        strict_http: true,
                    }),
                })
            }
            (SetTier::Forced(tier), _) => Choosing::Forced(TierChoice {
                tier,
                forced: Some(Forced {
                    label: Some(label.to_owned()),
                    strict_http: false,
                }),
            }),
            (SetTier::Auto, _) | (SetTier::Unset, RunTier::Auto) => Choosing::Engine,
            (SetTier::Unset, RunTier::Forced(tier)) => Choosing::Forced(TierChoice {
                tier,
                forced: Some(Forced {
                    label: None,
                    strict_http: false,
                }),
            }),
        }
    }
}

/// `setting_not_applicable` for the Label `name`'s `key`, which a Label
/// does not take: `proxy.*`, `browser.access_mode`, `stealth.*`, and
/// `identified.*` never, since a Run's proxy, Access mode and stealth
/// settings apply to every Session of its pools, so one crawl presents one
/// identity policy (ADRs 0093 and 0117); `fetch.tier_race` is the Run's
/// only; the others ADR 0093 gives a Label, not yet in this engine
/// (issue 1472).
fn not_taken(name: &str, key: String) -> CallError {
    let why = if key == PROXY_KEYS.trim_end_matches('.') || key.starts_with(PROXY_KEYS) {
        "which a Label never takes: a Run's proxy settings apply to every Session of its Session pools, so one crawl presents one identity policy".to_owned()
    } else if key == BROWSER_ACCESS_MODE.name
        || key == STEALTH_KEYS.trim_end_matches('.')
        || key.starts_with(STEALTH_KEYS)
        || key == IDENTIFIED_KEYS.trim_end_matches('.')
        || key.starts_with(IDENTIFIED_KEYS)
    {
        "which a Label never takes: a Run's Access mode and stealth settings apply to every Session of its Session pools, so one crawl presents one identity policy".to_owned()
    } else {
        let only = if key == FETCH_TIER_RACE.name {
            " is set for the Run only"
        } else {
            ""
        };
        let taken: Vec<String> = LABEL_SETTINGS
            .iter()
            .map(|setting| format!("`{}`", named::setting(setting.name)))
            .collect();
        format!(
            "which a Label does not take in this engine{only}: only {} are set per Label",
            taken.join(", ")
        )
    };
    CallError::new(
        &SETTING_NOT_APPLICABLE,
        format!(
            "The Label `{name}` sets `{set}`, {why}; set `{set}` for the Run instead.",
            set = named::setting(&key)
        ),
        &SettingNotApplicableDetails {
            key,
            layer: SettingsLayer::Run,
            fix: "the Run's settings".to_owned(),
        },
    )
}

/// The tier the Label `label` sets its `fetch.tier` to with `value`.
///
/// # Errors
///
/// `SETTING_INVALID` when `value` names neither auto nor a tier.
fn tier_of(label: &str, key: String, value: &Value) -> Result<SetTier, CallError> {
    let text = value.as_str();
    match (text, text.and_then(FetchTier::named)) {
        (Some("auto"), _) => Ok(SetTier::Auto),
        (_, Some(forced)) => Ok(SetTier::Forced(forced)),
        _ => Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "The Label `{label}` sets `fetch.tier` to {value}, which is none of {}.",
                FETCH_TIERS.join(", ")
            ),
            &SettingInvalidDetails {
                key,
                layer: Some(SettingsLayer::Run),
                reason: format!("{value} is none of {}", FETCH_TIERS.join(", ")),
                limit: None,
                fix: None,
            },
        )),
    }
}

/// Where the Label `label` sends its HTTP from, as its `fetch.http_from`
/// sets it to `value`.
///
/// # Errors
///
/// `SETTING_INVALID` when `value` names no sender.
fn http_from_of(label: &str, key: &str, value: &Value) -> Result<HttpFrom, CallError> {
    value.as_str().and_then(HttpFrom::named).ok_or_else(|| {
        invalid(
            label,
            key,
            value,
            &format!("is none of {}", HTTP_FROM_VALUES.join(", ")),
        )
    })
}

/// `setting_invalid` for the Label `name`'s `key`, set to `value`, which
/// `reason`.
fn invalid(name: &str, key: &str, value: &Value, reason: &str) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        format!(
            "The Label `{name}` sets `{}` to {value}, which {reason}.",
            named::setting(key)
        ),
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: format!("{value} {reason}"),
            limit: None,
            fix: None,
        },
    )
}

/// The duration in milliseconds the Label `name` sets `key` to.
///
/// # Errors
///
/// `setting_invalid` for a `value` that is no duration in milliseconds.
fn millis(name: &str, key: &str, value: &Value) -> Result<u64, CallError> {
    value
        .as_u64()
        .ok_or_else(|| invalid(name, key, value, "is no duration in milliseconds"))
}

/// The Boolean `value` the Label `name` sets `key` to.
///
/// # Errors
///
/// `setting_invalid` for a `value` that is no Boolean.
fn boolean(name: &str, key: &str, value: &Value) -> Result<bool, CallError> {
    value
        .as_bool()
        .ok_or_else(|| invalid(name, key, value, "is no Boolean"))
}

/// The HTTP status codes the Label `name` sets `crawl.handle_statuses` to.
///
/// # Errors
///
/// `setting_invalid` for a `value` that is no list of HTTP status codes.
fn handle_statuses_of(name: &str, key: &str, value: &Value) -> Result<BTreeSet<u16>, CallError> {
    let Some(items) = value.as_array() else {
        return Err(invalid(name, key, value, "is no list of HTTP status codes"));
    };
    items
        .iter()
        .map(|item| {
            item.as_u64()
                .and_then(|code| u16::try_from(code).ok())
                .ok_or_else(|| {
                    invalid(
                        name,
                        key,
                        value,
                        &format!("holds {item}, which is no HTTP status code"),
                    )
                })
        })
        .collect()
}

/// The WHATWG Encoding label the Label `name` sets `fetch.encoding` to, as
/// given; `None` for `null`.
///
/// # Errors
///
/// `setting_invalid` for a value that is no Encoding label.
pub(crate) fn encoding(name: &str, value: &Value) -> Result<Option<String>, CallError> {
    match value {
        Value::Null => Ok(None),
        Value::String(label) if Encoding::for_label(label.as_bytes()).is_some() => {
            Ok(Some(label.clone()))
        }
        other => Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "The Label `{name}` sets `fetch.encoding` to {other}, which is no WHATWG Encoding label, such as `utf-8` or `shift_jis`."
            ),
            &SettingInvalidDetails {
                key: FETCH_ENCODING.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: format!("{other} is no WHATWG Encoding label"),
                limit: None,
                fix: None,
            },
        )),
    }
}

/// Every key of the nested settings `settings` under `prefix`, with its
/// value.
fn flatten(prefix: &str, settings: &Map<String, Value>, keys: &mut Vec<(String, Value)>) {
    for (name, value) in settings {
        let key = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        match value {
            // A Page check, a Revisit policy, Secret placeholders, HTTP
            // credentials, and `session.pool.sources` are each one setting's
            // value, read whole (so a non-array object on `session.pool.sources`
            // reaches `LabelPools::of` and fails with `setting_invalid`).
            Value::Object(nested)
                if key != SESSION_PAGE_CHECK.name
                    && key != REVISIT_POLICY.name
                    && key != SECRETS_PLACEHOLDERS.name
                    && key != SESSION_HTTP_CREDENTIALS.name
                    && key != SESSION_POOL_SOURCES.name =>
            {
                flatten(&key, nested, keys);
            }
            leaf => keys.push((key, leaf.clone())),
        }
    }
}

/// Validates `value` as a Label's `secrets.placeholders` table without ever
/// quoting a raw value in any error message (ADR 0092).
fn secret_placeholders_of(name: &str, value: &Value) -> Result<Value, CallError> {
    let invalid_placeholder = |reason: String| {
        CallError::new(
            &SETTING_INVALID,
            format!(
                "The Label `{name}` sets `{}` to an invalid binding: {reason}.",
                named::setting(SECRETS_PLACEHOLDERS.name)
            ),
            &SettingInvalidDetails {
                key: SECRETS_PLACEHOLDERS.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason,
                limit: None,
                fix: None,
            },
        )
    };
    let Some(table) = value.as_object() else {
        return Err(invalid_placeholder(
            "expected a table of placeholder bindings".to_owned(),
        ));
    };
    for (placeholder, binding) in table {
        BoundPlaceholder::read(binding)
            .map_err(|reason| invalid_placeholder(format!("`{placeholder}`: {reason}")))?;
    }
    Ok(value.clone())
}

/// Validates `value` as a Label's `session.http_credentials` list without ever
/// quoting a raw value in any error message (ADR 0092).
fn http_credentials_of(name: &str, value: &Value) -> Result<Value, CallError> {
    let invalid_credentials = |reason: String| {
        CallError::new(
            &SETTING_INVALID,
            format!(
                "The Label `{name}` sets `{}` to invalid HTTP credentials: {reason}.",
                named::setting(SESSION_HTTP_CREDENTIALS.name)
            ),
            &SettingInvalidDetails {
                key: SESSION_HTTP_CREDENTIALS.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason,
                limit: None,
                fix: None,
            },
        )
    };
    let Some(entries) = value.as_array() else {
        return Err(invalid_credentials(
            "expected a list of `{ username, password, domains }` entries with `password` a Secret reference"
                .to_owned(),
        ));
    };
    for (index, entry) in entries.iter().enumerate() {
        let Some(fields) = entry.as_object() else {
            return Err(invalid_credentials(format!(
                "entry {index} must be a `{{ username, password, domains }}` table"
            )));
        };
        if fields.get("username").is_some_and(|v| !v.is_string()) {
            return Err(invalid_credentials(format!(
                "entry {index}'s `username` must be a string"
            )));
        }
        if fields.get("password").is_some_and(|v| !v.is_string()) {
            return Err(invalid_credentials(format!(
                "entry {index}'s `password` must be a Secret reference string"
            )));
        }
        if fields.get("domains").is_some_and(|v| {
            v.as_array()
                .is_none_or(|domains| domains.iter().any(|domain| !domain.is_string()))
        }) {
            return Err(invalid_credentials(format!(
                "entry {index}'s `domains` must be a list of domain strings"
            )));
        }
    }
    (HTTP_CREDENTIALS_SHAPE.check)(value).map_err(invalid_credentials)?;
    let mut table = Map::new();
    table.insert(SESSION_HTTP_CREDENTIALS.name.to_owned(), value.clone());
    Values::read(SettingsLayer::Run, &table, Product::Foxhound).map_err(|error| match error {
        SettingsError::NotRegistrable {
            key,
            layer,
            domain,
            registrable,
        } => {
            let message = format!(
                "The Label `{name}` sets `{}` to invalid HTTP credentials: `{domain}` in `domains` is no registrable domain, whose is `{registrable}`.",
                named::setting(&key)
            );
            below_registrable(message, (&key, layer), &domain, &registrable)
        }
        SettingsError::Invalid { reason, .. } => invalid_credentials(reason),
        other => invalid_credentials(other.to_string()),
    })?;
    Ok(value.clone())
}

/// The Page check `value` the Label `name` sets, `None` for `null`.
fn page_check_of(name: &str, value: &Value) -> Result<Option<PageCheck>, CallError> {
    if value.is_null() {
        return Ok(None);
    }
    (goodfetch_protocol::settings::page_check::PAGE_CHECK_SHAPE.check)(value)
        .map_err(|reason| invalid(name, SESSION_PAGE_CHECK.name, value, &reason))?;
    serde_json::from_value::<PageCheck>(value.clone())
        .map(Some)
        .map_err(|error| invalid(name, SESSION_PAGE_CHECK.name, value, &error.to_string()))
}

/// The tier a crawl request takes, and who forced it, if anyone did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierChoice {
    /// The tier.
    pub tier: FetchTier,
    /// Who forced it with `fetch.tier`; `None` under `auto`.
    pub forced: Option<Forced>,
}

/// Who forced a tier with `fetch.tier` or `fetch.strict_http`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forced {
    /// The Label that set it, or `None` for the Run.
    pub label: Option<String>,
    /// Whether `fetch.strict_http` prohibited browser fallback (Spec #4754).
    pub strict_http: bool,
}

impl Forced {
    /// Who set it, as an error's message names it: "the Run" or "the
    /// Label `<label>`".
    fn setter(&self) -> String {
        self.label.as_ref().map_or_else(
            || "the Run".to_owned(),
            |label| format!("the Label `{label}`"),
        )
    }

    /// The setting key that forced the tier (`fetch.strict_http` or `fetch.tier`).
    const fn setting_key(&self) -> &'static str {
        if self.strict_http {
            FETCH_STRICT_HTTP.name
        } else {
            FETCH_TIER.name
        }
    }
}

/// What a call its page's tier cannot serve exactly leads to.
#[derive(Debug)]
pub(crate) enum Unserved {
    /// Under `auto`: the attempt ends and its request runs again in the
    /// browser; the call fails with this `attempt_ended`.
    Escalated(CallError),
    /// Under a forced tier: the call fails with this `browser_required`.
    Refused(CallError),
}

/// What `call`, an operation's name, that `choice`'s tier cannot serve
/// exactly leads to; `waits` when the call waits for content the
/// document lacks.
pub(crate) fn unserved(choice: &TierChoice, call: &str, waits: bool) -> Unserved {
    let tier = choice.tier.as_str();
    match &choice.forced {
        None => Unserved::Escalated(CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "`{call}` cannot be served exactly on the `{tier}` tier, so the attempt ended and its request runs again in the browser."
            ),
            &json!({ "reason": "escalated", "call": call, "tier": tier }),
        )),
        Some(forced) => {
            let set = forced.setter();
            let key = forced.setting_key();
            let lacks = if waits {
                ", or the page may simply lack what it waits for"
            } else {
                ""
            };
            let (message, fix) = if forced.strict_http {
                (
                    format!(
                        "`{call}` requires a browser and cannot be served on the `{tier}` tier while `fetch.strict_http` prohibits browser work: disable `fetch.strict_http` and set `fetch.tier` to `auto` or `browser`{lacks}."
                    ),
                    format!(
                        "`fetch.strict_http: false` with `fetch.tier: auto` or `fetch.tier: browser`{lacks}"
                    ),
                )
            } else {
                (
                    format!(
                        "`{call}` cannot be served exactly on the `{tier}` tier, which {set} forces with `fetch.tier`, so it does not escalate to the browser: set `fetch.tier` to `auto` or `browser`{lacks}."
                    ),
                    format!("`fetch.tier: auto` or `fetch.tier: browser`{lacks}"),
                )
            };
            Unserved::Refused(CallError::new(
                &BROWSER_REQUIRED,
                message,
                &BrowserRequiredDetails {
                    key: key.to_owned(),
                    tier: choice.tier.clone(),
                    label: forced.label.clone(),
                    call: call.to_owned(),
                    fix,
                },
            ))
        }
    }
}

/// `browser_required` for a crawl request whose method or body, `call`
/// names which, the `tier` that `forced` forced cannot send: Lightpanda
/// sends a bodiless `GET` alone (issue 2471).
pub(crate) fn unsendable(tier: FetchTier, forced: &Forced, call: &str) -> CallError {
    let name = tier.as_str();
    let set = forced.setter();
    CallError::new(
        &BROWSER_REQUIRED,
        format!(
            "The `{name}` tier sends a crawl request only as a `GET` with no body, so it cannot send this one's `{call}`, and {set} forces it with `fetch.tier`, so the request does not escalate to the browser: set `fetch.tier` to `auto` or `browser`."
        ),
        &BrowserRequiredDetails {
            key: FETCH_TIER.name.to_owned(),
            tier,
            label: forced.label.clone(),
            call: call.to_owned(),
            fix: "`fetch.tier: auto` or `fetch.tier: browser`".to_owned(),
        },
    )
}

/// What Provenance and `browser_required` name, in place of a call, as
/// the cause of a request's own document that only a guess could decode
/// (ADR 0119): the setting that reads it on a non-browser tier.
pub(crate) const ENCODING_CALL: &str = "fetch.encoding";

/// `browser_required` for the crawl request's own document at `url`,
/// which declares no encoding and is not UTF-8, on `tier`, which `forced`
/// forced: its fix names `fetch.encoding` and `fetch.tier` (G6).
pub(crate) fn undeclared(tier: FetchTier, forced: &Forced, url: &str) -> CallError {
    let name = tier.as_str();
    let set = forced.setter();
    let key = forced.setting_key();
    let (message, fix) = if forced.strict_http {
        (
            format!(
                "The document at {url} declares no encoding and is not UTF-8, so only a browser's guess could read it, and `fetch.strict_http` prohibits browser work on the `{name}` tier: set `fetch.encoding` to the document's encoding, or disable `fetch.strict_http`."
            ),
            "`fetch.encoding` set to the document's encoding, or `fetch.strict_http: false`"
                .to_owned(),
        )
    } else {
        (
            format!(
                "The document at {url} declares no encoding and is not UTF-8, so only the browser's guess could read it, and the `{name}` tier, which {set} forces with `fetch.tier`, never guesses: set `fetch.encoding` to the document's encoding, or `fetch.tier` to `auto` or `browser`."
            ),
            "`fetch.encoding` set to the document's encoding, or `fetch.tier: auto` or `fetch.tier: browser`".to_owned(),
        )
    };
    CallError::new(
        &BROWSER_REQUIRED,
        message,
        &BrowserRequiredDetails {
            key: key.to_owned(),
            tier,
            label: forced.label.clone(),
            call: ENCODING_CALL.to_owned(),
            fix,
        },
    )
}

fn kept_responses_of(
    label: &str,
    key: &str,
    value: &Value,
) -> Result<Vec<KeptResponseUrl>, CallError> {
    let Some(items) = value.as_array() else {
        return Err(invalid(label, key, value, "is no list of URL patterns"));
    };
    let mut patterns = Vec::with_capacity(items.len());
    for item in items {
        let parsed: KeptResponseUrl = serde_json::from_value(item.clone())
            .map_err(|_| invalid(label, key, value, "is no list of URL patterns"))?;
        patterns.push(parsed);
    }
    // Validate that every pattern compiles when the crawl starts.
    let _ = crate::kept_responses::KeptResponsesConfig::compile(&patterns, 0)?;
    Ok(patterns)
}

fn count(label: &str, key: &str, value: &Value) -> Result<u64, CallError> {
    value
        .as_u64()
        .ok_or_else(|| invalid(label, key, value, "is no whole number from 0"))
}

fn extractor_of(label: &str, key: &str, value: &Value) -> Result<BuiltIn, CallError> {
    value.as_str().and_then(BuiltIn::named).ok_or_else(|| {
        invalid(
            label,
            key,
            value,
            &format!("is none of {}", CONTENT_EXTRACTORS.join(", ")),
        )
    })
}

#[cfg(test)]
mod tests;
