//! Reopening persisted Sessions from SQLite run state on `run.resume`,
//! preserving per-Session `reopen_failed` isolation for sibling Sessions
//! (ADRs 0056, 0092, 0102; #4784, #4785, #5212).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_engine::browser_cache::PinnedArtifact;
use goodfetch_engine::request_signing::RequestSigner;
use goodfetch_engine::run::strict_http_browser_required;
use goodfetch_engine::run_key::Sealed;
use goodfetch_engine::settings::{RunSettings, Values};
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::session::{SessionPersistenceStage, SessionRecoveryReport};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SettingsLayer,
};
use serde_json::Value;
use tokio::sync::OnceCell;

use super::settings::{
    NamedSource, browser_family_for_presented, browser_family_from_name,
    no_certificate_exception_on, no_local_address_on, rotation_ordinal, session_plans,
};
use super::setup::{
    RelayOwner, SessionInterceptionParams, egress, fingerprint_of, http_credentials_of,
    human_input_of, open_proxy, open_relay, open_signing, placement, requested_proxy_provider,
    session_interception,
};
use super::source::{named_source, reimportable_source, warn_gpc};
use crate::access_mode::BrowserFamily;
use crate::approvals::Approvals;
use crate::browser_run::BrowserRun;
use crate::cdp::carried::Carried;
use crate::cdp::driver::SessionEgress;
use crate::consent::gpc::GpcPlan;
use crate::egress_relay::EgressRelay;
use crate::emulation::SessionEmulation;
use crate::fingerprint_method::FingerprintPlan;
use crate::human_input;
use crate::pool::{Pool, Seat};
use crate::proxy::SessionProxy;
use crate::recovery::Declared;
use crate::sessions::life::SessionLife;
use crate::sessions::lifecycle::{SessionState, Source};
use crate::sessions::persistence::{
    RecordedReimport, ReopenedSource, is_sync_off, opened_source, opened_state,
};
use crate::sessions::recovery_report::{provenance_entry, upsert_recovery_report};
use crate::sessions::{
    BORROWED, EvictingSpares, FRESH, IN_PLACE_PROFILE, RecordedSourceBase, SavedState, Session,
    SessionBuild, SessionIdentityInit, SessionLendState, SessionPersistenceState, session_id,
};
use crate::sync::AsyncMutex as Mutex;
use crate::trace;

/// Registrable domains where Audit recorded `consent_wall_accepted` for a
/// Run, scoped per `SessionId` when entries carry `"session_id"` and falling
/// back to Run-wide only for legacy entries without `"session_id"` (#4785).
#[derive(Default)]
pub(in crate::sessions) struct AuditConsentDomains {
    pub(in crate::sessions) by_session: BTreeMap<SessionId, BTreeSet<String>>,
    pub(in crate::sessions) run_wide_legacy: BTreeSet<String>,
}

impl AuditConsentDomains {
    pub(in crate::sessions) fn for_session(&self, session_id: &SessionId) -> BTreeSet<String> {
        let mut domains = self.run_wide_legacy.clone();
        if let Some(scoped) = self.by_session.get(session_id) {
            domains.extend(scoped.iter().cloned());
        }
        domains
    }
}

