//! SQLite `page_sessions` row storage and sealed `source`/`state` encoding and
//! decoding for open, dynamic updates, and `run.resume` (ADRs 0048, 0056,
//! 0092, 0102; #4784, #4785, #5212).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::run_key::Sealed;
use goodfetch_engine::runs::RunKeyError;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::Values;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::session::SessionRecoveryReport;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer};
use serde_json::{Map, Value, json};

use crate::approvals::SourceDomains;
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::CdpUrl;
use crate::cdp::carried::Carried;
use crate::sessions::{
    BorrowedTarget, OpenedSource, RecordedProfileDirectory, RecordedSourceBase, ResolvedSource,
    SESSION_STATE, SOURCE, Sessions, unavailable, unavailable_state,
};

pub(in crate::sessions) struct RecordedSettings<'a> {
    pub(in crate::sessions) settings: &'a Values,
    pub(in crate::sessions) own_source: Option<&'a Option<SessionSource>>,
}

impl Sessions {
    /// Inserts the Session's row (settings, identity seed, sealed source
    /// metadata, and initial sealed state; ADRs 0048, 0056, 0092) into run
    /// state.
    pub(in crate::sessions) async fn record(
        &self,
        run: &Arc<BrowserRun>,
        SessionRow {
            position,
            is_default,
            seed,
        }: SessionRow,
        recorded: RecordedSettings<'_>,
        resolved: &ResolvedSource,
        machine_binding: Option<&str>,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let RecordedSettings {
            settings,
            own_source,
        } = recorded;
        let opened = &resolved.opened;
        // A fresh Session with no source argument has no metadata to seal
        // (ADR 0015). An explicit `source: null` still records the clear.
        let source = if matches!(opened, OpenedSource::Fresh)
            && own_source.is_none()
            && machine_binding.is_none()
        {
            None
        } else {
            let encoded_source = encode_recorded_source(resolved, own_source, machine_binding);
            Some(
                run.keys
                    .seal(&SOURCE, &position.to_string(), encoded_source.as_bytes())
                    .await
                    .map_err(|error| no_source(run, error, context))?,
            )
        };
        let sealed_state = match opened.carried().filter(|carried| !carried.is_empty()) {
            Some(carried) => {
                let bytes = carried.to_bytes().map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("could not encode imported Session state: {error}"),
                    )
                })?;
                let sealed = run
                    .keys
                    .seal(&SESSION_STATE, &position.to_string(), &bytes)
                    .await
                    .map_err(|error| no_source(run, error, context))?;
                Some(sealed)
            }
            None => None,
        };
        let settings = Value::Object(
            settings
                .keys()
                .filter_map(|key| Some((key.to_owned(), settings.get(key)?.clone())))
                .collect(),
        )
        .to_string();
        let seed = i64::from_le_bytes(seed.0.to_le_bytes());
        run.state
            .write(move |connection| {
                connection
                    .prepare_cached(
                        "INSERT INTO page_sessions \
                         (position, is_default, closed, settings, identity_seed, source, state) \
                         VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(rusqlite::params![
                        position,
                        is_default,
                        settings,
                        seed,
                        source,
                        sealed_state
                    ])
                    .map(drop)
            })
            .await
            .map_err(|error| unavailable_state(run, &error, context))
    }
}

/// Serializes the Session's sealed source metadata blob.
fn encode_recorded_source(
    resolved: &ResolvedSource,
    own_source: Option<&Option<SessionSource>>,
    machine_binding: Option<&str>,
) -> String {
    let opened = &resolved.opened;
    let base = RecordedSourceBase::from_resolved(resolved);
    let holds_login = opened.carried().is_some_and(|c| !c.is_empty())
        || opened.profile().is_some()
        || opened.borrowed().is_some();
    encode_session_source_blob(
        &base,
        own_source,
        machine_binding,
        resolved.reimport_source.as_ref(),
        resolved.source_domains.as_deref(),
        opened.profile().is_some(),
        false,
        holds_login,
        &crate::consent_walls::ConsentAcceptedState::default(),
        None,
    )
}

