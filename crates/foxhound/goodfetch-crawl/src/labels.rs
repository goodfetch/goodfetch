//! The Labels a crawl declares (ADR 0093), kept in its run file as its
//! latest start declared them, the start that began the Run or one under
//! its ID that resumed it, so a resumed crawl takes each Label's settings
//! as declared: its `fetch.tier`, `fetch.encoding` and
//! `session.page_check`, and the Session pool its `session.source` gives
//! it. Which requests keep
//! their URLs' fragments, by the Run's `crawl.keep_url_fragment` and each
//! Label's own, is kept beside them, so it is fixed for the Run's life
//! (ADRs 0102 and 0120).
//!
//! A request whose pool holds a login, from a `session.source` or a
//! Label's own `login`, sends its HTTP from its Session's browser whatever
//! `fetch.http_from` says, so the login is never shown under a second
//! client; an explicit `transport` where such a pool's Sessions open is
//! refused at the start with `setting_locked` (ADR 0083, #2418).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_engine::run_key::{KeyError, Sealed};
use goodfetch_engine::run_state::{RunStateTables, SecretColumn};
use goodfetch_engine::runs::{FixedSettingChanged, InitialSeal, RunKeyError, RunKeys};
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{
    Choosing, ContentTypes, HttpFrom, KeptResponsesConfig, LabelSettings, PooledSourceOrigin,
    RunTier,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::continuous::{
    LastmodHint, RevisitChangeCheck, RevisitOnUnchanged, RevisitPolicy,
};
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::fetch::{FETCH_HTTP_FROM, KeptResponseUrl};
use goodfetch_protocol::foxhound::frontier::{CRAWL_KEEP_URL_FRAGMENT, CRAWL_TRAP_LINKS_AVOID};
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    RunOrigin, SESSION_SOURCE, SETTING_LOCKED, SettingLimit, SettingLockedDetails, SettingsLayer,
};
use goodfetch_session_pool::{LabelPools, PoolKey};
use rusqlite::{Connection, params};

/// Per-attempt Label overrides resolved for a fetch-tier hand-over.
pub(crate) struct HandOverSettings {
    pub(crate) page_check: Option<PageCheck>,
    pub(crate) extractor: Option<goodfetch_extractor::BuiltIn>,
    pub(crate) encoding: Option<&'static goodfetch_frontier::Encoding>,
    pub(crate) content_types: ContentTypes,
    pub(crate) label_settings: goodfetch_engine::settings::Values,
}

/// What a crawl's declared Labels set: each one's tier, encoding and Page
/// check, which have a Session pool of their own, and which requests keep
/// their URLs' fragments; and whether the Run's pool holds a login.
#[derive(Clone, Debug, Default)]
pub(crate) struct Declared {
    settings: LabelSettings,
    pools: LabelPools,
    fragments: Fragments,
    /// The Run's `session.source`, its value and the layer that set it,
    /// when the Run's pool opens its Sessions from one.
    run_login: Option<SettingLimit>,
    /// Who supplied the Run's `session.pool.sources`, when non-empty.
    run_pool_sources_origin: Option<PooledSourceOrigin>,
    /// Validated `crawl.feed_dataset` and `crawl.feed_node_selector` targets.
    feed_staging: crate::feed_staging::FeedStagingConfig,
}

impl Declared {
    /// What `labels` set, with `fragments`, under the Run's `settings`.
    ///
    /// # Errors
    ///
    /// Those of [`LabelSettings::of`], [`LabelPools::of`], and feed staging
    /// setting validation.
    pub(crate) fn of(
        labels: &BTreeMap<String, LabelDeclaration>,
        fragments: Fragments,
        settings: &Resolved,
    ) -> Result<Self, CallError> {
        let (run_sources, run_pool_sources_origin) = run_pool_sources(settings);
        let feed_staging = crate::feed_staging::FeedStagingConfig::of(labels, settings)?;
        Ok(Self {
            settings: LabelSettings::of(labels)?,
            pools: LabelPools::of(labels)?.with_run_sources(run_sources),
            fragments,
            run_login: run_login(settings),
            run_pool_sources_origin,
            feed_staging,
        })
    }

    /// No Label, under the Run's `settings`: what a resumed crawl whose
    /// Labels no longer read takes, its requests on the Run's pool.
    pub(crate) fn none(settings: &Resolved) -> Self {
        let (run_sources, run_pool_sources_origin) = run_pool_sources(settings);
        let feed_staging = crate::feed_staging::FeedStagingConfig::of(&BTreeMap::new(), settings)
            .unwrap_or_default();
        Self {
            pools: LabelPools::default().with_run_sources(run_sources),
            run_login: run_login(settings),
            run_pool_sources_origin,
            feed_staging,
            ..Self::default()
        }
    }