/// Reads registrable domains where the Audit log recorded
/// `consent_wall_accepted` for `run`, once per `run.resume`, so reopening a
/// Session whose `page_sessions.source` lost consent-scope evidence marks
/// those domains unconfirmed without poisoning unrelated Sessions (#4785).
pub(in crate::sessions) async fn accepted_consent_domains_from_audit(
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> AuditConsentDomains {
    let audit = context.engine().audit().clone();
    let run_id = run.identity.id().clone();
    let Ok(entries) = run.identity.owner().blocking(move || audit.export()).await else {
        return AuditConsentDomains::default();
    };
    let mut domains = AuditConsentDomains::default();
    for exported in entries {
        let entry = &exported.entry;
        if entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
            && entry.run_id.as_ref() == Some(&run_id)
            && let Some(domain) = entry.details.get("domain").and_then(Value::as_str)
        {
            let domain = domain.to_ascii_lowercase();
            if let Some(sid) = entry.details.get("session_id").and_then(Value::as_str) {
                domains
                    .by_session
                    .entry(SessionId(sid.to_owned()))
                    .or_default()
                    .insert(domain);
            } else {
                domains.run_wide_legacy.insert(domain);
            }
        }
    }
    domains
}

/// Dependencies shared across reopening every Session row of a resumed Run.
pub(in crate::sessions) struct ReopenDeps<'a> {
    pub(in crate::sessions) run: &'a Arc<BrowserRun>,
    pub(in crate::sessions) pool: &'a Pool,
    pub(in crate::sessions) human_cell: &'a OnceCell<human_input::Plan>,
    pub(in crate::sessions) evicting_spares: &'a EvictingSpares,
    pub(in crate::sessions) download_watchers: &'a super::super::lend::LendTeardownGate,
    pub(in crate::sessions) approvals: &'a Approvals,
    pub(in crate::sessions) pins: &'a [PinnedArtifact],
}

