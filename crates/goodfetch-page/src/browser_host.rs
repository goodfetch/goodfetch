//! Driving a Session through a Browser host beside its browser (ADRs 0022,
//! 0040, 0042, 0056, 0095, 0096, 0129 and 0132; issues 753, 754, 755 and 756).
//!
//! When `browser.host` is configured on a Run (in user configuration, project
//! configuration, Operator policy, connection settings or Run settings), the
//! engine routes each Session's operations over one JSON-RPC link per Session
//! to that Browser host using `goodfetch-engine`'s `framing` and `wire`
//! layers, carrying the engine's `CLIENT` span Trace context in `params._meta`
//! while OTLP export is on. The Browser host runs `goodfetch-page`'s driver,
//! guard and interception and `goodfetch-cdp`'s connection unchanged beside
//! its browser, so each action crosses the link in one network round trip.
//!
//! Under `mode = "hosted"` (default), the engine dials the Browser host's
//! `--listen` address. Under `mode = "personal"`, the engine accepts outbound
//! `browser-host --connect` connections via [`personal::PersonalHostRegistry`],
//! tracks offline/reconnect transitions via [`offline::OfflineSessionTracker`],
//! and holds a `"your browser is offline"` Human pause while the person's
//! machine sleeps.

mod calls;
mod link;
mod negotiation;
mod offline;
mod personal;
mod reader;
mod remote_sessions;
mod translation;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::governor::Permit;
use goodfetch_engine::lease::{AttachLeaseSignal, AttachReservation};
use goodfetch_engine::local_addresses::Unavailable;
use goodfetch_engine::runs::RunParts;
use goodfetch_engine::secrets::Purpose;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{Answered, CallContext, CallError, Guard};
use goodfetch_protocol::catalog::{Operation, Product, SettingScope};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::egress::{EGRESS_LOCAL_ADDRESSES, LocalAddressFailure};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::browser_host::{BROWSER_HOST, BrowserHostSetting};
use goodfetch_protocol::page::cdp_session::PAGE_NEW_CDP_SESSION;
use goodfetch_protocol::page::lend::{AttachCutReason, CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::session::{RUN_NEW_SESSION, SESSION_CLOSE};
use goodfetch_protocol::page::{BROWSER_HOST_UNREACHABLE, PageAttempt, RUN_NEW_PAGE, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer,
};
use goodfetch_sync::AtomicUsize;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::errors::{Closed, closed};
use crate::page_value::PageOpening;
use crate::sync::{Mutex as StdMutex, Ordering};

pub(crate) use link::BrowserHostLink;
pub(crate) use remote_sessions::RemoteSessions;

use calls::{EnqueuedCall, ForwardMeta};
use remote_sessions::DefaultSession;
use translation::{GuardFuture, RouteKey, session_position};

/// Initial and refill credit batch for the Browser host's `events.subscribe`.
pub(super) const EVENT_CREDITS: u32 = 64;

/// Bounded outbound message queue depth per Browser host link (STYLE.md:101).
pub(super) const OUTGOING_CAPACITY: usize = 1024;

/// Byte chunk size read from a Browser host connection.
pub(super) const READ_CHUNK: usize = 8 * 1024;

/// Bounded wait for a remote Browser host to settle `$/cancel` and reply before
/// falling back to local `call_cancelled`, preventing an offline or wedged host
/// from stalling cancellation indefinitely.
pub(super) const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The single-user person partition for known-certificate sync before accounts exist.
pub(super) const CALLER: &str = "os_user";

/// Maximum concurrent Human pauses mirrored per Browser host link.
pub(super) const MAX_MIRRORED_PAUSES_PER_LINK: usize = 64;

/// Maximum learned blocking-off domains tracked per Run across Browser hosts.
pub(super) const MAX_BLOCKING_OFF_DOMAINS_PER_RUN: usize = 4096;

/// Maximum reverse ephemeral route or dialog IDs kept per Browser host link.
pub(super) const MAX_REMOTE_EPHEMERAL_IDS: usize = 4096;

/// Maximum recently completed route or dialog IDs remembered for
/// `route_already_handled` / `dialog_already_handled` replies.
pub(super) const MAX_HANDLED_EPHEMERAL_IDS: usize = 4096;

struct PendingRemoteLendGuard(
    Option<(
        Arc<RemoteSessions>,
        u64,
        calls::TransportGeneration,
        String,
        String,
    )>,
);

impl PendingRemoteLendGuard {
    fn arm(
        remote: &Arc<RemoteSessions>,
        link_id: u64,
        generation: calls::TransportGeneration,
        local_eid: String,
        remote_eid: String,
    ) -> Self {
        Self(Some((
            Arc::clone(remote),
            link_id,
            generation,
            local_eid,
            remote_eid,
        )))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PendingRemoteLendGuard {
    fn drop(&mut self) {
        let Some((remote, link_id, generation, local_eid, remote_eid)) = self.0.take() else {
            return;
        };
        let Some(mut state) = remote.state.lock_on_drop() else {
            return;
        };
        if let std::collections::btree_map::Entry::Occupied(entry) =
            state.lends.entry(local_eid.clone())
            && entry.get().0.link_id == link_id
            && entry.get().1 == generation
        {
            entry.remove();
        }
        if let std::collections::btree_map::Entry::Occupied(entry) =
            state.remote_lends.entry((link_id, remote_eid, generation))
            && entry.get() == &local_eid
        {
            entry.remove();
        }
    }
}

impl RemoteSessions {
    #[expect(
        clippy::too_many_arguments,
        reason = "completes a forwarded Browser host call with its routing key, permit, attach reservation, and response context"
    )]
    async fn finish_forwarded(
        self: Arc<Self>,
        operation: &'static Operation,
        key: RouteKey,
        link: Arc<BrowserHostLink>,
        enqueued: EnqueuedCall,
        is_streaming: bool,
        run_before_unload: bool,
        page_permit: Option<Permit>,
        page_attempt: Option<PageAttempt>,
        lent_page_id: Option<String>,
        attach_reservation: Option<AttachReservation>,
        attach_signal_rx: Option<watch::Receiver<AttachLeaseSignal>>,
        mut pending_grant: Option<remote_sessions::PendingAttachGrant>,
        context: CallContext,
    ) -> Result<Answered, CallError> {
        let generation = enqueued.generation;
        let call_result = if is_streaming {
            link.await_streaming(enqueued, &context, &self).await
        } else {
            link.await_call(enqueued, context.child_cancellation(), true, Some(&context))
                .await
        };
        let mut result = match call_result {
            Ok(result) => {
                if let Some(ref mut grant) = pending_grant {
                    grant.disarm();
                }
                result
            }
            Err(error) => {
                if let Some(grant) = pending_grant.take() {
                    grant.revoke().await;
                }
                return Err(error);
            }
        };

        let (newly_opened_page, lent_ids) = self.record_forwarded_result(
            operation,
            &key,
            &link,
            generation,
            run_before_unload,
            page_permit,
            &mut result,
        );
        if let Some(page_id) = newly_opened_page {
            self.bind_lease_if_handler_page(
                &link,
                &page_id,
                PageOpening::from_attempt(page_attempt.as_ref()),
            );
        }

        if operation.name == PAGE_LEND.name {
            self.finish_page_lend(
                &link,
                generation,
                lent_ids,
                lent_page_id,
                attach_reservation,
                attach_signal_rx,
            )
            .await?;
        } else if operation.name == CDP_ENDPOINT_CLOSE.name {
            Self::finish_cdp_endpoint_close(&link, generation, &key).await;
        }

        if operation.name == SESSION_CLOSE.name
            && let RouteKey::Session(ref sid) = key
        {
            self.finish_session_close(&link, sid).await;
        }

        Answered::encode(&context, &result)
    }

    async fn finish_page_lend(
        self: &Arc<Self>,
        link: &Arc<BrowserHostLink>,
        generation: calls::TransportGeneration,
        lent_ids: Option<remote_sessions::InternedLend>,
        lent_page_id: Option<String>,
        attach_reservation: Option<AttachReservation>,
        attach_signal_rx: Option<watch::Receiver<AttachLeaseSignal>>,
    ) -> Result<(), CallError> {
        let mut pending_lend = lent_ids.as_ref().and_then(|lent| {
            lent.mapped.then(|| {
                PendingRemoteLendGuard::arm(
                    self,
                    link.link_id,
                    generation,
                    lent.local_eid.clone(),
                    lent.remote_eid.clone(),
                )
            })
        });
        if let Some(ref res) = attach_reservation
            && let Some(commit) = res.take_commit()
            && let Err(error) = commit.await
        {
            drop(pending_lend);
            if let Some(ref lent) = lent_ids {
                {
                    let calls = link.calls.lock();
                    let mut lends = link.lends.lock();
                    if calls.is_generation_ready(generation)
                        && !lends.is_generation_lost(generation)
                        && !link.shutdown.is_cancelled()
                        && !link.tracker.is_closed()
                        && !link.tracker.is_offline()
                    {
                        lends.mark_closed(lent.remote_eid.clone());
                    }
                }
                let close_params = json!({ "cdp_endpoint_id": lent.remote_eid });
                let _ = link
                    .call_for_generation(
                        generation,
                        CDP_ENDPOINT_CLOSE.name,
                        close_params,
                        CancellationToken::new(),
                    )
                    .await;
            }
            return Err(CallError::new(
                &goodfetch_protocol::run::RUN_STATE_UNAVAILABLE,
                format!("Could not commit lent Session reservation: {error}"),
                &json!({}),
            ));
        }
        let registered = if let Some(lent) = lent_ids {
            let pid = lent_page_id.unwrap_or_default();
            let registered = link
                .register_remote_lend(
                    lent.local_eid,
                    lent.remote_eid,
                    pid,
                    attach_reservation,
                    attach_signal_rx,
                    generation,
                )
                .await;
            if registered {
                if let Some(ref mut guard) = pending_lend {
                    guard.disarm();
                }
            } else {
                drop(pending_lend);
            }
            registered
        } else {
            false
        };
        if registered {
            link.tracker
                .begin_lent_if(|| {
                    let calls = link.calls.lock();
                    let lends = link.lends.lock();
                    !link.shutdown.is_cancelled()
                        && !link.tracker.is_closed()
                        && !link.tracker.is_offline()
                        && calls.is_generation_ready(generation)
                        && !lends.is_generation_lost(generation)
                        && !lends.open.is_empty()
                })
                .await;
        }
        Ok(())
    }

    async fn finish_cdp_endpoint_close(
        link: &Arc<BrowserHostLink>,
        generation: calls::TransportGeneration,
        key: &RouteKey,
    ) {
        let removed = if let RouteKey::Lend(eid) = key {
            let calls = link.calls.lock();
            let mut lends = link.lends.lock();
            if calls.is_generation_ready(generation) && !lends.is_generation_lost(generation) {
                let open = lends.open.remove(&eid.0);
                if let Some(ref open) = open {
                    lends.mark_closed(open.remote_cdp_endpoint_id.clone());
                }
                open
            } else {
                None
            }
        } else {
            None
        };
        link.tracker
            .end_lent_if(|| {
                let calls = link.calls.lock();
                let lends = link.lends.lock();
                !link.shutdown.is_cancelled()
                    && calls.is_generation_ready(generation)
                    && !lends.is_generation_lost(generation)
                    && lends.open.is_empty()
            })
            .await;
        if let Some(open) = removed {
            open.stop_forwarder.cancel();
            link.record_remote_attach_cut(
                &open.cdp_endpoint_id,
                &open.page_id,
                &open.session_id,
                open.work_item_id.as_deref(),
                AttachCutReason::Closed,
            )
            .await;
        }
    }

    async fn finish_session_close(&self, link: &Arc<BrowserHostLink>, sid: &SessionId) {
        {
            let mut state = self.lock_state();
            let state = &mut *state;
            state.sessions.remove(sid);
            state
                .closed_sessions
                .insert(sid.clone(), link.run_id.clone());
            if let Some(links) = state.run_links.get_mut(&link.run_id) {
                links.retain(|l| !Arc::ptr_eq(l, link));
            }
            state.pages.retain(|pid, (l, _)| {
                if Arc::ptr_eq(l, link) {
                    state.closed_pages.insert(pid.clone(), link.run_id.clone());
                    false
                } else {
                    true
                }
            });
            state
                .page_leases
                .retain(|pid, _| state.pages.contains_key(pid));
            state.routes.retain(|_, (l, _)| !Arc::ptr_eq(l, link));
            state.dialogs.retain(|_, (l, _)| !Arc::ptr_eq(l, link));
            state.cdp_sessions.retain(|_, (l, _)| !Arc::ptr_eq(l, link));
            state.lends.retain(|_, (l, _, _)| !Arc::ptr_eq(l, link));
            if let Some(DefaultSession::Open(default_link)) =
                state.default_sessions.get(&link.run_id)
                && Arc::ptr_eq(default_link, link)
            {
                state
                    .default_sessions
                    .insert(link.run_id.clone(), DefaultSession::Closed(sid.clone()));
            }
        }
        if let Some(position) = session_position(sid)
            && let Err(error) = link
                .run_state
                .write(move |connection| crate::sessions::mark_session_closed(connection, position))
                .await
        {
            tracing::warn!(
                run_id = %link.run_id,
                session_id = %sid.0,
                %error,
                "remote Session close could not be persisted to run state"
            );
        }
        link.finish_and_close().await;
        self.lock_state()
            .prune_remote_maps(&BTreeSet::from([link.link_id]));
    }
}

/// Reads `browser.host` from `run`'s resolved settings, if configured.
pub(crate) fn browser_host_of(run: &RunParts) -> Result<Option<BrowserHostSetting>, CallError> {
    let Some(settings) = run.identity.settings() else {
        return Ok(None);
    };
    let value = settings.resolved().value(&BROWSER_HOST);
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|error| unreachable_error(format!("invalid `browser.host` setting: {error}")))
}