    /// The resolved feed staging target for `label`, if any.
    pub(crate) fn feed_staging(
        &self,
        label: &str,
    ) -> Option<&crate::feed_staging::FeedStagingTarget> {
        self.feed_staging.target_for(label)
    }

    /// Ensures every Dataset referenced by `crawl.feed_dataset` at the Run or
    /// any Label exists in `datasets`.
    ///
    /// # Errors
    ///
    /// `dataset_unknown` when a configured `crawl.feed_dataset` is not declared.
    pub(crate) fn validate_feed_datasets(
        &self,
        datasets: &goodfetch_dataset::Datasets,
    ) -> Result<(), CallError> {
        self.feed_staging.validate_datasets(datasets)
    }

    /// Who supplied the Run's `session.pool.sources`, when non-empty.
    pub(crate) fn run_pool_sources_origin(&self) -> Option<PooledSourceOrigin> {
        self.run_pool_sources_origin
    }

    /// The setting that gives the Sessions of a request of `label` a login,
    /// from its pool: `None` when they hold none.
    pub(crate) fn login(&self, label: &str) -> Option<&SettingLimit> {
        match self.pools.pool(label) {
            PoolKey::Run => self.run_login.as_ref(),
            pool @ PoolKey::Label(_) => self.pools.login(&pool),
        }
    }

    /// Whether the pool `key` holds a login (from `session.source`,
    /// `session.pool.sources`, or a Label's `login` step).
    pub(crate) fn pool_holds_login(&self, key: &PoolKey) -> bool {
        match key {
            PoolKey::Run => self.run_login.is_some(),
            PoolKey::Label(_) => self.pools.login(key).is_some(),
        }
    }

    /// Pools whose browser Sessions are exempt from rotation, retirement, and
    /// proxy-tier escalation (ADR 0056: a Profile directory used in place or a
    /// Borrowed browser).
    pub(crate) fn exempt_pools(&self, settings: &Resolved) -> std::collections::BTreeSet<PoolKey> {
        let run_source = settings.effective(&SESSION_SOURCE).and_then(|effective| {
            serde_json::from_value::<Option<SessionSource>>(effective.value.clone())
                .ok()
                .flatten()
        });
        self.pools.exempt_pools(run_source.as_ref())
    }

    /// Where the HTTP of a request of `label` leaves from where the engine
    /// chooses its tier: from the browser when its pool holds a login,
    /// else as its Label's `fetch.http_from`, else `run`, the Run's, says.
    pub(crate) fn http_from(&self, label: &str, run: HttpFrom) -> HttpFrom {
        if self.login(label).is_some() {
            HttpFrom::Browser
        } else {
            self.settings.http_from(label, run)
        }
    }

    /// `setting_locked` when `fetch.http_from: transport` is set where the
    /// Sessions of a pool that holds a login open: by the Run, at its own
    /// layer, on the Run's pool, or by a Label on its pool. A value the
    /// Run's pool's Sessions inherit from configuration, or a Label's own
    /// pool from the Run, yields, and its HTTP leaves from the browser
    /// (ADR 0083).
    ///
    /// # Errors
    ///
    /// `setting_locked`, naming `fetch.http_from` and the setting that
    /// gives the pool its login.
    pub(crate) fn sends_from_login_pools(&self, settings: &Resolved) -> Result<(), CallError> {
        let runs = settings
            .effective(&FETCH_HTTP_FROM)
            .filter(|effective| effective.layer == SettingsLayer::Run)
            .and_then(|effective| effective.value.as_str().and_then(HttpFrom::named));
        if runs == Some(HttpFrom::Transport)
            && let Some(login) = &self.run_login
        {
            return Err(locked(login, "the Run"));
        }
        for (label, http_from) in self.settings.own_http_from() {
            if http_from == HttpFrom::Transport
                && let Some(login) = self.login(label)
            {
                return Err(locked(login, &format!("the Label `{label}`")));
            }
        }
        Ok(())
    }

    /// Whether a request of `label` keeps its URL's fragment.
    pub(crate) fn keeps_fragment(&self, label: &str) -> bool {
        self.fragments.keeps(label)
    }

    /// The Session pool key for requests of `label`.
    pub(crate) fn pool(&self, label: &str) -> PoolKey {
        self.pools.pool(label)
    }