/// The open Session at `position` that the run state of `run` records,
/// reopened on `pool` with its own `settings` and the Identity profile its
/// `seed` draws, on the Borrowed browser its sealed `source` names if it
/// has one, or with its sealed `state` (cookies and `localStorage`) carried
/// into its next browser context, under an owner of its own, a child of the
/// Run's. A proxy or signing key it cannot reopen is kept as its
/// `reopen_failed`, which each page it is asked for raises.
#[expect(
    clippy::too_many_lines,
    reason = "reopens a recorded Session across source, state import, egress, identity, and pool seating"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "reopening carries each persisted row field plus the Run's audit consent domains"
)]
pub(in crate::sessions) async fn reopened_session(
    deps: ReopenDeps<'_>,
    position: u32,
    seed: IdentitySeed,
    settings: Values,
    source: Option<Sealed>,
    state: Option<Sealed>,
    audit_consent_domains: &AuditConsentDomains,
    context: &CallContext,
) -> Result<Session, CallError> {
    let ReopenDeps {
        run,
        pool,
        human_cell,
        evicting_spares,
        download_watchers,
        approvals,
        pins,
    } = deps;
    let session = session_id(run.identity.id(), position);
    let mut reopened_source = match source {
        Some(sealed) => opened_source(&sealed, position, run, context).await?,
        // SQL NULL records no source. Only an older sealed payload without
        // `reimport_source_known` may consult the Run default (ADR 0092).
        None => ReopenedSource {
            reimport: RecordedReimport::Recorded(None),
            ..ReopenedSource::default()
        },
    };
    for domain in audit_consent_domains.for_session(&session) {
        if !reopened_source.accepted_consent.is_verified(&domain) {
            reopened_source
                .accepted_consent
                .mark_scope_unconfirmed(&domain);
        }
    }
    let borrowed = reopened_source.borrowed;
    let carried = if borrowed.is_some() || reopened_source.is_profile_directory {
        Carried::default()
    } else {
        opened_state(state, position, run, context).await?
    };
    let owner = run.identity.owner().child();
    let strict_http = run.identity.is_strict_http();
    let reopened_named = if let Some(rec) = &reopened_source.profile_directory {
        Some(NamedSource {
            source: SessionSource::ProfileDirectory {
                path: rec.path.clone(),
                browser: rec.browser,
                chromium_profile: rec.chromium_profile.clone(),
                domains: reopened_source
                    .source_domains
                    .as_deref()
                    .map(|bounds| bounds.snapshot().2)
                    .unwrap_or_default(),
            },
            layer: rec.layer.unwrap_or(SettingsLayer::Run),
            acting_for_model: false,
        })
    } else if let RecordedReimport::Recorded(Some((source, layer))) = &reopened_source.reimport {
        Some(NamedSource {
            source: source.clone(),
            layer: *layer,
            acting_for_model: false,
        })
    } else {
        None
    };
    let browser_family = reopened_source.saved_browser_family.as_deref().map_or_else(
        || {
            browser_family_for_presented(
                reopened_source.presented_browser,
                BrowserFamily::of(reopened_named.as_ref().map(|named| &named.source)),
            )
        },
        browser_family_from_name,
    );
    let (reopened, reopen_failed) = if strict_http {
        (
            ReopenedIdentity::default(),
            Some(strict_http_browser_required("session.reopen")),
        )
    } else {
        match reopened_identity(
            ReopenedIdentityParams {
                run,
                human_cell,
                settings: &settings,
                borrowed: borrowed.is_some(),
                named: reopened_named.as_ref(),
                seed,
                saved_narrowing: reopened_source.identity_narrowing.as_ref(),
                saved_identity_name: reopened_source.saved_identity_name.as_deref(),
                saved_access_mode: reopened_source.saved_access_mode.as_deref(),
            },
            context,
        )
        .await
        {
            Ok(identity) => (identity, None),
            Err(error) => (ReopenedIdentity::default(), Some(error)),
        }
    };
    let (proxy, relay, reopen_failed) = if strict_http || reopen_failed.is_some() {
        (None, None, reopen_failed)
    } else {
        reopened_egress(
            ReopenedEgressParams {
                run,
                tasks: &owner,
                settings: &settings,
                pool,
                borrowed_source: borrowed.as_ref().map(|target| target.source_kind),
                position,
                saved_identity_name: reopened_source.saved_identity_name.as_deref(),
                saved_proxy_binding: reopened_source.saved_proxy_binding.as_ref(),
            },
            context,
        )
        .await
    };
    let (reopened_profile, reopen_failed) = if !strict_http && reopened_source.is_profile_directory
    {
        if let Some(rec) = &reopened_source.profile_directory {
            let path = rec.path.clone();
            let browser = rec.browser;
            let chromium_profile = rec.chromium_profile.clone();
            let layer = rec.layer.unwrap_or(SettingsLayer::Run);
            let roots = run.engine.browser_roots();
            let browser_major = crate::cdp::import::profile_browser_major(
                pins,
                browser,
                Arc::clone(&roots),
                run.identity.owner(),
                &run.identity.clock(),
            )
            .await;
            match run
                .identity
                .owner()
                .blocking(move || {
                    crate::profile_directory::inspect(
                        &roots,
                        std::path::Path::new(&path),
                        browser,
                        chromium_profile.as_deref(),
                        browser_major,
                        layer,
                    )
                })
                .await
            {
                Ok(profile) => (Some(profile), reopen_failed),
                Err(error) => (None, reopen_failed.or(Some(error))),
            }
        } else {
            let missing = CallError::new(
                &CAPABILITY_UNAVAILABLE,
                "This `profile_directory` Session cannot reopen because its persisted run state does not record the Profile directory descriptor; open a new Session instead.",
                &CapabilityUnavailableDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "profile_directory".to_owned(),
                    fix: "open a new Session with `session.source` set to the `profile_directory`"
                        .to_owned(),
                },
            );
            (None, reopen_failed.or(Some(missing)))
        }
    } else {
        (None, reopen_failed)
    };
    let (page_check, reopen_failed) = match Declared::of(&run.identity, &settings) {
        Ok(check) => (check.map(Arc::new), reopen_failed),
        Err(error) => (None, reopen_failed.or(Some(error))),
    };
    let (proxy, relay) = if reopen_failed.is_some() {
        owner.stop().await;
        (None, None)
    } else {
        (proxy, relay)
    };
    let ReopenedIdentity {
        signing,
        fingerprint,
        human_input,
        mut emulation,
        access_mode,
        identity_narrowing,
    } = reopened;
    let identified = access_mode == crate::access_mode::AccessMode::Identified;
    if emulation.locale.is_none() {
        emulation.locale = reopened_source.source_locale.clone();
    }
    if emulation.timezone_id.is_none() {
        emulation.timezone_id = reopened_source.source_timezone_id.clone();
    }
    if let Some(profile) = &reopened_profile
        && emulation.locale.is_none()
    {
        emulation.locale = profile.locale.clone();
    }
    let gpc = GpcPlan::of_presented(
        &settings,
        run.identity.settings().map(RunSettings::resolved),
        reopened_source.presented_browser,
        borrowed.is_some(),
    );
    let summary = carried.summary();
    let saved_state = Arc::new(Mutex::new(SavedState::seeded(carried.clone())));
    let unconfirmed_recovery = if let Some(report) = reopened_source.unconfirmed_recovery {
        Some(report)
    } else if reopened_source.accepted_consent.has_unconfirmed_scope() {
        let report = SessionRecoveryReport {
            session_id: session.clone(),
            recovery_confirmed: false,
            stage: SessionPersistenceStage::ConsentScope,
            operation: "run.resume".to_owned(),
            input_dispatched: false,
            last_durable: summary.clone(),
            latest_observation: summary,
            saved_identity_retained: reopened_source.saved_identity_name.clone(),
        };
        trace::provenance_with(&run.trace, || provenance_entry(&report)).await;
        let persisted_report = report.clone();
        if let Err(error) = run
            .state
            .write(move |connection| upsert_recovery_report(connection, &persisted_report))
            .await
        {
            tracing::warn!(
                run_id = %run.identity.id(),
                session_id = %session.0,
                %error,
                "reopened Session recovery report could not be persisted to run state"
            );
        }
        Some(report)
    } else {
        None
    };
    let http_credentials = http_credentials_of(run, &settings);
    let effective_locale = emulation.locale.clone();
    let effective_timezone = emulation
        .timezone_id
        .clone()
        .or_else(|| Some(context.engine().host_zone().to_owned()));
    let effective_user_agent = fingerprint
        .as_ref()
        .and_then(FingerprintPlan::user_agent)
        .map(str::to_owned)
        .or_else(|| reopened_source.source_user_agent.clone());
    let interception = Arc::new(session_interception(SessionInterceptionParams {
        session: &session,
        run,
        borrowed: borrowed.as_ref(),
        relayed: relay.is_some(),
        signing,
        send_gpc_header: gpc.header_only(),
        identified,
        own_settings: settings.clone(),
        source_domains: reopened_source.source_domains.clone(),
        saved_identity_name: reopened_source.saved_identity_name.as_deref(),
        approvals: Some((approvals, context)),
        proxy: proxy.as_deref(),
        fingerprint: fingerprint.as_ref(),
        emulation: &emulation,
    }));
    let seat_placement = placement(
        run,
        &settings,
        fingerprint.as_ref(),
        gpc,
        reopened_profile.as_ref(),
    );
    let window = seat_placement.window;
    let (seat, attributes) = match &borrowed {
        Some(target) => (
            match &target.running_browser_key {
                Some(data_dir) => Seat::running_browser(
                    pool,
                    data_dir.clone(),
                    target.cdp_url.clone(),
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    TaskStarter::clone(&owner),
                ),
                None => Seat::borrowed(
                    pool,
                    target.cdp_url.clone(),
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    TaskStarter::clone(&owner),
                ),
            },
            BORROWED,
        ),
        None => (
            if reopened_source.is_profile_directory {
                Seat::new(
                    pool,
                    seat_placement,
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    emulation,
                    TaskStarter::clone(&owner),
                )
            } else {
                Seat::with_carried(
                    pool,
                    seat_placement,
                    egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                    emulation,
                    carried,
                    TaskStarter::clone(&owner),
                )
            },
            if reopened_source.is_profile_directory {
                IN_PLACE_PROFILE
            } else {
                FRESH
            },
        ),
    };
    let reimport_source = match reopened_source.reimport {
        RecordedReimport::Recorded(source) => source,
        RecordedReimport::Legacy if matches!(reopened_source.own_source, Some(None)) => None,
        RecordedReimport::Legacy => reopened_source
            .saved_identity_name
            .clone()
            .map(|name| (SessionSource::SavedIdentity { name }, SettingsLayer::Run))
            .or_else(|| {
                named_source(run, None, None, context)
                    .and_then(|named| reimportable_source(&named.source, named.layer))
            }),
    };
    let recorded_source_base = RecordedSourceBase {
        borrowed: borrowed.clone(),
        profile_directory: reopened_source.profile_directory,
        saved_identity_name: reopened_source.saved_identity_name,
        saved_access_mode: reopened_source.saved_access_mode,
        saved_browser_family: reopened_source.saved_browser_family,
        saved_was_lent: reopened_source.lent.inherited,
        saved_proxy_binding: reopened_source.saved_proxy_binding,
        identity_narrowing: reopened_source.identity_narrowing,
        presented_browser: reopened_source.presented_browser,
        source_locale: reopened_source.source_locale,
        source_timezone_id: reopened_source.source_timezone_id,
        source_user_agent: reopened_source.source_user_agent,
    };
    let saved_identity_pin = if reopen_failed.is_none() {
        recorded_source_base
            .saved_identity_name
            .as_deref()
            .map(|name| context.engine().saved_identities().pin(name))
    } else {
        None
    };
    warn_gpc(run, &session, gpc).await;
    Ok(Session::build(SessionBuild {
        owner,
        evicting_spares: evicting_spares.clone(),
        download_watchers: download_watchers.clone(),
        run: Arc::clone(run),
        position,
        seat,
        settings,
        page_check,
        own_source: reopened_source.own_source,
        life: SessionLife::new(session, attributes, SessionState::Open),
        egress: SessionEgress {
            proxy,
            relay,
            http_credentials,
        },
        reopen_failed,
        held_frames: borrowed.is_some(),
        fingerprint,
        human_input,
        interception,
        run_index: context.engine().run_index().clone(),
        is_profile_directory: reopened_source.is_profile_directory,
        borrowed_source: borrowed.as_ref().map(|target| target.source_kind),
        borrowed_browser_key: None,
        identity: SessionIdentityInit {
            browser_family,
            access_mode,
            seed,
            effective_user_agent,
            effective_locale,
            effective_timezone,
            machine_binding: reopened_source.machine_binding,
            saved_was_lent: reopened_source.lent.inherited,
            narrowing: identity_narrowing,
        },
        lend: SessionLendState::new(reopened_source.lent.direct),
        pool_id: None,
        window,
        reimport_source,
        persistence: SessionPersistenceState {
            saved_state,
            accepted_consent: Arc::new(Mutex::new(reopened_source.accepted_consent)),
            unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(unconfirmed_recovery)),
            defer_state_writes: is_sync_off(run),
            recorded_source_base,
        },
        holds_login: reopened_source.holds_login,
        saved_identity_pin,
    }))
}