/// Writes the borrowed-browser connection fields of `target` into the
/// serialized `page_sessions.source` JSON object.
fn insert_borrowed_source_fields(
    obj: &mut serde_json::Map<String, Value>,
    target: &BorrowedTarget,
) {
    obj.insert("url".to_owned(), json!(target.cdp_url.url));
    if !target.cdp_url.headers.is_empty() {
        obj.insert("headers".to_owned(), json!(target.cdp_url.headers));
    }
    obj.insert("layer".to_owned(), json!(target.cdp_url.origin.layer));
    obj.insert(
        "acting_for_model".to_owned(),
        json!(target.cdp_url.origin.acting_for_model),
    );
    if target.cdp_url.exclusive {
        obj.insert("exclusive".to_owned(), json!(true));
    }
    obj.insert("source_kind".to_owned(), json!(target.source_kind));
    if let Some(dir) = &target.running_browser_key {
        obj.insert(
            "running_browser_key".to_owned(),
            json!(dir.to_string_lossy()),
        );
    }
}

fn insert_recorded_source_base_fields(
    obj: &mut serde_json::Map<String, Value>,
    base: &RecordedSourceBase,
) {
    if let Some(target) = &base.borrowed {
        insert_borrowed_source_fields(obj, target);
    }
    if let Some(profile) = &base.profile_directory {
        obj.insert("profile_directory".to_owned(), json!(profile));
    }
    if let Some(name) = &base.saved_identity_name {
        obj.insert("saved_identity_name".to_owned(), json!(name));
    }
    if let Some(access_mode) = &base.saved_access_mode {
        obj.insert("saved_access_mode".to_owned(), json!(access_mode));
    }
    if let Some(browser_family) = &base.saved_browser_family {
        obj.insert("saved_browser_family".to_owned(), json!(browser_family));
    }
    if base.saved_was_lent {
        obj.insert("saved_was_lent".to_owned(), json!(true));
    }
    if let Some(binding) = &base.saved_proxy_binding {
        obj.insert("saved_proxy_binding".to_owned(), json!(binding));
    }
    if let Some(narrowing) = &base.identity_narrowing {
        obj.insert("identity_narrowing".to_owned(), json!(narrowing));
    }
    if let Some(locale) = &base.source_locale {
        obj.insert("source_locale".to_owned(), json!(locale));
    }
    if let Some(tz) = &base.source_timezone_id {
        obj.insert("source_timezone_id".to_owned(), json!(tz));
    }
    if let Some(ua) = &base.source_user_agent {
        obj.insert("source_user_agent".to_owned(), json!(ua));
    }
    if base.presented_browser != crate::consent::gpc::PresentedBrowser::Chrome {
        obj.insert(
            "presented_browser".to_owned(),
            json!(base.presented_browser.as_str()),
        );
    }
}

/// Canonical encoder for `page_sessions.source` sealed metadata across open,
/// dynamic updates (`was_lent`, `accepted_consent`, `source_domains`,
/// `unconfirmed_recovery`), and `run.resume` (#4784, #4785).
#[expect(
    clippy::too_many_arguments,
    reason = "serializes every sealed Session source attribute in one canonical blob"
)]
pub(in crate::sessions) fn encode_session_source_blob(
    base: &RecordedSourceBase,
    own_source: Option<&Option<SessionSource>>,
    machine_binding: Option<&str>,
    reimport_source: Option<&(SessionSource, SettingsLayer)>,
    source_domains: Option<&SourceDomains>,
    is_profile_directory: bool,
    was_lent: bool,
    holds_login: bool,
    accepted_consent: &crate::consent_walls::ConsentAcceptedState,
    unconfirmed_recovery: Option<&SessionRecoveryReport>,
) -> String {
    let mut obj = serde_json::Map::new();
    // Always record `reimport_source_known: true` so `reopened_session` never
    // substitutes a changed Run default `session.source` on restart or login
    // recovery (#4784).
    obj.insert("reimport_source_known".to_owned(), json!(true));
    insert_recorded_source_base_fields(&mut obj, base);
    if let Some(binding) = machine_binding {
        obj.insert("machine_binding".to_owned(), json!(binding));
    }
    if let Some(own) = own_source {
        obj.insert("own_source".to_owned(), json!(own));
    }
    if let Some((source, layer)) = reimport_source {
        obj.insert(
            "reimport_source".to_owned(),
            json!({ "source": source, "layer": layer }),
        );
    }
    if let Some(bounds) = source_domains {
        let (source_kind, requires_human_approval, allowed) = bounds.snapshot();
        obj.insert(
            "source_domains".to_owned(),
            json!({
                "source_kind": source_kind,
                "requires_human_approval": requires_human_approval,
                "allowed": allowed,
            }),
        );
    }
    if is_profile_directory {
        obj.insert("is_profile_directory".to_owned(), json!(true));
    }
    if was_lent {
        obj.insert("was_lent".to_owned(), json!(true));
    }
    if holds_login {
        obj.insert("holds_login".to_owned(), json!(true));
    }
    if !accepted_consent.is_empty() {
        let mut consent_map = serde_json::Map::new();
        for (domain, items) in accepted_consent.iter() {
            consent_map.insert(
                domain.to_owned(),
                json!({
                    "cookies": items.cookies,
                    "storage": items.storage,
                }),
            );
        }
        obj.insert("accepted_consent".to_owned(), Value::Object(consent_map));
    }
    if !accepted_consent.verified_domains().is_empty() {
        obj.insert(
            "consent_scope_verified_domains".to_owned(),
            json!(accepted_consent.verified_domains()),
        );
    }
    if !accepted_consent.unconfirmed_domains().is_empty() {
        obj.insert(
            "consent_scope_unconfirmed".to_owned(),
            json!(accepted_consent.unconfirmed_domains()),
        );
    }
    if let Some(recovery) = unconfirmed_recovery {
        obj.insert("unconfirmed_recovery".to_owned(), json!(recovery));
    }
    Value::Object(obj).to_string()
}