    /// The `session.source` configured for `pool` at `source_ordinal`, if it is a
    /// Label's own pool or uses `session.pool.sources`.
    #[expect(
        clippy::option_option,
        reason = "mirrors LabelPools::source_at: None for the Run pool without pool sources, Some(source) otherwise"
    )]
    pub(crate) fn pool_source_at(
        &self,
        pool: &PoolKey,
        source_ordinal: Option<u64>,
    ) -> Option<Option<SessionSource>> {
        self.pools.source_at(pool, source_ordinal)
    }

    /// Trap-link avoidance resolved across the Run and its declared Labels.
    pub(crate) fn trap_links_avoidance(&self, resolved: &Resolved) -> TrapLinksAvoidance {
        TrapLinksAvoidance::of(resolved, &self.settings)
    }

    /// Hook timeout overrides declared per Label.
    pub(crate) fn hook_timeouts(&self) -> impl Iterator<Item = (&str, u64)> {
        self.settings.hook_timeouts()
    }

    /// Compiles the Run's and per-Label kept-responses matchers.
    pub(crate) fn compile_kept_responses(
        &self,
        run_urls: &[KeptResponseUrl],
        run_max_size: u64,
    ) -> Result<(KeptResponsesConfig, BTreeMap<String, KeptResponsesConfig>), CallError> {
        self.settings.compile_kept_responses(run_urls, run_max_size)
    }

    /// How the tier of a request of `label` is chosen under the Run's `run` tier.
    pub(crate) fn choose(&self, label: &str, run: RunTier) -> Choosing {
        self.settings.choose(label, run)
    }

    /// Per-Label `session.page_check` declarations.
    pub(crate) fn page_checks(&self) -> impl Iterator<Item = (&str, &PageCheck)> {
        self.settings.page_checks()
    }

    /// The `session.page_check` declared on `label`, if any.
    pub(crate) fn page_check(&self, label: &str) -> Option<&PageCheck> {
        self.settings.page_check(label)
    }

    /// Resolves `label`'s `handle_statuses`, falling back to `run_handled`.
    pub(crate) fn handle_statuses(
        &self,
        label: &str,
        run_handled: &std::collections::BTreeSet<u16>,
    ) -> std::collections::BTreeSet<u16> {
        self.settings.handle_statuses(label, run_handled)
    }

    /// Resolves `label`'s `page_check`, `extractor`, `encoding`,
    /// `content_types`, and `label_settings` for a fetch-tier hand-over.
    pub(crate) fn hand_over_settings(
        &self,
        label: &str,
        run_encoding: Option<&str>,
        run_content_types: &ContentTypes,
    ) -> HandOverSettings {
        HandOverSettings {
            page_check: self.settings.page_check(label).cloned(),
            extractor: self.settings.extractor(label),
            encoding: self.settings.encoding(label, run_encoding),
            content_types: self.settings.content_types(label, run_content_types),
            label_settings: self.settings.session_values(label),
        }
    }

    /// Whether `label` overrides `crawl.retry.handler_failed`.
    pub(crate) fn retries_handler_failed(&self, label: &str) -> Option<bool> {
        self.settings.retries_handler_failed(label)
    }

    /// Per-Label `revisit.change_check` overrides.
    pub(crate) fn revisit_change_checks(&self) -> impl Iterator<Item = (&str, RevisitChangeCheck)> {
        self.settings.revisit_change_checks()
    }

    /// The `revisit.change_check` for `label`, falling back to `run`.
    pub(crate) fn revisit_change_check(
        &self,
        label: &str,
        run: RevisitChangeCheck,
    ) -> RevisitChangeCheck {
        self.settings.revisit_change_check(label, run)
    }

    /// The `revisit.on_unchanged` for `label`, falling back to `run`.
    pub(crate) fn revisit_on_unchanged(
        &self,
        label: &str,
        run: RevisitOnUnchanged,
    ) -> RevisitOnUnchanged {
        self.settings.revisit_on_unchanged(label, run)
    }

    /// The `revisit.gone_after` for `label`, falling back to `run`.
    pub(crate) fn revisit_gone_after(&self, label: &str, run: u32) -> u32 {
        self.settings.revisit_gone_after(label, run)
    }

    /// The `revisit.site_hints` flags for `label`, falling back to `run`.
    pub(crate) fn revisit_site_hints(
        &self,
        label: &str,
        run: (bool, bool, bool),
    ) -> (bool, bool, bool) {
        let hints = self.settings.revisit_site_hints(
            label,
            goodfetch_fetch_tier::RevisitSiteHints {
                cache_control: run.0,
                expires: run.1,
                retry_after: run.2,
            },
        );
        (hints.cache_control, hints.expires, hints.retry_after)
    }

    /// Whether `label` uses sitemap `changefreq` hints on revisit.
    pub(crate) fn revisit_site_hints_changefreq(&self, label: &str, run: bool) -> bool {
        self.settings.revisit_site_hints_changefreq(label, run)
    }

    /// Whether `label` uses sitemap `priority` hints on revisit.
    pub(crate) fn revisit_site_hints_priority(&self, label: &str, run: bool) -> bool {
        self.settings.revisit_site_hints_priority(label, run)
    }

    /// The `revisit.site_hints.lastmod` hint mode for `label`, falling back to `run`.
    pub(crate) fn revisit_site_hints_lastmod(&self, label: &str, run: LastmodHint) -> LastmodHint {
        self.settings.revisit_site_hints_lastmod(label, run)
    }

    /// The revisit backoff policy for `label`, falling back to `run`.
    pub(crate) fn revisit_policy<'a>(
        &'a self,
        label: &str,
        run: &'a RevisitPolicy,
    ) -> &'a RevisitPolicy {
        self.settings.revisit_policy(label, run)
    }

    /// The `revisit.on_error` interval in milliseconds for `label`, falling back to `run`.
    pub(crate) fn revisit_on_error(&self, label: &str, run: u64) -> u64 {
        self.settings.revisit_on_error(label, run)
    }
}

