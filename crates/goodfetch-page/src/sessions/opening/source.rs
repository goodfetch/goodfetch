//! Session source validation, resolution, import (`state_file`, `cookie_header`,
//! `saved_identity`, `installed_browser`, `profile_directory`, `cdp_url`,
//! `running_browser`), re-import (`session.reimport_source`), and opening
//! warnings/audits (ADRs 0048, 0056; #735, #745, #747, #5212).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::browser_cache::PinnedArtifact;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::run::{session_source_policy, strict_http_browser_required};
use goodfetch_engine::settings::{
    RunSettings, SessionSourcePolicy, Values, check_session_source_policy,
};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::session::NewSessionParams;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SESSION_SOURCE, SettingsLayer};
use serde_json::json;

use super::settings::{NamedSource, no_certificate_exception_on};
use crate::approvals::{
    ApprovalAction, ApprovalWait, Approvals, SourceDomains, approval_action_for_source,
    caller_actor_label, record_login_audit, source_requires_approval,
};
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::CdpUrl;
use crate::cdp::carried::Carried;
use crate::consent::gpc::GpcPlan;
use crate::sessions::lifecycle::Source;
use crate::sessions::recovery_report::PersistContext;
use crate::sessions::{
    BorrowedTarget, ImportedSession, LoginAudit, OpenedSource, ResolvedSource, Sessions,
};

impl Sessions {
    /// Whether `session_id` was opened from a re-importable source
    /// (`state_file`, `cookie_header`, `saved_identity`, or
    /// `installed_browser`; ADR 0006, ticket #747).
    pub(crate) fn has_reimportable_source(&self, session_id: &SessionId) -> bool {
        self.index
            .session(session_id)
            .is_some_and(|open| open.reimport_source.is_some())
    }

    /// Re-imports fresh cookies and storage from the Session's source and
    /// applies them into the live browser context (Recovery ladder Step 2;
    /// ADR 0006, 0056, tickets #747 and #1079). Returns `Ok(false)` when the
    /// Session has no re-importable source. For a Client acting for a model,
    /// an Integration, or a Recipe run, waits in a `human_pause` for a
    /// person's `approve_reimport` before re-importing.
    pub(crate) async fn reimport_source(
        &self,
        session_id: &SessionId,
        page_id: Option<&PageId>,
        context: &CallContext,
    ) -> Result<bool, CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required("session.reimport_source"));
        }
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        let Some((source, layer)) = open.reimport_source.clone() else {
            return Ok(false);
        };
        let acting_for_model = context.acts_for_model();
        let is_recipe_run = open.run.identity.is_recipe_run();
        if acting_for_model || is_recipe_run {
            let domains = match &source {
                SessionSource::CookieHeader { domain, .. } => vec![domain.clone()],
                SessionSource::SavedIdentity { name } => {
                    crate::saved_identity::existing_identity_domains(name, context).await
                }
                other => other.domains().to_vec(),
            };
            self.approvals
                .wait_for_approval(ApprovalWait {
                    action: ApprovalAction::ReimportLogin {
                        session_id: session_id.clone(),
                        page_id: page_id.cloned(),
                        source_kind: source.kind(),
                        domains,
                        target: format!("Session `{}`", session_id.0),
                    },
                    actor: caller_actor_label(context, is_recipe_run),
                    run: Some(&open.run),
                    engine: context.engine(),
                    cancellation: context.child_cancellation(),
                })
                .await?;
        }
        let opened = open_validated_source(
            &open.run,
            source,
            layer,
            acting_for_model,
            &self.pins,
            context,
        )
        .await?;
        let Some(carried) = opened.carried() else {
            return Ok(false);
        };
        open.seat.restore_carried(carried).await?;
        {
            let mut saved = open.persistence.saved_state.lock().await;
            for (origin, items) in carried.storage_map() {
                if items.is_empty() {
                    continue;
                }
                let entry = saved.storage.entry(origin).or_default();
                for (key, value) in items {
                    if let Some((_, existing)) = entry.iter_mut().find(|(k, _)| k == &key) {
                        *existing = value;
                    } else {
                        entry.push((key, value));
                    }
                }
            }
            let mut merged = crate::cdp::carried::Carried::from_captured_storage(
                carried.clone(),
                saved
                    .storage
                    .iter()
                    .map(|(origin, items)| (origin.clone(), items.clone()))
                    .collect(),
            );
            merged.inherit_extra_storage_from(&saved.latest_observation);
            saved.latest_observation = merged;
        }
        let persist = PersistContext::without_input("session.reimport_source");
        self.capture_and_persist_session(&open, persist).await?;
        Ok(true)
    }
}