/// Refuses `egress.local_addresses` on a Browser host Session (ADR 0044; issue 638).
fn refuse_local_addresses(run: &RunParts) -> Result<(), CallError> {
    let Some(settings) = run.identity.settings() else {
        return Ok(());
    };
    let value = settings.resolved().value(&EGRESS_LOCAL_ADDRESSES);
    if value.is_null() {
        return Ok(());
    }
    let entry = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    Err(Unavailable {
        entry,
        failure: LocalAddressFailure::NotLaunchedHere,
    }
    .into())
}

/// Resolves the authentication token for `config` from `token_file` or a
/// `SecretReference` (`token`).
pub(super) async fn resolve_token(
    run: &RunParts,
    config: &BrowserHostSetting,
) -> Result<String, CallError> {
    if let Some(path) = &config.token_file {
        let path_buf = std::path::PathBuf::from(path);
        let text = run
            .identity
            .owner()
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "reading the Browser host token file once per Session on the blocking policy (ADR 0059)"
                )]
                std::fs::read_to_string(&path_buf)
            })
            .await
            .map_err(|error| {
                unreachable_error(format!(
                    "could not read Browser host token file `{path}`: {error}"
                ))
            })?;
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return Err(unreachable_error(format!(
                "Browser host token file `{path}` is empty"
            )));
        }
        return Ok(trimmed);
    }
    if let Some(reference) = &config.token {
        let parsed = SecretReference::parse(reference)
            .map_err(|error| unreachable_error(format!("invalid token reference: {error}")))?;
        let resolved = run
            .keys
            .secrets()
            .resolve(
                &parsed,
                &Purpose {
                    placeholder: BROWSER_HOST.name,
                    domain: None,
                    domains: &[],
                    layer: Some(SettingsLayer::Run),
                    run_id: Some(run.identity.id()),
                },
            )
            .await
            .map_err(|error| goodfetch_engine::secrets::secret_error(&error))?;
        return Ok(resolved.expose_secret().to_owned());
    }
    Err(unreachable_error(
        "`browser.host` has neither `token_file` nor `token`",
    ))
}