/// The Run's `session.pool.sources` or `session.source` under `settings`, when
/// it gives the Run's pool a login. Redacts raw `cookie_header` values before
/// placing them in [`SettingLimit`] error details (ADRs 0056 and 0092).
fn run_login(settings: &Resolved) -> Option<SettingLimit> {
    if let Some(effective) = settings
        .effective(&SESSION_POOL_SOURCES)
        .filter(|effective| {
            effective
                .value
                .as_array()
                .is_some_and(|items| !items.is_empty())
        })
    {
        let value = match &effective.value {
            serde_json::Value::Array(items) => serde_json::Value::Array(
                items.iter().map(SessionSource::redact_json_value).collect(),
            ),
            other => SessionSource::redact_json_value(other),
        };
        return Some(SettingLimit {
            key: SESSION_POOL_SOURCES.name.to_owned(),
            value,
            layer: effective.layer,
            origin: effective.origin,
        });
    }
    settings
        .effective(&SESSION_SOURCE)
        .filter(|effective| !effective.value.is_null())
        .map(|effective| SettingLimit {
            key: SESSION_SOURCE.name.to_owned(),
            value: SessionSource::redact_json_value(&effective.value),
            layer: effective.layer,
            origin: effective.origin,
        })
}

/// The Run's resolved `session.pool.sources` list and who supplied it, empty
/// when unset or `null`.
fn run_pool_sources(settings: &Resolved) -> (Vec<SessionSource>, Option<PooledSourceOrigin>) {
    let Some(effective) = settings.effective(&SESSION_POOL_SOURCES) else {
        return (Vec::new(), None);
    };
    let sources = serde_json::from_value::<Option<Vec<SessionSource>>>(effective.value.clone())
        .ok()
        .flatten()
        .unwrap_or_default();
    let origin = (!sources.is_empty()).then_some(PooledSourceOrigin {
        layer: effective.layer,
        for_model: effective.for_model,
    });
    (sources, origin)
}

/// `setting_locked` for `fetch.http_from: transport`, set by `by`, on a
/// pool whose Sessions `login` gives a login.
fn locked(login: &SettingLimit, by: &str) -> CallError {
    let key = FETCH_HTTP_FROM.name;
    let limit = &login.key;
    CallError::new(
        &SETTING_LOCKED,
        format!(
            "{by} sets `{key}: transport` on a pool whose Sessions hold a login from `{limit}`: their HTTP leaves from the browser, so the login is never shown under a second client. Set `{key}` to `browser` or `learned` there, or give that pool no `{limit}`."
        ),
        &SettingLockedDetails {
            key: key.to_owned(),
            layer: SettingsLayer::Run,
            limit: login.clone(),
            fix: format!("`{key}: browser` or `learned` on that pool, or no `{limit}`"),
        },
    )
}

/// Which crawl requests keep their URLs' fragments in their keys (ADR
/// 0120): those of each Label that sets `crawl.keep_url_fragment`, as it
/// sets it, and every other's as the Run sets it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fragments {
    run: bool,
    labels: BTreeMap<String, bool>,
}

/// How the run file names the Run's own row of [`Fragments`]; a Label's
/// is its name after [`LABEL`].
const RUN: &str = "run";