/// Checks a Session's own source against ADR 0056's `session.source` rules
/// (including Daemon-with-accounts, Operator policy `session.allowed_sources`,
/// and Browser host rules) while also rechecking any inherited Run source.
pub(super) fn checked_new_source(
    run: &Arc<BrowserRun>,
    params: &mut NewSessionParams,
    context: &CallContext,
) -> Result<Option<NamedSource>, CallError> {
    let own = params.source.take();
    let named = named_source(run, own, None, context);
    if let Some(named) = &named {
        let acting_for_model_or_recipe = named.acting_for_model || run.identity.is_recipe_run();
        if let Some(settings) = run.identity.settings() {
            let policy = session_source_policy(
                settings.resolved(),
                context,
                acting_for_model_or_recipe,
                false,
            );
            check_session_source_policy(&named.source, named.layer, &policy)
                .map_err(|error| settings_error(&error, context))?;
        } else {
            let policy = SessionSourcePolicy {
                daemon_with_accounts: context.serves_accounts()
                    || context.engine().in_group()
                    || (!context.is_daemon() && context.exposed()),
                allowed_sources: None,
                browser_host_served: false,
                require_cdp_url_domains: acting_for_model_or_recipe,
            };
            check_session_source_policy(&named.source, named.layer, &policy)
                .map_err(|error| settings_error(&error, context))?;
        }
    }
    Ok(named)
}

/// The Session source a Session of `run` opens from: `own`, the call's own
/// `source` when it gave one (`null` for a fresh Session), else the Run's
/// `session.source`; with who gave it: the layer, and whether a Client
/// acting for a model gave it or makes the call that opens it (O8 of the
/// deep review). None for a fresh Session.
#[expect(
    clippy::option_option,
    reason = "a setting's three states (ADR 0083): left out inherits, `null` clears, a value sets"
)]
pub(in crate::sessions) fn named_source(
    run: &Arc<BrowserRun>,
    own: Option<Option<SessionSource>>,
    source_origin: Option<crate::page_value::PooledSourceOrigin>,
    context: &CallContext,
) -> Option<NamedSource> {
    let opener_for_model = context.acts_for_model();
    match own {
        Some(own) => {
            let (layer, for_model) = source_origin.map_or((SettingsLayer::Run, false), |origin| {
                (origin.layer, origin.for_model)
            });
            own.map(|source| NamedSource {
                source,
                layer,
                acting_for_model: for_model || opener_for_model,
            })
        }
        None => run
            .identity
            .settings()
            .and_then(|settings| settings.resolved().effective(&SESSION_SOURCE))
            .and_then(|effective| {
                serde_json::from_value::<SessionSource>(effective.value.clone())
                    .ok()
                    .map(|source| NamedSource {
                        source,
                        layer: effective.layer,
                        acting_for_model: effective.for_model || opener_for_model,
                    })
            }),
    }
}

pub(super) fn reimportable_source(
    source: &SessionSource,
    layer: SettingsLayer,
) -> Option<(SessionSource, SettingsLayer)> {
    match source {
        SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. }
        | SessionSource::SavedIdentity { .. }
        | SessionSource::InstalledBrowser { .. } => Some((source.clone(), layer)),
        SessionSource::CdpUrl { .. }
        | SessionSource::RunningBrowser { .. }
        | SessionSource::ProfileDirectory { .. } => None,
    }
}

