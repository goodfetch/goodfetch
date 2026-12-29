//! Unified Session opening pipelines (`new_session`, `open_held_with_settings`,
//! `open_relayed_session`, and `reopen::reopened_session`), enforcing one commit
//! order for every newly persisted Session with atomic rollback on error
//! (ADRs 0056, 0092, 0106, 0146; #5212).

pub(super) mod reopen;
pub(super) mod settings;
pub(super) mod setup;
pub(super) mod source;

use std::sync::Arc;

use goodfetch_engine::run::strict_http_browser_required;
use goodfetch_engine::settings::{RunSettings, Values};
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::connection::{CancelledBy, ClosedValue};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::borrow::RUN_BORROW;
use goodfetch_protocol::page::session::{NewSessionParams, RUN_NEW_SESSION, SessionOpened};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::session_source::SessionSource;
use serde_json::{Map, Value};

use self::settings::{
    Opener, browser_family_for_resolved, extractor_installed, no_certificate_exception_on,
    no_local_address_on, own_settings, pool_suppresses_favicon, rotation_ordinal, session_plans,
    source_of, validate_strict_replay_override,
};
use self::setup::{
    OpeningGuard, RelayOwner, SessionInterceptionParams, egress, fingerprint_of,
    http_credentials_of, human_input_of, mark_egress, mark_opened_session, no_proxy_under,
    open_cancelled_error, open_proxy, open_relay, open_seat, open_signing, placement,
    requested_proxy_provider, session_interception,
};
use self::source::{
    audit_opened_source, checked_new_source, opening_source_and_gpc, warn_gpc, warn_import,
};
use super::index::RelayedOpen;
use super::life::SessionLife;
use super::lifecycle::{SessionEffect, SessionEvent, SessionState, Source};
use super::persistence::{RecordedSettings, SessionRow, is_sync_off};
use super::{
    BORROWED, FRESH, IN_PLACE_PROFILE, OpenSessionInit, OpenedSource, POOL, POOL_BORROWED,
    POOL_IN_PLACE_PROFILE, RecordedSourceBase, ResolvedSource, Session, SessionBuild,
    SessionIdentityContext, SessionIdentityInit, SessionLendState, SessionPersistenceState,
    Sessions, live, session_id,
};
use crate::access_mode::{BrowserFamily, SessionIdentityPlan};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::SessionEgress;
use crate::cdp::launch::Window;
use crate::consent::gpc::GpcPlan;
use crate::emulation::SessionEmulation;
use crate::errors::cancelled;
use crate::pool::Seat;
use crate::proxy::SessionProxy;
use crate::recovery::Declared;
use crate::sync::AsyncMutex as Mutex;

struct OpenedSeat<'a> {
    run: &'a Arc<BrowserRun>,
    open: &'a Arc<Session>,
    session: &'a SessionId,
    life: &'a SessionLife,
    row: SessionRow,
    settings: &'a Values,
    resolved: &'a ResolvedSource,
    gpc: GpcPlan,
    runtime_already_allowed: bool,
}

pub(in crate::sessions) struct SessionPlans<'a> {
    pub(in crate::sessions) identity: &'a SessionIdentityPlan,
    pub(in crate::sessions) emulation: &'a SessionEmulation,
}

pub(in crate::sessions) struct HeldSettings<'a> {
    pub(in crate::sessions) own: &'a Values,
    #[expect(
        clippy::option_option,
        reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
    )]
    pub(in crate::sessions) own_source: Option<Option<SessionSource>>,
}

/// Applies Saved-identity, imported-browser, and profile-directory locale and
/// timezone defaults onto `emulation` and enforces Saved-identity access-mode
/// compatibility.
fn apply_source_emulation_defaults(
    opened: &OpenedSource,
    identity: &SessionIdentityPlan,
    emulation: &mut SessionEmulation,
) -> Result<(), CallError> {
    if let Some(saved) = opened.saved_identity() {
        crate::saved_identity::check_access_mode(saved, identity.mode)?;
        if emulation.locale.is_none() {
            emulation.locale.clone_from(&saved.locale);
        }
        if emulation.timezone_id.is_none() {
            emulation.timezone_id.clone_from(&saved.timezone_id);
        }
    }
    if let Some(imported) = opened.imported() {
        if emulation.locale.is_none() {
            emulation.locale.clone_from(&imported.locale);
        }
        if emulation.timezone_id.is_none() {
            emulation.timezone_id.clone_from(&imported.timezone_id);
        }
    }
    if let Some(profile) = opened.profile()
        && emulation.locale.is_none()
    {
        emulation.locale.clone_from(&profile.locale);
    }
    Ok(())
}