struct ReopenedEgressParams<'a> {
    run: &'a Arc<BrowserRun>,
    tasks: &'a TaskStarter,
    settings: &'a Values,
    pool: &'a Pool,
    borrowed_source: Option<&'a str>,
    position: u32,
    saved_identity_name: Option<&'a str>,
    saved_proxy_binding: Option<&'a goodfetch_protocol::session_export::SavedProxyBinding>,
}

/// The proxy and egress relay of the Session at `position` of `run`
/// reopened from run state with its own `settings`, and why it cannot open
/// a page when either does not open, its relay terminating as `pool`'s
/// authority lets it. It keeps the proxy it opened with,
/// so its address never changes under its cookies (SA-22); one on a
/// Borrowed browser, `borrowed`, has neither (ADR 0056). One whose proxy
/// or relay does not open raises why from each page it is asked for. Its
/// relay's tasks are `tasks`', the Session's owner's.
async fn reopened_egress(
    params: ReopenedEgressParams<'_>,
    context: &CallContext,
) -> (
    Option<Arc<SessionProxy>>,
    Option<Arc<EgressRelay>>,
    Option<CallError>,
) {
    let ReopenedEgressParams {
        run,
        tasks,
        settings,
        pool,
        borrowed_source,
        position,
        saved_identity_name,
        saved_proxy_binding,
    } = params;
    if let Some(source_kind) = borrowed_source {
        let failed = no_local_address_on(run, settings, Source::Borrowed)
            .and_then(|()| {
                no_certificate_exception_on(run, settings, Source::Borrowed, source_kind)
            })
            .err();
        return (None, None, failed);
    }
    let requested_provider = requested_proxy_provider(run, settings);
    let reuse_sticky = crate::identity_binding::sticky_session_for_reuse(
        saved_proxy_binding,
        requested_provider.as_deref(),
    );
    let proxy = match open_proxy(
        (run, tasks),
        settings,
        context,
        position,
        None,
        reuse_sticky,
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(error) => return (None, None, Some(error)),
    };
    if let Some(saved_name) = saved_identity_name {
        let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
        if let Err(error) = crate::identity_binding::check_proxy_binding(
            saved_name,
            saved_proxy_binding,
            actual_proxy.as_ref(),
        ) {
            return (proxy, None, Some(error));
        }
    }
    match open_relay(
        RelayOwner { run, tasks },
        settings,
        proxy.as_ref(),
        false,
        pool,
        rotation_ordinal(position),
        context,
    )
    .await
    {
        Ok(relay) => (proxy, relay, None),
        Err(error) => (proxy, None, Some(error)),
    }
}