/// Highest recorded `position` in `page_sessions`, or `0` when the table is
/// empty (used to seed monotonic remote Session positions after `run.resume`).
pub(crate) fn max_session_position(connection: &rusqlite::Connection) -> rusqlite::Result<u32> {
    connection
        .prepare_cached("SELECT COALESCE(MAX(position), 0) FROM page_sessions")?
        .query_row([], |row| row.get::<_, u32>(0))
}

/// Inserts a placeholder `page_sessions` row for a Browser-host remote Session.
pub(crate) fn insert_remote_session(
    connection: &rusqlite::Connection,
    position: u32,
    is_default: bool,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO page_sessions \
             (position, is_default, closed, settings, identity_seed, source, state) \
             VALUES (?1, ?2, 0, '{}', 0, NULL, NULL)",
        )?
        .execute(rusqlite::params![position, i64::from(is_default)])
        .map(drop)
}

/// Marks `position` closed and clears its sealed `state` in `page_sessions`.
pub(crate) fn mark_session_closed(
    connection: &rusqlite::Connection,
    position: u32,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE page_sessions SET closed = 1, state = NULL WHERE position = ?1")?
        .execute([position])
        .map(drop)
}

/// Deletes an aborted unreturned `Opener::Default` row at `position` from
/// `page_sessions` (idempotent across `session_ended`, `abort_warm_up_session`,
/// and Run-stop `leave_with`; ADR 0035, #1047).
pub(in crate::sessions) fn delete_default_session(
    connection: &rusqlite::Connection,
    position: u32,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM page_sessions WHERE position = ?1 AND is_default = 1")?
        .execute([position])
        .map(drop)
}

/// The failure a call answers when the data key of `run` neither seals nor
/// opens a Session's source: the key-encryption key's own refusal, or the
/// Run's state as unavailable.
pub(in crate::sessions) fn no_source(
    run: &Arc<BrowserRun>,
    error: RunKeyError,
    context: &CallContext,
) -> CallError {
    match error {
        RunKeyError::Secret(error) => secret_error(&error),
        RunKeyError::State(error) => unavailable_state(run, &error, context),
        error @ RunKeyError::Key(_) => unavailable(run, &error, context),
    }
}

/// Whether a persisted Session row recorded its exact re-importable source at
/// open time (`Recorded`) or predates that metadata (`Legacy`).
#[derive(Default)]
pub(in crate::sessions) enum RecordedReimport {
    #[default]
    Legacy,
    Recorded(Option<(SessionSource, SettingsLayer)>),
}

/// Persisted lend provenance for a reopened Session: direct lending in this
/// Run (`direct`) kept distinct from inherited `was_lent` carried by a reused
/// Saved identity (`inherited`, ADR 0089; story 8-57).
#[derive(Clone, Copy, Default)]
pub(in crate::sessions) struct ReopenedLent {
    pub(in crate::sessions) direct: bool,
    pub(in crate::sessions) inherited: bool,
}