/// What starts a Label's row of [`Fragments`] in the run file.
const LABEL: &str = "label:";

impl Fragments {
    /// What the Run's `settings` and its Labels' `labels` set.
    pub(crate) fn of(settings: &Resolved, labels: &LabelSettings) -> Self {
        Self {
            run: settings
                .effective(&CRAWL_KEEP_URL_FRAGMENT)
                .is_some_and(|effective| effective.value == serde_json::Value::Bool(true)),
            labels: labels
                .fragments()
                .map(|(label, keeps)| (label.to_owned(), keeps))
                .collect(),
        }
    }

    /// Whether a request of `label` keeps its URL's fragment.
    pub(crate) fn keeps(&self, label: &str) -> bool {
        self.labels.get(label).copied().unwrap_or(self.run)
    }

    /// Records these in the run file, as the crawl's start sets them.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be written.
    pub(crate) fn record(&self, connection: &Connection) -> rusqlite::Result<()> {
        let mut insert = connection.prepare_cached(
            "INSERT OR REPLACE INTO url_fragments (scope, keeps) VALUES (?1, ?2)",
        )?;
        insert.execute(params![RUN, self.run])?;
        for (label, keeps) in &self.labels {
            insert.execute(params![format!("{LABEL}{label}"), keeps])?;
        }
        Ok(())
    }

    /// What [`record`](Self::record) kept; nothing kept keeps no fragment.
    ///
    /// # Errors
    ///
    /// The run file's, when the rows cannot be read.
    pub(crate) fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let mut select = connection.prepare_cached("SELECT scope, keeps FROM url_fragments")?;
        let rows = select.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?;
        let mut fragments = Self::default();
        for row in rows {
            let (scope, keeps) = row?;
            if scope == RUN {
                fragments.run = keeps;
            } else if let Some(label) = scope.strip_prefix(LABEL) {
                fragments.labels.insert(label.to_owned(), keeps);
            }
        }
        Ok(fragments)
    }

    /// `setting_not_applicable` when a start under the Run `run_id`'s ID
    /// sets `self` while the Run began with `began`: the setting is fixed
    /// for the Run's life, since the keys of the requests it admitted would
    /// no longer match new ones (ADRs 0102 and 0120).
    pub(crate) fn unchanged(&self, began: &Self, run_id: &RunId) -> Result<(), CallError> {
        if self == began {
            return Ok(());
        }
        Err(FixedSettingChanged {
            run_id: run_id.clone(),
            key: CRAWL_KEEP_URL_FRAGMENT.name,
            layer: SettingsLayer::Run,
        }
        .into())
    }
}

/// Whether each crawl request avoids trap links (`crawl.trap_links.avoid`,
/// ADRs 0023 and 0035): those of each Label that sets it, as it sets it,
/// and every other's as the Run sets it (on by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrapLinksAvoidance {
    run: bool,
    labels: BTreeMap<String, bool>,
}

impl Default for TrapLinksAvoidance {
    fn default() -> Self {
        Self {
            run: true,
            labels: BTreeMap::new(),
        }
    }
}

impl TrapLinksAvoidance {
    /// What the Run's `settings` and its Labels' `labels` set.
    pub(crate) fn of(settings: &Resolved, labels: &LabelSettings) -> Self {
        Self {
            run: settings.get(&CRAWL_TRAP_LINKS_AVOID),
            labels: labels
                .avoid_trap_links()
                .map(|(label, avoids)| (label.to_owned(), avoids))
                .collect(),
        }
    }

    /// Whether links enqueued to `label` avoid trap links.
    pub(crate) fn avoids(&self, label: &str) -> bool {
        self.labels.get(label).copied().unwrap_or(self.run)
    }

    /// Whether at least one declared Label switches trap-link avoidance off.
    pub(crate) fn any_label_off(&self) -> bool {
        self.labels.values().any(|avoids| !*avoids)
    }

    /// Whether trap-link avoidance is off for the Run or for any declared
    /// Label.
    pub(crate) fn any_off(&self) -> bool {
        !self.run || self.any_label_off()
    }
}

/// Placeholder substituted for sensitive fields (`cookie_header.header`,
/// `cdp_url.url`) in the plaintext `labels.declaration` and
/// `code_free_declaration.declaration` SQLite columns (ADRs 0015, 0056, 0092).
const REDACTED_SECRET: &str = "[REDACTED]";