/// Collects every non-default Run-scoped setting from `settings` except
/// `browser.host` itself (so the Browser host runs the browser locally instead
/// of recursing).
pub(super) fn forwardable_settings(settings: Option<&RunSettings>) -> Map<String, Value> {
    let Some(settings) = settings else {
        return Map::new();
    };
    let resolved = settings.resolved();
    let mut nested = Map::new();
    for module in goodfetch_protocol::entries::MODULES {
        if Product::of_module(module.defined_in) != Product::Collie {
            continue;
        }
        for setting in module.settings {
            if setting.name == BROWSER_HOST.name {
                continue;
            }
            if !goodfetch_protocol::setting_scopes::of(setting).contains(&SettingScope::Run) {
                continue;
            }
            let Some(effective) = resolved.effective(setting) else {
                continue;
            };
            if effective.layer == SettingsLayer::Default {
                continue;
            }
            insert_nested(&mut nested, setting.name, effective.value.clone());
        }
    }
    nested
}

fn insert_nested(root: &mut Map<String, Value>, key: &str, value: Value) {
    let mut parts = key.split('.').peekable();
    let mut current = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_owned(), value);
            return;
        }
        let next = current
            .entry(part.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !next.is_object() {
            *next = Value::Object(Map::new());
        }
        current = next
            .as_object_mut()
            .expect("invariant: ensured object above");
    }
}