pub(in crate::sessions) async fn opening_source(
    run: &Arc<BrowserRun>,
    own: &Values,
    named: Option<NamedSource>,
    pins: &[PinnedArtifact],
    approvals: &Approvals,
    context: &CallContext,
) -> Result<ResolvedSource, CallError> {
    let Some(NamedSource {
        source,
        layer,
        acting_for_model,
    }) = named
    else {
        return Ok(ResolvedSource {
            opened: OpenedSource::Fresh,
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: None,
        });
    };
    let is_recipe_run = run.identity.is_recipe_run();
    precheck_source(run, own, &source, layer, acting_for_model).await?;
    let source_domains =
        SourceDomains::for_navigation(&source, acting_for_model || is_recipe_run).map(Arc::new);
    let login_audit = login_audit_for_source(&source, layer);
    let reimport_source = reimportable_source(&source, layer);
    if source_requires_approval(&source, layer, acting_for_model, is_recipe_run) {
        approvals
            .wait_for_approval(ApprovalWait {
                action: approval_action_for_source(&source, run.identity.id()),
                actor: caller_actor_label(context, is_recipe_run),
                run: Some(run),
                engine: context.engine(),
                cancellation: context.child_cancellation(),
            })
            .await?;
    }
    let source_for_gpc = source.clone();
    let opened = open_validated_source(run, source, layer, acting_for_model, pins, context).await?;
    let presented_browser = crate::consent::gpc::PresentedBrowser::of_source_and_saved(
        Some(&source_for_gpc),
        opened
            .saved_identity()
            .map(|saved| saved.browser_family.as_str()),
    );
    Ok(ResolvedSource {
        opened,
        source_domains,
        login_audit,
        presented_browser,
        reimport_source,
        source_layer: Some(layer),
    })
}

/// Resolves `named` into a Borrowed browser URL (if any) and the Session's
/// Global Privacy Control plan (ADR 0048).
pub(super) async fn opening_source_and_gpc(
    settings: &Values,
    run: &Arc<BrowserRun>,
    named: Option<NamedSource>,
    pins: &[PinnedArtifact],
    approvals: &Approvals,
    context: &CallContext,
) -> Result<(ResolvedSource, GpcPlan), CallError> {
    let resolved = opening_source(run, settings, named, pins, approvals, context).await?;
    let gpc = GpcPlan::of_presented(
        settings,
        run.identity.settings().map(RunSettings::resolved),
        resolved.presented_browser,
        resolved.opened.borrowed().is_some(),
    );
    Ok((resolved, gpc))
}