/// A declared Label's full JSON declaration sealed under the Run's data key
/// whenever it carries a sensitive `session.source` or `session.pool.sources`
/// entry (`cookie_header` or `cdp_url`, ADRs 0015 and 0056; #1615).
const SEALED_LABEL_DECLARATION: SecretColumn = SecretColumn {
    table: "labels",
    column: "sealed_declaration",
};

/// The table that keeps a crawl's declared Labels in every run file.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl-labels",
    statements: &[
        "CREATE TABLE IF NOT EXISTS labels (
            name TEXT NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL,
            sealed_declaration BLOB
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS url_fragments (
            scope TEXT NOT NULL PRIMARY KEY,
            keeps INTEGER NOT NULL
        ) STRICT",
    ],
};

/// Redacts sensitive fields (`cookie_header.header` and `cdp_url.url`) in a
/// single `session.source` JSON value, returning `true` if the value carried
/// sensitive source fields that must be sealed under `RunKeys`.
fn redact_persisted_source_value(value: &mut serde_json::Value) -> bool {
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    match object.get("kind").and_then(serde_json::Value::as_str) {
        Some("cookie_header") => {
            if object.contains_key("header") {
                object.insert(
                    "header".to_owned(),
                    serde_json::Value::String(REDACTED_SECRET.to_owned()),
                );
            }
            true
        }
        Some("cdp_url") => {
            if object.contains_key("url") {
                object.insert(
                    "url".to_owned(),
                    serde_json::Value::String(REDACTED_SECRET.to_owned()),
                );
            }
            true
        }
        Some("state_file")
            if object
                .get("upload")
                .is_some_and(serde_json::Value::is_string) =>
        {
            object.insert(
                "upload".to_owned(),
                serde_json::Value::String(REDACTED_SECRET.to_owned()),
            );
            true
        }
        _ => false,
    }
}

/// Redacts sensitive entries in a `session.pool.sources` JSON array value,
/// returning `true` if any entry carried sensitive source fields.
fn redact_persisted_source_list(value: &mut serde_json::Value) -> bool {
    let Some(items) = value.as_array_mut() else {
        return redact_persisted_source_value(value);
    };
    let mut sensitive = false;
    for item in items {
        if redact_persisted_source_value(item) {
            sensitive = true;
        }
    }
    sensitive
}

/// Redacts sensitive `session.source` and `session.pool.sources` fields in a
/// nested or dotted settings JSON map, returning `true` if any sensitive
/// source was found (ADRs 0015 and 0056; #1615).
pub(crate) fn redact_settings_map(
    settings: &mut serde_json::Map<String, serde_json::Value>,
) -> bool {
    let mut sensitive = false;
    sensitive |= settings
        .get_mut("session.source")
        .is_some_and(redact_persisted_source_value);
    sensitive |= settings
        .get_mut("session.pool.sources")
        .is_some_and(redact_persisted_source_list);
    sensitive |= settings
        .get_mut("session.pool")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|pool| pool.get_mut("sources"))
        .is_some_and(redact_persisted_source_list);
    if let Some(session) = settings
        .get_mut("session")
        .and_then(serde_json::Value::as_object_mut)
    {
        sensitive |= session
            .get_mut("source")
            .is_some_and(redact_persisted_source_value);
        sensitive |= session
            .get_mut("pool.sources")
            .is_some_and(redact_persisted_source_list);
        sensitive |= session
            .get_mut("pool")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|pool| pool.get_mut("sources"))
            .is_some_and(redact_persisted_source_list);
    }
    sensitive
}

/// Returns a redacted copy of `declaration` and whether it carries sensitive
/// source fields that must be sealed in `labels.sealed_declaration`.
fn redact_label_declaration(declaration: &LabelDeclaration) -> (LabelDeclaration, bool) {
    let mut redacted = declaration.clone();
    let sensitive = redact_settings_map(&mut redacted.settings);
    (redacted, sensitive)
}

/// Seals sensitive declared Labels (`cookie_header` / `cdp_url`) under `keys`.
///
/// # Errors
///
/// As [`RunKeys::seal`].
pub(crate) async fn seal_map(
    keys: &RunKeys,
    labels: &BTreeMap<String, LabelDeclaration>,
) -> Result<BTreeMap<String, Sealed>, RunKeyError> {
    let mut sealed = BTreeMap::new();
    for (name, declaration) in labels {
        if !redact_label_declaration(declaration).1 {
            continue;
        }
        let bytes = serde_json::to_vec(declaration)
            .expect("invariant: a Label's declaration encodes as JSON");
        sealed.insert(
            name.clone(),
            keys.seal(&SEALED_LABEL_DECLARATION, name, &bytes).await?,
        );
    }
    Ok(sealed)
}