/// Persisted metadata opened from `page_sessions.source` on `run.resume`
/// (ADRs 0048, 0056, 0092; #4784).
pub(in crate::sessions) struct ReopenedSource {
    pub(in crate::sessions) borrowed: Option<BorrowedTarget>,
    pub(in crate::sessions) profile_directory: Option<RecordedProfileDirectory>,
    pub(in crate::sessions) machine_binding: Option<String>,
    pub(in crate::sessions) presented_browser: crate::consent::gpc::PresentedBrowser,
    pub(in crate::sessions) saved_identity_name: Option<String>,
    pub(in crate::sessions) saved_access_mode: Option<String>,
    pub(in crate::sessions) saved_browser_family: Option<String>,
    pub(in crate::sessions) saved_proxy_binding:
        Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    pub(in crate::sessions) identity_narrowing:
        Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    pub(in crate::sessions) source_locale: Option<String>,
    pub(in crate::sessions) source_timezone_id: Option<String>,
    pub(in crate::sessions) source_user_agent: Option<String>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    pub(in crate::sessions) own_source: Option<Option<SessionSource>>,
    pub(in crate::sessions) reimport: RecordedReimport,
    pub(in crate::sessions) source_domains: Option<Arc<SourceDomains>>,
    pub(in crate::sessions) is_profile_directory: bool,
    pub(in crate::sessions) lent: ReopenedLent,
    pub(in crate::sessions) holds_login: bool,
    pub(in crate::sessions) accepted_consent: crate::consent_walls::ConsentAcceptedState,
    pub(in crate::sessions) unconfirmed_recovery: Option<SessionRecoveryReport>,
}

impl Default for ReopenedSource {
    fn default() -> Self {
        Self {
            borrowed: None,
            profile_directory: None,
            machine_binding: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            saved_identity_name: None,
            saved_access_mode: None,
            saved_browser_family: None,
            saved_proxy_binding: None,
            identity_narrowing: None,
            source_locale: None,
            source_timezone_id: None,
            source_user_agent: None,
            own_source: None,
            reimport: RecordedReimport::Legacy,
            source_domains: None,
            is_profile_directory: false,
            lent: ReopenedLent::default(),
            holds_login: false,
            accepted_consent: crate::consent_walls::ConsentAcceptedState::default(),
            unconfirmed_recovery: None,
        }
    }
}

#[derive(serde::Deserialize)]
struct RecordedReimportSource {
    source: SessionSource,
    layer: SettingsLayer,
}

#[derive(serde::Deserialize)]
struct RecordedSourceDomains {
    source_kind: String,
    #[serde(default)]
    requires_human_approval: bool,
    #[serde(default)]
    allowed: Vec<String>,
}

#[derive(serde::Deserialize, Default)]
struct RecordedConsentItems {
    #[serde(default)]
    cookies: BTreeSet<(String, String, String)>,
    #[serde(default)]
    storage: BTreeSet<(String, String)>,
}

#[derive(serde::Deserialize, Default)]
struct RecordedBorrowedFields {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    layer: Option<SettingsLayer>,
    #[serde(default)]
    acting_for_model: bool,
    #[serde(default)]
    exclusive: bool,
    #[serde(default)]
    source_kind: Option<String>,
    #[serde(default)]
    running_browser_key: Option<String>,
}

impl RecordedBorrowedFields {
    fn into_target(self) -> Option<BorrowedTarget> {
        let url = self.url?;
        let source_kind = match self.source_kind.as_deref() {
            Some("running_browser") => "running_browser",
            Some("client_browser") => "client_browser",
            _ => "cdp_url",
        };
        Some(BorrowedTarget {
            cdp_url: CdpUrl {
                url,
                headers: self.headers,
                origin: CdpUrlOrigin {
                    layer: self.layer.unwrap_or(SettingsLayer::Run),
                    acting_for_model: self.acting_for_model,
                },
                exclusive: self.exclusive,
            },
            running_browser_key: self.running_browser_key.map(std::path::PathBuf::from),
            source_kind,
        })
    }
}

#[derive(serde::Deserialize, Default)]
struct RecordedSessionFlags {
    #[serde(default)]
    is_profile_directory: bool,
    #[serde(default)]
    was_lent: bool,
    #[serde(default)]
    holds_login: bool,
}