async fn precheck_source(
    run: &Arc<BrowserRun>,
    own: &Values,
    source: &SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> Result<(), CallError> {
    match source {
        SessionSource::CdpUrl { url, headers, .. } => {
            let cdp_url = CdpUrl {
                url: url.clone(),
                headers: headers.clone().unwrap_or_default(),
                origin: CdpUrlOrigin {
                    layer,
                    acting_for_model,
                },
                exclusive: false,
            };
            let _ = crate::cdp::borrowed::validate_cdp_url(run, &cdp_url).await?;
            no_certificate_exception_on(run, own, Source::Borrowed, source.kind())?;
            Ok(())
        }
        SessionSource::RunningBrowser { browser, .. } => {
            crate::cdp::running_browser::check_browser_supported(*browser)?;
            no_certificate_exception_on(run, own, Source::Borrowed, source.kind())?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn login_audit_for_source(source: &SessionSource, layer: SettingsLayer) -> Option<LoginAudit> {
    let domains: Vec<String> = match source {
        SessionSource::CookieHeader { domain, .. } => vec![domain.clone()],
        other => other.domains().to_vec(),
    };
    let kind = match source {
        SessionSource::RunningBrowser { .. } | SessionSource::CdpUrl { .. } => {
            &goodfetch_protocol::page::session::LOGIN_BORROWED
        }
        SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. }
        | SessionSource::InstalledBrowser { .. }
        | SessionSource::ProfileDirectory { .. } => {
            &goodfetch_protocol::page::session::LOGIN_IMPORTED
        }
        SessionSource::SavedIdentity { .. } => return None,
    };
    Some(LoginAudit {
        kind,
        source_kind: source.kind(),
        layer,
        domains,
    })
}

async fn open_validated_source(
    run: &Arc<BrowserRun>,
    source: SessionSource,
    layer: SettingsLayer,
    acting_for_model: bool,
    pins: &[PinnedArtifact],
    context: &CallContext,
) -> Result<OpenedSource, CallError> {
    match source {
        SessionSource::SavedIdentity { name } => {
            let loaded =
                crate::saved_identity::load_for_session(&name, run.identity.id(), context).await?;
            Ok(OpenedSource::SavedIdentity(Box::new(loaded)))
        }
        SessionSource::CdpUrl {
            url,
            headers,
            exclusive,
            ..
        } => Ok(open_cdp_url_source(
            run,
            url,
            headers,
            exclusive,
            layer,
            acting_for_model,
        )),
        SessionSource::RunningBrowser { browser, path, .. } => {
            open_running_browser(run, browser, path, layer, acting_for_model).await
        }
        source @ SessionSource::StateFile { .. } => Ok(OpenedSource::Carried(
            import_state_file(run, source, layer, context).await?,
        )),
        SessionSource::CookieHeader { header, domain } => {
            let imported =
                crate::state_import::parse_cookie_header(&header, &domain).map_err(|error| {
                    CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
                })?;
            Ok(OpenedSource::Carried(Carried::from_imported(imported)))
        }
        SessionSource::InstalledBrowser {
            browser,
            chromium_profile,
            domains,
            path,
            executable,
        } => {
            open_installed_browser(
                run,
                crate::cdp::import::ChromiumImportRequest {
                    browser,
                    path: path.map(std::path::PathBuf::from),
                    chromium_profile,
                    executable: executable.map(std::path::PathBuf::from),
                    domains,
                    layer,
                },
                pins,
                context,
            )
            .await
        }
        SessionSource::ProfileDirectory {
            path,
            browser,
            chromium_profile,
            ..
        } => open_profile_directory(run, path, browser, chromium_profile, layer, pins).await,
    }
}

async fn open_profile_directory(
    run: &Arc<BrowserRun>,
    path: String,
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    chromium_profile: Option<String>,
    layer: SettingsLayer,
    pins: &[PinnedArtifact],
) -> Result<OpenedSource, CallError> {
    let roots = run.engine.browser_roots();
    let browser_major = crate::cdp::import::profile_browser_major(
        pins,
        browser,
        Arc::clone(&roots),
        run.identity.owner(),
        &run.identity.clock(),
    )
    .await;
    let profile = run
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
        .await?;
    Ok(OpenedSource::ProfileDirectory(profile))
}

fn open_cdp_url_source(
    run: &BrowserRun,
    url: String,
    headers: Option<BTreeMap<String, String>>,
    exclusive: Option<bool>,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> OpenedSource {
    let is_exclusive = cdp_url_is_exclusive(
        layer,
        exclusive,
        acting_for_model,
        run.identity.is_recipe_run(),
    );
    OpenedSource::Borrowed(BorrowedTarget {
        cdp_url: CdpUrl {
            url,
            headers: headers.unwrap_or_default(),
            origin: CdpUrlOrigin {
                layer,
                acting_for_model,
            },
            exclusive: is_exclusive,
        },
        running_browser_key: None,
        source_kind: "cdp_url",
    })
}

/// Whether a `cdp_url` Session source is driven by the engine alone
/// (ADR 0056): operator-configured layers default exclusive, Recipes are
/// always shared, and run/project layers honour `exclusive: true` only for
/// the program's own code (`!acting_for_model && !is_recipe_run`).
pub(in crate::sessions) fn cdp_url_is_exclusive(
    layer: SettingsLayer,
    exclusive: Option<bool>,
    acting_for_model: bool,
    is_recipe_run: bool,
) -> bool {
    match layer {
        SettingsLayer::OperatorPolicy
        | SettingsLayer::UserConfiguration
        | SettingsLayer::GroupMember => exclusive.unwrap_or(true),
        SettingsLayer::Recipe => false,
        SettingsLayer::ProjectConfiguration | SettingsLayer::Run | SettingsLayer::Default => {
            exclusive.unwrap_or(false) && !acting_for_model && !is_recipe_run
        }
    }
}

async fn open_running_browser(
    run: &Arc<BrowserRun>,
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    path: Option<String>,
    layer: SettingsLayer,
    acting_for_model: bool,
) -> Result<OpenedSource, CallError> {
    let launch_deadline = Deadline::of_resolved(
        run.identity.settings().map(RunSettings::resolved),
        &goodfetch_protocol::settings::TIMEOUT_LAUNCH,
    )
    .duration();
    let discovered = crate::cdp::running_browser::discover(
        crate::cdp::running_browser::RunningBrowserRequest {
            browser,
            path: path.map(std::path::PathBuf::from),
            origin: CdpUrlOrigin {
                layer,
                acting_for_model,
            },
        },
        launch_deadline,
        run.identity.owner().child_token(),
        run.identity.owner(),
        run.engine.browser_roots(),
    )
    .await?;
    Ok(OpenedSource::Borrowed(BorrowedTarget {
        cdp_url: discovered.cdp_url,
        running_browser_key: Some(discovered.data_dir),
        source_kind: "running_browser",
    }))
}

async fn open_installed_browser(
    run: &Arc<BrowserRun>,
    request: crate::cdp::import::ChromiumImportRequest,
    pins: &[PinnedArtifact],
    context: &CallContext,
) -> Result<OpenedSource, CallError> {
    let mut outcome = crate::cdp::import::read_chromium_browser(
        request,
        run.identity.owner(),
        run.identity.metrics().counted_work().clone(),
        context.engine(),
    )
    .await?;
    if let Some(mismatch) = crate::cdp::import::family_mismatch_warning(
        outcome.source_family,
        crate::cdp::import::running_browser_family(pins),
    ) {
        outcome.warnings.push(mismatch);
    }
    let machine_binding =
        context.runs().machine().await.map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
    Ok(OpenedSource::Imported(Box::new(ImportedSession {
        carried: Carried::from_imported(outcome.state),
        locale: outcome.locale,
        timezone_id: outcome.timezone_id,
        machine_binding,
        warnings: outcome.warnings,
    })))
}

/// Reads a `state_file` on the Run's blocking pool, enforcing the 32 MiB cap
/// without a TOCTOU `metadata().len()` race.
fn read_state_file_blocking(path: &str) -> Result<Vec<u8>, String> {
    goodfetch_engine::hostile_input::read_file_capped_blocking(
        std::path::Path::new(path),
        crate::state_import::MAX_STATE_FILE_BYTES as u64,
    )
}

async fn load_state_file_bytes(
    run: &Arc<BrowserRun>,
    path: Option<String>,
    upload: Option<String>,
) -> Result<Vec<u8>, CallError> {
    match (path, upload) {
        (Some(path), None) => run
            .identity
            .owner()
            .blocking(move || read_state_file_blocking(&path))
            .await
            .map_err(|message| CallError::protocol(ProtocolFailure::InvalidParams, message)),
        (None, Some(body)) => {
            if body.len() > crate::state_import::MAX_STATE_FILE_BYTES {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "uploaded `state_file` exceeds maximum size of {} bytes",
                        crate::state_import::MAX_STATE_FILE_BYTES
                    ),
                ));
            }
            Ok(body.into_bytes())
        }
        _ => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`state_file` requires either `path` or `upload`, not both",
        )),
    }
}