/// Whether any declared Label carries a sensitive `session.source` or
/// `session.pool.sources` entry (`cookie_header` or `cdp_url`).
pub(crate) fn has_sensitive(labels: &BTreeMap<String, LabelDeclaration>) -> bool {
    labels
        .values()
        .any(|declaration| redact_label_declaration(declaration).1)
}

/// Seals sensitive declared Labels synchronously inside `Opening::begin` so
/// `runs`, `run_key`, and `labels` commit in one atomic transaction (ADR 0015).
///
/// # Errors
///
/// As [`InitialSeal::seal`].
pub(crate) fn seal_map_initial(
    sealer: &InitialSeal<'_>,
    labels: &BTreeMap<String, LabelDeclaration>,
) -> Result<BTreeMap<String, Sealed>, KeyError> {
    let mut ciphertexts = BTreeMap::new();
    for (name, declaration) in labels {
        if !redact_label_declaration(declaration).1 {
            continue;
        }
        let bytes = serde_json::to_vec(declaration)
            .expect("invariant: a Label's declaration encodes as JSON");
        ciphertexts.insert(
            name.clone(),
            sealer.seal(&SEALED_LABEL_DECLARATION, name, &bytes)?,
        );
    }
    Ok(ciphertexts)
}

/// Records `labels`, the Labels the crawl's start declares, redacting any
/// sensitive `session.source` / `session.pool.sources` fields in plaintext
/// `labels.declaration` so raw secrets never touch SQLite or its WAL
/// (ADR 0015; #1615).
///
/// # Errors
///
/// The run file's, when the rows cannot be written.
pub(crate) fn record_with_sealed(
    connection: &Connection,
    labels: &BTreeMap<String, LabelDeclaration>,
    sealed: &BTreeMap<String, Sealed>,
) -> rusqlite::Result<()> {
    let mut insert = connection.prepare_cached(
        "INSERT OR REPLACE INTO labels (name, declaration, sealed_declaration) VALUES (?1, ?2, ?3)",
    )?;
    for (name, declaration) in labels {
        let (redacted, _) = redact_label_declaration(declaration);
        let declaration = serde_json::to_string(&redacted)
            .expect("invariant: a Label's declaration encodes as JSON");
        let ciphertext = sealed.get(name);
        insert.execute(params![name, declaration, ciphertext])?;
    }
    Ok(())
}

/// Records `labels`, the Labels a start under the ID of a Run declares as
/// the Run resumes, in place of those recorded before, alongside any
/// pre-sealed sensitive declarations from [`seal_map`], so each works under
/// its latest declaration, here and in an engine that reopens the Run
/// (#2825, #1615).
///
/// # Errors
///
/// The run file's, when the rows cannot be written.
pub(crate) fn record_again_with_sealed(
    connection: &Connection,
    labels: &BTreeMap<String, LabelDeclaration>,
    sealed: &BTreeMap<String, Sealed>,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM labels")?
        .execute([])?;
    record_with_sealed(connection, labels, sealed)
}

/// Reads persisted Labels for synchronous pre-key `reopen_check` (tier,
/// fragments, source kinds) while failing closed if any sensitive Label row
/// lacks its `sealed_declaration` (ADR 0015; #1615).
///
/// # Errors
///
/// The run file's, when the rows cannot be read.
pub(crate) fn read_for_reopen(
    connection: &Connection,
) -> rusqlite::Result<Result<BTreeMap<String, LabelDeclaration>, String>> {
    let mut labels = BTreeMap::new();
    for (name, declaration, sealed) in read_raw(connection)? {
        match serde_json::from_str::<LabelDeclaration>(&declaration) {
            Ok(decoded) => {
                if sealed.is_none() && redact_label_declaration(&decoded).1 {
                    return Ok(Err(format!(
                        "Label `{name}` carries a redacted sensitive session source without a sealed declaration"
                    )));
                }
                labels.insert(name, decoded);
            }
            Err(error) => {
                tracing::warn!(%error, label = %name, "a declared Label in the run file no longer reads");
            }
        }
    }
    Ok(Ok(labels))
}

/// Raw persisted Label rows `(name, redacted_json, sealed_declaration)` read
/// inside a SQLite transaction so [`open_raw`] can unseal sensitive entries
/// asynchronously under `RunKeys` (ADR 0015; #1615).
///
/// # Errors
///
/// The run file's, when the rows cannot be read.
pub(crate) fn read_raw(
    connection: &Connection,
) -> rusqlite::Result<Vec<(String, String, Option<Sealed>)>> {
    let mut select = connection
        .prepare_cached("SELECT name, declaration, sealed_declaration FROM labels ORDER BY name")?;
    let rows = select.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<Sealed>>(2)?,
        ))
    })?;
    rows.collect()
}