impl Sessions {
    /// Opens a Session in the live Run `params.run_id`, with its own
    /// `params.settings` (ADRs 0083 and 0092) and its own `params.source`
    /// (ADR 0056); `run_not_found` when no live Run has that ID,
    /// `setting_not_applicable` or `setting_locked` for a setting it may not
    /// set.
    #[expect(
        clippy::too_many_lines,
        reason = "opens a Session across settings, access mode, emulation, egress, proxy, relay, and pool seating"
    )]
    pub(crate) async fn new_session(
        &self,
        mut params: NewSessionParams,
        context: &CallContext,
    ) -> Result<SessionOpened, CallError> {
        self.owner.bind(context.engine().owner().state_owner());
        let run = live(&params.run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required(RUN_NEW_SESSION.name));
        }
        let own_source = params
            .source
            .as_ref()
            .map(|inner| inner.as_ref().map(SessionSource::redacted));
        let source_override = params
            .source
            .as_ref()
            .and_then(|inner| inner.as_ref())
            .cloned();
        let named = checked_new_source(&run, &mut params, context)?;
        let settings = self
            .session_settings_for(&run, &params.settings, source_override.as_ref(), context)
            .await?;
        let page_check = Declared::of(&run.identity, &settings)?.map(Arc::new);
        let browser_family = BrowserFamily::of(named.as_ref().map(|n| &n.source));
        let (identity, mut emulation) =
            session_plans(&settings, &run.identity, named.as_ref(), context)?;
        let (resolved_source, gpc) =
            opening_source_and_gpc(&settings, &run, named, &self.pins, &self.approvals, context)
                .await?;
        let opened = &resolved_source.opened;
        apply_source_emulation_defaults(opened, &identity, &mut emulation)?;
        let seed = match opened.saved_identity() {
            Some(saved) => saved.identity_seed,
            None => IdentitySeed(run.entropy.fork().await.next_u64()),
        };
        let browser_family = browser_family_for_resolved(&resolved_source, browser_family);
        let saved_narrowing = opened
            .saved_identity()
            .and_then(|saved| saved.narrowing.as_ref());
        let fingerprint =
            fingerprint_of(&run, &settings, &identity, seed, saved_narrowing, context).await?;
        let runtime_already_allowed = identity
            .profile
            .as_ref()
            .is_some_and(|p| p.runtime == crate::access_mode::RuntimeDomain::Allowed);
        let borrowed = opened.borrowed();
        let carried = opened.carried();
        no_local_address_on(&run, &settings, source_of(borrowed))?;
        no_certificate_exception_on(
            &run,
            &settings,
            source_of(borrowed),
            borrowed.map_or("launched", |target| target.source_kind),
        )?;
        let signing = open_signing(&run, identity.signing.as_ref(), context).await?;
        self.reach(&run, context).await?;
        let (position, pool, human_cell) = self.index.take_position(&run.identity)?;
        let human_input = human_input_of(&human_cell, &run, &identity, context).await;
        let owner = run.identity.owner().child();
        let requested_provider = requested_proxy_provider(&run, &settings);
        let reuse_sticky = opened.saved_identity().and_then(|saved| {
            crate::identity_binding::sticky_session_for_reuse(
                saved.proxy_binding.as_ref(),
                requested_provider.as_deref(),
            )
        });
        let proxy = match open_proxy(
            (&run, &owner),
            &settings,
            context,
            position,
            None,
            reuse_sticky,
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let relay = match async {
            no_proxy_under(borrowed, proxy.as_deref())?;
            if let Some(saved) = opened.saved_identity() {
                let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
                crate::saved_identity::check_proxy_binding(saved, actual_proxy.as_ref())?;
                crate::saved_identity::check_machine_binding(
                    saved.machine_binding.as_deref(),
                    proxy.is_some(),
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            let relay = open_relay(
                RelayOwner {
                    run: &run,
                    tasks: &owner,
                },
                &settings,
                proxy.as_ref(),
                borrowed.is_some(),
                &pool,
                rotation_ordinal(position),
                context,
            )
            .await?;
            if let Some(saved) = opened.saved_identity() {
                crate::saved_identity::audit_reused(saved, run.identity.id(), context).await?;
            }
            Ok(relay)
        }
        .await
        {
            Ok(relay) => relay,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let http_credentials = http_credentials_of(&run, &settings);
        let attributes = if borrowed.is_some() {
            BORROWED
        } else if opened.profile().is_some() {
            IN_PLACE_PROFILE
        } else {
            FRESH
        };
        let saved_identity_name = opened.saved_identity().map(|s| s.name.as_str());
        let session_identity = SessionIdentityInit::resolve(SessionIdentityContext {
            browser_family,
            identity: &identity,
            seed,
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
            has_proxy: proxy.is_some(),
            opened,
            host_zone: context.engine().host_zone(),
        });
        // It goes into the table under the lock, while its Run is there:
        // once the Run stops, its clean-up has taken the Run out, and a
        // Session put in after it would hold the Run forever (#1763).
        let session = session_id(run.identity.id(), position);
        let seat_placement =
            placement(&run, &settings, fingerprint.as_ref(), gpc, opened.profile());
        let window = seat_placement.window;
        let life = SessionLife::new(session.clone(), attributes, SessionState::Opening);
        let interception = Arc::new(session_interception(SessionInterceptionParams {
            session: &session,
            run: &run,
            borrowed,
            relayed: relay.is_some(),
            signing,
            send_gpc_header: gpc.header_only(),
            identified: identity.mode == crate::access_mode::AccessMode::Identified,
            own_settings: settings.clone(),
            source_domains: resolved_source.source_domains.clone(),
            saved_identity_name,
            approvals: Some((&self.approvals, context)),
            proxy: proxy.as_deref(),
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
        }));
        let seat = open_seat(
            &pool,
            borrowed,
            carried,
            seat_placement,
            egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
            emulation,
            TaskStarter::clone(&owner),
        );
        let mut pending = Some((owner, seat, interception));
        let (open, ()) = match self.index.open_session(
            &run.identity,
            &session,
            borrowed,
            |runs, borrowed_browser_key| {
                let (owner, seat, interception) = pending
                    .take()
                    .expect("invariant: open_session invokes build once");
                let open = Session::open_fresh(
                    OpenSessionInit {
                        owner,
                        evicting_spares: runs.evicting_spares.clone(),
                        run: Arc::clone(&run),
                        position,
                        seat,
                        settings: settings.clone(),
                        page_check,
                        own_source,
                        life: life.clone(),
                        egress: SessionEgress {
                            proxy,
                            relay,
                            http_credentials,
                        },
                        fingerprint,
                        human_input,
                        interception,
                        borrowed_browser_key,
                        identity: session_identity,
                        pool_id: None,
                        window,
                    },
                    &resolved_source,
                    context,
                );
                (open, ())
            },
        ) {
            Ok(registered) => registered,
            Err(error) => {
                if let Some((owner, seat, interception)) = pending.take() {
                    interception.close();
                    seat.close().await;
                    seat.release_provider_permit().await;
                    owner.stop().await;
                }
                return Err(error);
            }
        };
        self.watch_session(session.clone(), &open);
        self.seat_and_record(
            OpenedSeat {
                run: &run,
                open: &open,
                session: &session,
                life: &life,
                row: SessionRow::opened(position, seed),
                settings: &settings,
                resolved: &resolved_source,
                gpc,
                runtime_already_allowed,
            },
            context,
        )
        .await
    }

    /// Opens the browser context of `open`, transitions its lifecycle to
    /// `Open`, writes its run-state record, and emits its opening marks and
    /// warnings.
    async fn seat_and_record(
        &self,
        seat: OpenedSeat<'_>,
        context: &CallContext,
    ) -> Result<SessionOpened, CallError> {
        let OpenedSeat {
            run,
            open,
            session,
            life,
            row,
            settings,
            resolved,
            gpc,
            runtime_already_allowed,
        } = seat;
        let mut guard = OpeningGuard::new(self, session.clone(), Arc::clone(open), false);
        if let Err(error) = open.seat.open().await {
            life.open_failed(error.clone())?;
            self.rollback_opened_session(session, open, false).await;
            guard.disarm();
            return Err(error);
        }
        guard.set_close_seat(true);
        if let Err(error) = self.claim_reached_borrowed_browser(open) {
            life.open_failed(error.clone())?;
            self.rollback_opened_session(session, open, true).await;
            guard.disarm();
            return Err(error);
        }
        if let Err(error) = open.ensure_external_driver().await {
            life.open_failed(error.clone())?;
            self.rollback_opened_session(session, open, true).await;
            guard.disarm();
            return Err(error);
        }
        if open.persistence.recorded_source_base.borrowed.is_some() {
            let _ = open.borrowed.borrowed_browser_verified.set(());
        }
        match life.apply(SessionEvent::SourceReady, None)? {
            SessionEffect::Opened => {}
            // A `close()` while it opened abandoned the open (S3).
            _ => {
                guard.disarm();
                return Err(cancelled(CancelledBy::Program, ClosedValue::Session));
            }
        }
        if let Err(error) = self
            .record(
                run,
                row,
                RecordedSettings {
                    settings,
                    own_source: open.own_source.as_ref(),
                },
                resolved,
                open.machine_binding.as_deref(),
                context,
            )
            .await
        {
            self.rollback_open_life(session, open, life, true).await;
            guard.disarm();
            return Err(error);
        }
        if let Some(error) = open_cancelled_error(self, run, open) {
            self.rollback_open_life(session, open, life, true).await;
            guard.disarm();
            return Err(error);
        }
        guard.disarm();
        mark_opened_session(run, open, session).await;
        if let Some(saved) = resolved.opened.saved_identity() {
            crate::identity_binding::record_reuse(
                run,
                session,
                &saved.name,
                saved.was_lent,
                open.access_mode,
                runtime_already_allowed,
            )
            .await;
        }
        warn_gpc(run, session, gpc).await;
        warn_import(run, session, &resolved.opened, &self.pins).await;
        audit_opened_source(resolved.login_audit.as_ref(), run, session, context).await;
        Ok(SessionOpened {
            session_id: session.clone(),
        })
    }

    async fn rollback_open_life(
        &self,
        session: &SessionId,
        open: &Session,
        life: &SessionLife,
        close_seat: bool,
    ) {
        let closing = matches!(
            life.apply(SessionEvent::Close, None),
            Ok(SessionEffect::AbandonOpen
                | SessionEffect::CloseChildren
                | SessionEffect::EndAttachAndClose)
        );
        self.rollback_opened_session(session, open, close_seat)
            .await;
        if closing {
            let _ = life.apply(SessionEvent::ChildrenClosed, None);
        }
    }

    /// Reads a new Run-level Session's own settings, checks strict-replay
    /// invariants when applicable, and checks its extractor.
    pub(super) async fn session_settings_for(
        &self,
        run: &Arc<BrowserRun>,
        raw: &Map<String, Value>,
        source_override: Option<&SessionSource>,
        context: &CallContext,
    ) -> Result<Values, CallError> {
        let own = own_settings(raw, run, context)?;
        validate_strict_replay_override(run, &[&own], source_override, context).await?;
        extractor_installed(own, run, context).await
    }

    /// Opens the default Session of `run`, or a Session its crawl's Session
    /// pool holds, as `opener` says, on the Borrowed browser at `borrowed`
    /// if there is one, with the `identity` it opens with: signing as it
    /// plans when it is `identified`, masking its fingerprint when it is
    /// `stealth`; and answers its position: its signing key is resolved,
    /// and its proxy and the default Session's record in run state are
    /// opened and written, outside the table's lock.
    pub(super) async fn open_held(
        &self,
        run: &Arc<BrowserRun>,
        resolved: &ResolvedSource,
        plans: (&SessionIdentityPlan, &SessionEmulation),
        opener: Opener,
        context: &CallContext,
    ) -> Result<u32, CallError> {
        self.open_held_with_settings(
            run,
            resolved,
            SessionPlans {
                identity: plans.0,
                emulation: plans.1,
            },
            HeldSettings {
                own: &Values::default(),
                own_source: None,
            },
            opener,
            context,
        )
        .await
    }

    /// [`Self::open_held`] carrying `own`, the Label-scoped Session settings
    /// (such as `secrets.placeholders`, ADR 0093) that a pool Session takes
    /// over its Run's settings, and its optional `own_source`.
    #[expect(
        clippy::too_many_lines,
        reason = "opens a held default or pool Session across identity, egress, proxy, relay, and pool seating"
    )]
    pub(super) async fn open_held_with_settings(
        &self,
        run: &Arc<BrowserRun>,
        resolved: &ResolvedSource,
        plans: SessionPlans<'_>,
        held_settings: HeldSettings<'_>,
        opener: Opener,
        context: &CallContext,
    ) -> Result<u32, CallError> {
        let SessionPlans {
            identity,
            emulation,
        } = plans;
        let HeldSettings { own, own_source } = held_settings;
        let own_source = own_source.map(|inner| inner.map(|source| source.redacted()));
        let source = &resolved.opened;
        let borrowed = source.borrowed();
        let carried = source.carried();
        let mut emulation = emulation.clone();
        apply_source_emulation_defaults(source, identity, &mut emulation)?;
        no_local_address_on(run, own, source_of(borrowed))?;
        no_certificate_exception_on(
            run,
            own,
            source_of(borrowed),
            borrowed.map_or("launched", |target| target.source_kind),
        )?;
        let page_check = Declared::of(&run.identity, own)?.map(Arc::new);
        let signing = open_signing(run, identity.signing.as_ref(), context).await?;
        let seed = match source.saved_identity() {
            Some(saved) => saved.identity_seed,
            None => IdentitySeed(run.entropy.fork().await.next_u64()),
        };
        let browser_family = browser_family_for_resolved(resolved, BrowserFamily::Chromium);
        let saved_narrowing = source
            .saved_identity()
            .and_then(|saved| saved.narrowing.as_ref());
        let fingerprint =
            fingerprint_of(run, own, identity, seed, saved_narrowing, context).await?;
        let runtime_already_allowed = identity
            .profile
            .as_ref()
            .is_some_and(|p| p.runtime == crate::access_mode::RuntimeDomain::Allowed);
        let gpc = GpcPlan::of_presented(
            own,
            run.identity.settings().map(RunSettings::resolved),
            resolved.presented_browser,
            borrowed.is_some(),
        );
        let (position, pool, human_cell) = self.index.take_position(&run.identity)?;
        let human_input = human_input_of(&human_cell, run, identity, context).await;
        let owner = run.identity.owner().child();
        let requested_provider = requested_proxy_provider(run, own);
        let reuse_sticky = source.saved_identity().and_then(|saved| {
            crate::identity_binding::sticky_session_for_reuse(
                saved.proxy_binding.as_ref(),
                requested_provider.as_deref(),
            )
        });
        let proxy = match open_proxy(
            (run, &owner),
            own,
            context,
            position,
            opener.proxy_kind(),
            reuse_sticky,
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let address_ordinal = opener.address_ordinal(position);
        let local_cdp = opener.local_cdp().map(str::to_owned);
        let relay = match async {
            no_proxy_under(borrowed, proxy.as_deref())?;
            if let Some(saved) = source.saved_identity() {
                let actual_proxy = proxy.as_deref().map(SessionProxy::binding);
                crate::saved_identity::check_proxy_binding(saved, actual_proxy.as_ref())?;
                crate::saved_identity::check_machine_binding(
                    saved.machine_binding.as_deref(),
                    proxy.is_some(),
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            // A pool Session's relay binds the position its pool gave it, which
            // its HTTP requests leave from too (ADR 0044's #682 note).
            let relay = open_relay(
                RelayOwner { run, tasks: &owner },
                own,
                proxy.as_ref(),
                borrowed.is_some() || local_cdp.is_some(),
                &pool,
                address_ordinal,
                context,
            )
            .await?;
            if let Some(saved) = source.saved_identity() {
                crate::saved_identity::audit_reused(saved, run.identity.id(), context).await?;
            }
            Ok(relay)
        }
        .await
        {
            Ok(relay) => relay,
            Err(error) => {
                owner.stop().await;
                return Err(error);
            }
        };
        let http_credentials = http_credentials_of(run, own);
        let saved_identity_name = source.saved_identity().map(|s| s.name.as_str());
        let session_identity = SessionIdentityInit::resolve(SessionIdentityContext {
            browser_family,
            identity,
            seed,
            fingerprint: fingerprint.as_ref(),
            emulation: &emulation,
            has_proxy: proxy.is_some(),
            opened: source,
            host_zone: context.engine().host_zone(),
        });
        let seat_placement = placement(run, own, fingerprint.as_ref(), gpc, source.profile());
        let window = seat_placement.window;
        let seat = match (borrowed, local_cdp) {
            (None, Some(ws_url)) => Seat::local_cdp(&pool, ws_url, TaskStarter::clone(&owner)),
            _ => open_seat(
                &pool,
                borrowed,
                carried,
                seat_placement,
                egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
                emulation.clone(),
                TaskStarter::clone(&owner),
            ),
        };
        let attributes = match (&opener, borrowed.is_some(), source.profile().is_some()) {
            (Opener::Default, true, _) => BORROWED,
            (Opener::Default, false, true) => IN_PLACE_PROFILE,
            (Opener::Default, false, false) => FRESH,
            (Opener::Pool { .. }, true, _) => POOL_BORROWED,
            (Opener::Pool { .. }, false, true) => POOL_IN_PLACE_PROFILE,
            (Opener::Pool { .. }, false, false) => POOL,
        };
        let session = session_id(run.identity.id(), position);
        // The Run may have stopped while its record was written: a Session
        // goes into the table only while its Run is there, under the lock
        // its clean-up takes it out under (#1763).
        let suppress_favicon = pool_suppresses_favicon(&opener, own, run, identity.mode, borrowed);
        let interception = Arc::new(
            session_interception(SessionInterceptionParams {
                session: &session,
                run,
                borrowed,
                relayed: relay.is_some(),
                signing,
                send_gpc_header: gpc.header_only(),
                identified: identity.mode == crate::access_mode::AccessMode::Identified,
                own_settings: own.clone(),
                source_domains: resolved.source_domains.clone(),
                saved_identity_name,
                approvals: Some((&self.approvals, context)),
                proxy: proxy.as_deref(),
                fingerprint: fingerprint.as_ref(),
                emulation: &emulation,
            })
            .with_suppress_favicon(suppress_favicon),
        );
        let is_default_opener = matches!(opener, Opener::Default);
        let pool_id = match opener {
            Opener::Pool { id, .. } => Some(id),
            Opener::Default => None,
        };
        let mut pending = Some((owner, seat, interception));
        let (held, ()) = match self.index.open_session(
            &run.identity,
            &session,
            borrowed,
            |runs, borrowed_browser_key| {
                let (owner, seat, interception) = pending
                    .take()
                    .expect("invariant: open_session invokes build once");
                let held = Session::open_fresh(
                    OpenSessionInit {
                        owner,
                        evicting_spares: runs.evicting_spares.clone(),
                        run: Arc::clone(run),
                        position,
                        seat,
                        settings: own.clone(),
                        page_check,
                        own_source,
                        life: SessionLife::new(session.clone(), attributes, SessionState::Open),
                        egress: SessionEgress {
                            proxy,
                            relay,
                            http_credentials,
                        },
                        fingerprint,
                        human_input,
                        interception,
                        borrowed_browser_key,
                        identity: session_identity,
                        pool_id,
                        window,
                    },
                    resolved,
                    context,
                );
                (held, ())
            },
        ) {
            Ok(registered) => registered,
            Err(error) => {
                if let Some((owner, seat, interception)) = pending.take() {
                    interception.close();
                    seat.close().await;
                    seat.release_provider_permit().await;
                    owner.stop().await;
                }
                return Err(error);
            }
        };
        self.watch_session(session.clone(), &held);
        let mut guard = OpeningGuard::new(self, session.clone(), Arc::clone(&held), false);
        let claimed_key = held.borrowed.borrowed_browser_key.lock().is_some();
        if claimed_key || (is_default_opener && borrowed.is_some()) {
            let _guard = held.borrowed.borrowed_claim_lock.lock().await;
            let mut close_seat = claimed_key;
            guard.set_close_seat(close_seat);
            let mut activation_err = None;
            if !claimed_key {
                if let Err(error) = held.seat.open().await {
                    activation_err = Some(error);
                } else {
                    close_seat = true;
                    guard.set_close_seat(true);
                    if let Err(error) = self.claim_reached_borrowed_browser(&held) {
                        activation_err = Some(error);
                    }
                }
            }
            if activation_err.is_none()
                && let Err(error) = held.ensure_external_driver().await
            {
                activation_err = Some(error);
            }
            if let Some(error) = activation_err {
                let _ = held.reopen_failed.set(error.clone());
                self.rollback_open_life(&session, &held, &held.life, close_seat)
                    .await;
                guard.disarm();
                return Err(error);
            }
            let _ = held.borrowed.borrowed_browser_verified.set(());
        }
        if is_default_opener
            && let Err(error) = self
                .record(
                    run,
                    SessionRow::the_default(position, seed),
                    RecordedSettings {
                        settings: own,
                        own_source: held.own_source.as_ref(),
                    },
                    resolved,
                    held.machine_binding.as_deref(),
                    context,
                )
                .await
        {
            self.rollback_open_life(&session, &held, &held.life, true)
                .await;
            guard.disarm();
            return Err(error);
        }
        if let Some(error) = open_cancelled_error(self, run, &held) {
            self.rollback_open_life(&session, &held, &held.life, true)
                .await;
            guard.disarm();
            return Err(error);
        }
        guard.disarm();
        if let Some(fingerprint) = &held.fingerprint {
            fingerprint.chosen(run, &session).await;
        }
        if let Some(saved) = source.saved_identity() {
            crate::identity_binding::record_reuse(
                run,
                &session,
                &saved.name,
                saved.was_lent,
                held.access_mode,
                runtime_already_allowed,
            )
            .await;
        }
        warn_gpc(run, &session, gpc).await;
        warn_import(run, &session, source, &self.pins).await;
        audit_opened_source(resolved.login_audit.as_ref(), run, &session, context).await;
        if let Some(human_input) = &held.human_input {
            human_input.chosen(run, &session).await;
        }
        Ok(position)
    }

    /// Opens or joins the Session of `run_id` mapped to `browser_context_id`
    /// on a `run.borrow()` relayed browser (ADRs 0056 and 0089).
    #[expect(
        clippy::too_many_lines,
        reason = "opens a relayed Session, wiring interception, emulation, and state tracking in one flow"
    )]
    pub(crate) async fn open_relayed_session(
        &self,
        run_id: &RunId,
        browser: Arc<crate::cdp::driver::BorrowedBrowser>,
        browser_context_id: String,
        is_default_context: bool,
        context: &CallContext,
    ) -> Result<SessionId, CallError> {
        let run = live(run_id, context).await?;
        if run.identity.is_strict_http() {
            return Err(strict_http_browser_required(RUN_BORROW.name));
        }
        self.reach(&run, context).await?;

        if let Some((session_id, open)) = self
            .index
            .borrowed_context_session(run.identity.id(), &browser_context_id)
            && !open.seat.is_borrowed_stopped()
        {
            open.seat.add_relayed_browser(browser);
            return Ok(session_id);
        }

        let settings = own_settings(&Map::new(), &run, context)?;
        no_certificate_exception_on(&run, &settings, Source::Borrowed, "client_browser")?;
        let page_check = Declared::of(&run.identity, &settings)?.map(Arc::new);
        let mut pending_owner = Some(run.identity.owner().child());
        let context_id = browser_context_id.clone();
        let relayed_browser = Arc::clone(&browser);
        let (session, open) = match self.index.open_relayed_session(
            &run.identity,
            browser_context_id,
            |position, session, runs| {
                let owner = pending_owner
                    .take()
                    .expect("invariant: open_relayed_session invokes build once");
                let seat = Seat::relayed(
                    &runs.pool,
                    relayed_browser,
                    Some((context_id, is_default_context)),
                    SessionEgress::default(),
                    TaskStarter::clone(&owner),
                );
                let life = SessionLife::new(session.clone(), BORROWED, SessionState::Opening);
                let interception = Arc::new(session_interception(SessionInterceptionParams {
                    session,
                    run: &run,
                    borrowed: None,
                    relayed: false,
                    signing: None,
                    send_gpc_header: false,
                    identified: false,
                    own_settings: settings.clone(),
                    source_domains: None,
                    saved_identity_name: None,
                    approvals: Some((&self.approvals, context)),
                    proxy: None,
                    fingerprint: None,
                    emulation: &SessionEmulation::borrowed(),
                }));
                Arc::new(Session::build(SessionBuild {
                    owner,
                    evicting_spares: runs.evicting_spares.clone(),
                    run: Arc::clone(&run),
                    position,
                    seat,
                    settings,
                    page_check,
                    own_source: None,
                    life,
                    egress: SessionEgress::default(),
                    reopen_failed: None,
                    held_frames: true,
                    fingerprint: None,
                    human_input: None,
                    interception,
                    run_index: context.engine().run_index().clone(),
                    is_profile_directory: false,
                    borrowed_source: Some("client_browser"),
                    borrowed_browser_key: None,
                    identity: SessionIdentityInit {
                        browser_family: BrowserFamily::Chromium,
                        access_mode: crate::access_mode::AccessMode::Standard,
                        seed: IdentitySeed(0),
                        effective_user_agent: None,
                        effective_locale: None,
                        effective_timezone: None,
                        machine_binding: None,
                        saved_was_lent: false,
                        narrowing: None,
                    },
                    lend: SessionLendState::new(false),
                    pool_id: None,
                    window: Window::Headful,
                    reimport_source: None,
                    persistence: SessionPersistenceState {
                        saved_state: Arc::default(),
                        accepted_consent: Arc::new(Mutex::new(
                            crate::consent_walls::ConsentAcceptedState::default(),
                        )),
                        unconfirmed_recovery: Arc::new(crate::sync::Mutex::new(None)),
                        defer_state_writes: is_sync_off(&run),
                        recorded_source_base: RecordedSourceBase::default(),
                    },
                    holds_login: true,
                }))
            },
        ) {
            Ok(RelayedOpen::Existing(id, open)) => {
                if let Some(owner) = pending_owner.take() {
                    owner.stop().await;
                }
                open.seat.add_relayed_browser(browser);
                return Ok(id);
            }
            Ok(RelayedOpen::Opened(session, open)) => (session, open),
            Err(error) => {
                if let Some(owner) = pending_owner.take() {
                    owner.stop().await;
                }
                return Err(error);
            }
        };
        self.watch_session(session.clone(), &open);
        let mut guard = OpeningGuard::new(self, session.clone(), Arc::clone(&open), false);
        if let Err(error) = open.seat.open().await {
            let _ = open.life.open_failed(error.clone());
            self.index.session_ended(&session, &open, None, false);
            open.owner.stop().await;
            guard.disarm();
            return Err(error);
        }
        open.life.apply(SessionEvent::SourceReady, None)?;
        guard.disarm();
        mark_egress(&open, &session).await;
        Ok(session)
    }
}