/// The persisted source metadata of the Session at `position` of `run`, opened
/// from the source its run state holds `sealed`.
pub(in crate::sessions) async fn opened_source(
    sealed: &Sealed,
    position: u32,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<ReopenedSource, CallError> {
    let source = run
        .keys
        .open(&SOURCE, &position.to_string(), sealed)
        .await
        .map_err(|error| no_source(run, error, context))?;
    recorded_source(&source, run, context)
}

#[expect(
    clippy::option_option,
    reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
)]
fn deserialize_optional_session_source<'de, D>(
    deserializer: D,
) -> Result<Option<Option<SessionSource>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
struct RecordedSourcePayload {
    #[serde(flatten)]
    borrowed: RecordedBorrowedFields,
    #[serde(flatten)]
    flags: RecordedSessionFlags,
    #[serde(default)]
    profile_directory: Option<RecordedProfileDirectory>,
    #[serde(default)]
    machine_binding: Option<String>,
    #[serde(default)]
    presented_browser: Option<String>,
    #[serde(default)]
    saved_identity_name: Option<String>,
    #[serde(default)]
    saved_access_mode: Option<String>,
    #[serde(default)]
    saved_browser_family: Option<String>,
    #[serde(default)]
    saved_was_lent: bool,
    #[serde(default)]
    saved_proxy_binding: Option<goodfetch_protocol::session_export::SavedProxyBinding>,
    #[serde(default)]
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    #[serde(default)]
    source_locale: Option<String>,
    #[serde(default)]
    source_timezone_id: Option<String>,
    #[serde(default)]
    source_user_agent: Option<String>,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    #[serde(default, deserialize_with = "deserialize_optional_session_source")]
    own_source: Option<Option<SessionSource>>,
    #[serde(default)]
    reimport_source_known: bool,
    #[serde(default)]
    reimport_source: Option<RecordedReimportSource>,
    #[serde(default)]
    source_domains: Option<RecordedSourceDomains>,
    #[serde(default)]
    accepted_consent: BTreeMap<String, RecordedConsentItems>,
    #[serde(default)]
    consent_scope_verified_domains: BTreeSet<String>,
    #[serde(default)]
    consent_scope_unconfirmed: BTreeSet<String>,
    #[serde(default)]
    unconfirmed_recovery: Option<SessionRecoveryReport>,
}

/// Decodes `page_sessions.source` metadata opened from run state.
fn recorded_source(
    recorded: &[u8],
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<ReopenedSource, CallError> {
    let recorded: RecordedSourcePayload =
        serde_json::from_slice(recorded).map_err(|error| unavailable(run, &error, context))?;
    let presented_browser = recorded.presented_browser.as_deref().map_or(
        crate::consent::gpc::PresentedBrowser::Chrome,
        crate::consent::gpc::PresentedBrowser::of_browser_family,
    );
    let source_domains = recorded.source_domains.map(|bounds| {
        let kind: &'static str = match bounds.source_kind.as_str() {
            "running_browser" => "running_browser",
            "profile_directory" => "profile_directory",
            "cdp_url" => "cdp_url",
            _ => "session.source",
        };
        Arc::new(SourceDomains::from_snapshot(
            kind,
            bounds.requires_human_approval,
            bounds.allowed,
        ))
    });
    let mut accepted_consent = crate::consent_walls::ConsentAcceptedState::default();
    for (domain, items) in recorded.accepted_consent {
        accepted_consent.record(
            &domain,
            crate::cdp::ConsentAcceptedItems {
                cookies: items.cookies,
                storage: items.storage,
            },
        );
    }
    for domain in recorded.consent_scope_verified_domains {
        accepted_consent.mark_verified(&domain);
    }
    for domain in recorded.consent_scope_unconfirmed {
        accepted_consent.mark_scope_unconfirmed(&domain);
    }
    let reimport = if recorded.reimport_source_known {
        RecordedReimport::Recorded(recorded.reimport_source.map(|r| (r.source, r.layer)))
    } else {
        RecordedReimport::Legacy
    };
    let is_profile_directory =
        recorded.flags.is_profile_directory || recorded.profile_directory.is_some();
    Ok(ReopenedSource {
        borrowed: recorded.borrowed.into_target(),
        profile_directory: recorded.profile_directory,
        machine_binding: recorded.machine_binding,
        presented_browser,
        saved_identity_name: recorded.saved_identity_name,
        saved_access_mode: recorded.saved_access_mode,
        saved_browser_family: recorded.saved_browser_family,
        saved_proxy_binding: recorded.saved_proxy_binding,
        identity_narrowing: recorded.identity_narrowing,
        source_locale: recorded.source_locale,
        source_timezone_id: recorded.source_timezone_id,
        source_user_agent: recorded.source_user_agent,
        own_source: recorded
            .own_source
            .map(|inner| inner.map(|source| source.redacted())),
        reimport,
        source_domains,
        is_profile_directory,
        lent: ReopenedLent {
            direct: recorded.flags.was_lent,
            inherited: recorded.saved_was_lent,
        },
        holds_login: recorded.flags.holds_login,
        accepted_consent,
        unconfirmed_recovery: recorded.unconfirmed_recovery,
    })
}