/// Reads and imports a `state_file` Session source into [`Carried`] without
/// keeping any copy of the source file on disk (ADR 0056; ticket #735).
async fn import_state_file(
    run: &Arc<BrowserRun>,
    source: SessionSource,
    layer: SettingsLayer,
    context: &CallContext,
) -> Result<Carried, CallError> {
    use goodfetch_engine::audit::Origin;
    use goodfetch_engine::secrets::secret_error;
    use goodfetch_engine::session_bundle::IMPORT_LIMITS;
    use goodfetch_engine::session_transfer::{TransferError, import as import_bundle};
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::secret_reference::SecretReference;
    use goodfetch_protocol::settings::session_source::StateFileFormat;

    let SessionSource::StateFile {
        path,
        upload,
        format,
        key,
        domains,
    } = source
    else {
        unreachable!("invariant: import_state_file called only on SessionSource::StateFile");
    };
    let bytes = load_state_file_bytes(run, path, upload).await?;

    let detected = format.unwrap_or_else(|| crate::state_import::detect_format(&bytes));
    let imported = match detected {
        StateFileFormat::StorageState => {
            crate::state_import::parse_storage_state(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::CookiesTxt => {
            crate::state_import::parse_cookies_txt(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::CdpCookies => {
            crate::state_import::parse_cdp_cookies(&bytes).map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        }
        StateFileFormat::SessionExport => {
            let Some(key_str) = key else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "a `session_export` state_file requires `key` naming the age identity or passphrase Secret reference",
                ));
            };
            let reference = SecretReference::parse(&key_str).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("state_file `key` is not a valid Secret reference: {error}"),
                )
            })?;
            let origin = Origin {
                actor: Actor::ClientSurface {
                    surface: context.surface(),
                },
                surface: Some(context.surface()),
                layer: Some(layer),
                run_id: Some(run.identity.id().clone()),
            };
            let export = import_bundle(
                bytes,
                &reference,
                IMPORT_LIMITS,
                &origin,
                run.keys.secrets(),
            )
            .await
            .map_err(|error| match error {
                TransferError::Secret(secret) => secret_error(&secret),
                TransferError::Open(open) => open.to_call_error(),
                TransferError::Unrecorded { source, .. } => CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("could not record session_imported in the Audit log: {source}"),
                ),
            })?;
            if let Some(identity) = &export.identity
                && let Some(bound) = identity.machine_binding.as_deref()
            {
                let has_proxy = run.identity.settings().is_some_and(|s| {
                    s.resolved()
                        .get::<Option<&str>>(&goodfetch_protocol::page::proxy::PROXY_SERVER)
                        .is_some()
                        || s.resolved()
                            .get::<Option<&str>>(&goodfetch_protocol::page::proxy::PROXY_PROVIDER)
                            .is_some()
                });
                crate::saved_identity::check_machine_binding(
                    Some(bound),
                    has_proxy,
                    run.identity.id(),
                    context,
                )
                .await?;
            }
            crate::state_import::from_session_export(export)
        }
    };
    let filtered = crate::state_import::filter_domains(imported, domains.as_deref().unwrap_or(&[]));
    Ok(Carried::from_imported(filtered))
}