pub(super) fn cancelled_by_client() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

pub(super) fn unreachable_error(message: impl Into<String>) -> CallError {
    CallError::new(
        &BROWSER_HOST_UNREACHABLE,
        message,
        &json!({
            "fix": "Ensure the Browser host is running and reachable at `browser.host.address` with the matching token.",
        }),
    )
}

/// Guard for a Browser host when `--allow-raw-cdp` is not set: refuses
/// `page.lend` and `page.new_cdp_session` with `capability_unavailable`
/// (ADRs 0022, 0085 and 0089; issue 754).
pub(crate) fn raw_cdp_disabled_guard() -> Guard {
    Arc::new(move |operation, _params, _read, _context| {
        let name = operation.name;
        if name != PAGE_LEND.name && name != PAGE_NEW_CDP_SESSION.name {
            return None;
        }
        Some(Box::pin(async move {
            Err(CallError::new(
                &CAPABILITY_UNAVAILABLE,
                format!(
                    "raw CDP access (`{name}`) on a hosted page requires starting `browser-host` with `--allow-raw-cdp` (ADRs 0022, 0085 and 0089)"
                ),
                &CapabilityUnavailableDetails {
                    key: name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "raw_cdp_disabled".to_owned(),
                    fix: "start `browser-host` with `--allow-raw-cdp` to enable raw CDP access"
                        .to_owned(),
                },
            ))
        }))
    })
}