/// The signer, Fingerprint method and human-like input plan of a Session of
/// `run` reopened from run state with its own `settings`, as a Session opens
/// with them: its key resolved again, once for the reopened Session, as
/// [`open_signing`] makes it, and its Identity profile drawn again from
/// its recorded `seed`, the one it opened with. One on a Borrowed browser,
/// when `borrowed`, neither signs nor masks (ADR 0021).
///
/// # Errors
///
/// As [`session_plans`], [`open_signing`] and [`fingerprint_of`] say:
/// the Session then raises it from each page it is asked for.
struct ReopenedIdentity {
    signing: Option<Arc<RequestSigner>>,
    fingerprint: Option<FingerprintPlan>,
    human_input: Option<human_input::Plan>,
    emulation: SessionEmulation,
    access_mode: crate::access_mode::AccessMode,
    identity_narrowing: Option<goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
}

impl Default for ReopenedIdentity {
    fn default() -> Self {
        Self {
            signing: None,
            fingerprint: None,
            human_input: None,
            emulation: SessionEmulation::default(),
            access_mode: crate::access_mode::AccessMode::Standard,
            identity_narrowing: None,
        }
    }
}

struct ReopenedIdentityParams<'a> {
    run: &'a Arc<BrowserRun>,
    human_cell: &'a OnceCell<human_input::Plan>,
    settings: &'a Values,
    borrowed: bool,
    named: Option<&'a NamedSource>,
    seed: IdentitySeed,
    saved_narrowing: Option<&'a goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    saved_identity_name: Option<&'a str>,
    saved_access_mode: Option<&'a str>,
}