pub(super) async fn audit_opened_source(
    login_audit: Option<&LoginAudit>,
    run: &BrowserRun,
    session: &SessionId,
    context: &CallContext,
) {
    let Some(audit) = login_audit else {
        return;
    };
    let details = json!({
        "session_id": session,
        "source_kind": audit.source_kind,
        "domains": audit.domains,
    });
    record_login_audit(
        context,
        Some(run.identity.id().clone()),
        Some(audit.layer),
        audit.kind,
        details,
    )
    .await;
}

/// Records any ADR 0056 import warnings (device-bound sessions excluded,
/// probe unavailable, or running browser family differing from the source) in
/// `run`'s report.
pub(super) async fn warn_import(
    run: &BrowserRun,
    session: &SessionId,
    opened: &OpenedSource,
    pins: &[PinnedArtifact],
) {
    for warning in opened.import_warnings(pins) {
        if let Err(error) = run
            .warnings
            .warn_once(warning.to_run_warning(session))
            .await
        {
            tracing::warn!(%error, code = warning.code, "the import warning was not kept");
        }
    }
}

/// Records the `gpc_forced` warning in `run`'s report when `gpc` degrades
/// consistency or runs header-only on a Borrowed browser (ADR 0048).
pub(super) async fn warn_gpc(run: &BrowserRun, session: &SessionId, gpc: GpcPlan) {
    let Some(warning) = gpc.warning() else {
        return;
    };
    if let Err(error) = run
        .warnings
        .warn_once(warning.to_run_warning(session))
        .await
    {
        tracing::warn!(%error, "the warning for `consent.gpc: on` was not kept");
    }
}