/// Guard for a listening Browser host (`browser-host --listen`) enforcing that
/// it serves at most one Session (ADR 0022; issue 753).
pub(crate) fn single_session_guard() -> Guard {
    fn already_served() -> GuardFuture {
        Box::pin(async {
            Err(closed(
                Closed::Unspecified,
                "This Browser host serves one Session and has already served it.",
            ))
        })
    }

    let opened = Arc::new(AtomicUsize::new(0));
    let default_run: Arc<StdMutex<Option<RunId>>> = Arc::new(StdMutex::new(None));
    Arc::new(move |operation, params, _read, _context| {
        if operation.name != RUN_NEW_SESSION.name && operation.name != RUN_NEW_PAGE.name {
            return None;
        }
        let raw = params.json().to_owned();
        let opened = Arc::clone(&opened);
        let default_run = Arc::clone(&default_run);
        if operation.name == RUN_NEW_SESSION.name {
            if opened.fetch_add(1, Ordering::SeqCst) >= 1 {
                return Some(already_served());
            }
            return None;
        }
        let run_id = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("run_id").and_then(Value::as_str).map(str::to_owned))
            .and_then(|s| RunId::parse(&s).ok())?;
        let mut guard = default_run.lock();
        match &*guard {
            Some(existing) if existing == &run_id => None,
            Some(_) => Some(already_served()),
            None => {
                if opened.fetch_add(1, Ordering::SeqCst) >= 1 {
                    return Some(already_served());
                }
                *guard = Some(run_id);
                None
            }
        }
    })
}