async fn reopened_identity(
    params: ReopenedIdentityParams<'_>,
    context: &CallContext,
) -> Result<ReopenedIdentity, CallError> {
    let ReopenedIdentityParams {
        run,
        human_cell,
        settings,
        borrowed,
        named,
        seed,
        saved_narrowing,
        saved_identity_name,
        saved_access_mode,
    } = params;
    if borrowed {
        return Ok(ReopenedIdentity {
            emulation: SessionEmulation::borrowed(),
            ..ReopenedIdentity::default()
        });
    }
    let (identity, emulation) = session_plans(settings, &run.identity, named, context)?;
    if let (Some(saved_name), Some(saved_mode)) = (saved_identity_name, saved_access_mode) {
        crate::identity_binding::check_access_mode(saved_name, saved_mode, identity.mode)?;
    }
    let signing = open_signing(run, identity.signing.as_ref(), context).await?;
    let fingerprint =
        fingerprint_of(run, settings, &identity, seed, saved_narrowing, context).await?;
    let identity_narrowing =
        crate::identity_binding::effective_narrowing(&identity, saved_narrowing);
    let human_input = human_input_of(human_cell, run, &identity, context).await;
    Ok(ReopenedIdentity {
        signing,
        fingerprint,
        human_input,
        emulation,
        access_mode: identity.mode,
        identity_narrowing,
    })
}