/// The kept cookies and `localStorage` of the Session at `position` of `run`,
/// opened from its sealed `state` in run state.
pub(in crate::sessions) async fn opened_state(
    sealed: Option<Sealed>,
    position: u32,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Carried, CallError> {
    let Some(sealed) = sealed else {
        return Ok(Carried::default());
    };
    let bytes = run
        .keys
        .open(&SESSION_STATE, &position.to_string(), &sealed)
        .await
        .map_err(|error| no_source(run, error, context))?;
    Carried::from_bytes(&bytes).map_err(|error| unavailable(run, &error, context))
}

/// What the run state records of a Session as it opens: its position,
/// whether it is the default Session, and the seed its Identity profile is
/// drawn from.
#[derive(Clone, Copy, Debug)]
pub(in crate::sessions) struct SessionRow {
    pub(in crate::sessions) position: u32,
    pub(in crate::sessions) is_default: bool,
    pub(in crate::sessions) seed: IdentitySeed,
}

impl SessionRow {
    /// A Session a client opens, at `position`.
    pub(in crate::sessions) const fn opened(position: u32, seed: IdentitySeed) -> Self {
        Self {
            position,
            is_default: false,
            seed,
        }
    }

    /// The Run's default Session, at `position`.
    pub(in crate::sessions) const fn the_default(position: u32, seed: IdentitySeed) -> Self {
        Self {
            position,
            is_default: true,
            seed,
        }
    }
}

/// A Session as the run state records it: its position, whether it is the
/// default Session, whether it closed, its own settings, its identity seed,
/// for one on a Borrowed browser its sealed source, and for a fresh Session
/// its sealed cookies and `localStorage`.
pub(in crate::sessions) struct RecordedSession {
    pub(in crate::sessions) position: u32,
    pub(in crate::sessions) is_default: bool,
    pub(in crate::sessions) closed: bool,
    pub(in crate::sessions) settings: String,
    pub(in crate::sessions) seed: IdentitySeed,
    pub(in crate::sessions) source: Option<Sealed>,
    pub(in crate::sessions) state: Option<Sealed>,
}

/// The Sessions the run state of `run` records, in position order.
///
/// # Errors
///
/// `unavailable` when the run state cannot be read.
pub(in crate::sessions) async fn recorded_sessions(
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Vec<RecordedSession>, CallError> {
    run.state
        .read(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT position, is_default, closed, settings, identity_seed, source, state FROM page_sessions ORDER BY position",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(RecordedSession {
                    position: row.get(0)?,
                    is_default: row.get(1)?,
                    closed: row.get(2)?,
                    settings: row.get(3)?,
                    seed: IdentitySeed(u64::from_le_bytes(row.get::<_, i64>(4)?.to_le_bytes())),
                    source: row.get(5)?,
                    state: row.get(6)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .map_err(|error| unavailable_state(run, &error, context))
}

/// The own settings `recorded`, as the run state of `run` holds them, of a
/// Session reopened from it.
pub(in crate::sessions) fn recorded_settings(
    recorded: &str,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let nested: Map<String, Value> =
        serde_json::from_str(recorded).map_err(|error| unavailable(run, &error, context))?;
    Values::read(SettingsLayer::Run, &nested, context.identity().product)
        .map(|values| values.from_origin(RunOrigin::Settings))
        .map_err(|error| unavailable(run, &error, context))
}