/// Routes `run.new_page` or `run.new_session` to a Browser host whenever the
/// Run configures `browser.host`; returns `Ok(None)` when local.
pub(crate) async fn maybe_open_remote(
    remote: &Arc<RemoteSessions>,
    operation: &'static Operation,
    params: &impl Serialize,
    run_id: RunId,
    context: &CallContext,
) -> Result<Option<Value>, CallError> {
    let Ok(run) = context.runs().live(run_id.clone()).await else {
        return Ok(None);
    };
    if run.identity.is_strict_http() {
        return Err(goodfetch_engine::run::strict_http_browser_required(
            operation.name,
        ));
    }
    let Some(config) = browser_host_of(&run)? else {
        return Ok(None);
    };
    refuse_local_addresses(&run)?;

    let link = if operation.name == RUN_NEW_PAGE.name {
        remote.default_link(&run_id, &run, &config, context).await?
    } else {
        remote.connect_for_run(&run, &config, context).await?
    };

    link.wait_if_offline(context).await?;
    let permit = if operation.name == RUN_NEW_PAGE.name {
        link.admit_new_page(context).await?
    } else {
        None
    };

    let params_value = serde_json::to_value(params)
        .map_err(|error| CallError::protocol(ProtocolFailure::InternalError, error.to_string()))?;
    let page_attempt: Option<PageAttempt> = params_value
        .get("attempt")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    if let Some(saved_identity) = params_value.get("saved_identity").and_then(Value::as_str) {
        *link.allowed_saved_identity.lock() = Some(saved_identity.to_owned());
    }
    let mut result = match link
        .call(
            operation.name,
            params_value,
            context.child_cancellation(),
            Some(ForwardMeta::from_context(context)),
            Some(context),
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if operation.name == RUN_NEW_SESSION.name {
                {
                    let mut state = remote.lock_state();
                    if let Some(links) = state.run_links.get_mut(&run_id) {
                        links.retain(|l| !Arc::ptr_eq(l, &link));
                    }
                }
                link.finish_and_close().await;
            }
            return Err(error);
        }
    };
    let (new_position, local_page) = remote
        .register_and_translate_opened(
            &mut result,
            &link,
            PageOpening::from_attempt(page_attempt.as_ref()),
        )
        .await;
    if let Some(local_pid) = local_page {
        link.store_page_permit(local_pid, permit);
    }
    if let Some(position) = new_position {
        let is_default = operation.name == RUN_NEW_PAGE.name;
        if let Err(error) = run
            .state
            .write(move |connection| {
                crate::sessions::insert_remote_session(connection, position, is_default)
            })
            .await
        {
            tracing::warn!(
                run_id = %run.identity.id(),
                position,
                %error,
                "remote Session registration could not be persisted to run state"
            );
        }
    }
    Ok(Some(result))
}