/// Decodes raw persisted Label rows from [`read_raw`], opening any sealed
/// sensitive declarations under `keys` so `run.resume`, replacement pool
/// Sessions, and lost-login recovery Step 2 (`reimport`) receive the real
/// `cookie_header` / `cdp_url` source without storing plaintext in SQLite.
/// Fails closed if a sealed declaration cannot be opened or decoded.
///
/// # Errors
///
/// Returns an error string if a sealed Label declaration fails to open or
/// decode under `keys`.
pub(crate) async fn open_raw(
    rows: Vec<(String, String, Option<Sealed>)>,
    keys: &RunKeys,
) -> Result<BTreeMap<String, LabelDeclaration>, String> {
    let mut labels = BTreeMap::new();
    for (name, declaration, sealed) in rows {
        if let Some(ciphertext) = sealed {
            let plaintext = keys
                .open(&SEALED_LABEL_DECLARATION, &name, &ciphertext)
                .await
                .map_err(|error| {
                    format!("sealed Label `{name}` declaration could not be opened: {error}")
                })?;
            let decoded: LabelDeclaration =
                serde_json::from_slice(&plaintext).map_err(|error| {
                    format!("sealed Label `{name}` declaration could not be decoded: {error}")
                })?;
            labels.insert(name, decoded);
            continue;
        }
        match serde_json::from_str::<LabelDeclaration>(&declaration) {
            Ok(decoded) => {
                if redact_label_declaration(&decoded).1 {
                    return Err(format!(
                        "Label `{name}` carries a redacted sensitive session source without a sealed declaration"
                    ));
                }
                labels.insert(name, decoded);
            }
            Err(error) => {
                tracing::warn!(%error, label = %name, "a declared Label in the run file no longer reads");
            }
        }
    }
    Ok(labels)
}

/// Validates each declared Label's session-scoped settings (`secrets.placeholders`,
/// `session.http_credentials`, `session.source`, `session.pool.sources`) beneath
/// the Run's resolved settings and returns the validated Label names and
/// per-Label resolved views.
///
/// # Errors
///
/// Maps any settings read, lock, or model-authority failure through
/// [`settings_error`].
pub(crate) fn check_label_session_settings(
    settings: &RunSettings,
    label_settings: &LabelSettings,
    label_pools: &LabelPools,
    context: &CallContext,
) -> Result<(Vec<String>, Vec<Resolved>), CallError> {
    let session_map: BTreeMap<&str, goodfetch_engine::settings::Values> =
        label_settings.labels_with_session_values().collect();
    let source_map: BTreeMap<&str, goodfetch_session_pool::OwnSourceEntry<'_>> = label_pools
        .own_source_entries()
        .map(|entry| (entry.label, entry))
        .collect();
    let label_union: BTreeSet<&str> = session_map
        .keys()
        .copied()
        .chain(source_map.keys().copied())
        .collect();
    let mut names = Vec::with_capacity(label_union.len());
    let mut resolved = Vec::with_capacity(label_union.len());
    for name in label_union {
        let mut table = serde_json::Map::new();
        if let Some(session_values) = session_map.get(name) {
            for (key, value) in session_values.applied() {
                table.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(entry) = source_map.get(name) {
            if entry.source_set {
                let value = match entry.source {
                    Some(source) => serde_json::to_value(source)
                        .expect("invariant: Label SessionSource serializes to JSON"),
                    None => serde_json::Value::Null,
                };
                table.insert(SESSION_SOURCE.name.to_owned(), value);
            }
            if entry.sources_set {
                let value = if entry.sources.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::to_value(entry.sources)
                        .expect("invariant: Label session.pool.sources serializes to JSON")
                };
                table.insert(SESSION_POOL_SOURCES.name.to_owned(), value);
            }
        }
        let own =
            goodfetch_engine::settings::Values::read(SettingsLayer::Run, &table, Product::Foxhound)
                .map_err(|error| settings_error(&error, context))?
                .from_origin(RunOrigin::Settings);
        let own = if context.acts_for_model() {
            own.from_model()
        } else {
            own
        };
        let label_view = settings
            .resolved()
            .beneath(&own)
            .map_err(|error| settings_error(&error, context))?;
        names.push(name.to_owned());
        resolved.push(label_view);
    }
    Ok((names, resolved))
}

#[cfg(test)]
mod tests;
