//! Session infrastructure setup helpers: proxy, egress relay, signing,
//! fingerprinting, human input, seat placement, interception construction,
//! and egress provenance marking (ADRs 0021, 0042, 0044, 0045, 0046, 0056,
//! 0129; #5212).

use std::sync::Arc;

use goodfetch_engine::ledger::ChargeError;
use goodfetch_engine::request_signing::{KeyError, RequestSigner};
use goodfetch_engine::response_cache::Caching;
use goodfetch_engine::runs;
use goodfetch_engine::secrets::{Purpose, secret_error};
use goodfetch_engine::settings::{RunSettings, SettingsError, Values, value_as};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::{CALLER, CallContext, CallError};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::connection::{CancelledBy, ClosedValue};
use goodfetch_protocol::page::access_mode::{IDENTIFIED_SIGNATURE_AGENT, IDENTIFIED_SIGNING_KEY};
use goodfetch_protocol::page::proxy::PROXY_PROVIDER;
use goodfetch_protocol::page::{BROWSER_HEADLESS, SessionId};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SettingsLayer,
};
use goodfetch_protocol::usage::PROXY_BYTES;
use serde_json::json;
use tokio::sync::OnceCell;

use crate::access_mode::{
    BrowserFamily, Refusal, SessionIdentityPlan, SessionSettings, SigningPlan,
};
use crate::approvals::{Approvals, SourceDomains, caller_actor_label};
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::{CdpUrl, resolve_of};
use crate::cdp::carried::Carried;
use crate::cdp::driver::SessionEgress;
use crate::cdp::launch::{LaunchMode, Window};
use crate::consent::gpc::GpcPlan;
use crate::egress_relay::{self, EgressRelay};
use crate::emulation::SessionEmulation;
use crate::errors::cancelled;
use crate::fingerprint_method::FingerprintPlan;
use crate::human_input;
use crate::interception::{HeldBrowser, Lookups, SessionInterception};
use crate::pool::{BrowserPlacement, LocalFailure, Placement, Pool, Seat, SeatPlacement};
use crate::proxy::{Opening, SessionProxy};
use crate::sessions::lifecycle::{SessionEffect, SessionEvent};
use crate::sessions::{
    BorrowedTarget, EGRESS_RELAY, INTERCEPTION_ONLY, ResolvedSource, Session,
    SessionIdentityContext, SessionIdentityInit, Sessions, proxy_run, relay_run, session_id,
    unavailable, unavailable_state,
};
use crate::trace;

pub(super) struct SessionInterceptionParams<'a> {
    pub(super) session: &'a SessionId,
    pub(super) run: &'a Arc<BrowserRun>,
    pub(super) borrowed: Option<&'a BorrowedTarget>,
    pub(super) relayed: bool,
    pub(super) signing: Option<Arc<RequestSigner>>,
    pub(super) send_gpc_header: bool,
    pub(super) identified: bool,
    pub(super) own_settings: Values,
    pub(super) source_domains: Option<Arc<SourceDomains>>,
    pub(super) saved_identity_name: Option<&'a str>,
    pub(super) approvals: Option<(&'a Approvals, &'a CallContext)>,
    pub(super) proxy: Option<&'a SessionProxy>,
    pub(super) fingerprint: Option<&'a FingerprintPlan>,
    pub(super) emulation: &'a SessionEmulation,
}

pub(super) struct RelayOwner<'a> {
    pub(super) run: &'a Arc<BrowserRun>,
    pub(super) tasks: &'a TaskStarter,
}

/// The Fingerprint method a Session of `run`, opening as `plan` says with
/// its `own` settings, masks its pages with, if it does: with the Identity
/// profile `seed` draws from its narrowing of its browser family's
/// population on the machine's operating system (#913), none when it
/// generates none. The population is read on one of the Run's blocking
/// threads.
///
/// # Errors
///
/// `identity_outside_population` naming the `stealth.identity.*` key, in
/// the layer that set it, whose values the population draws no browser
/// from.
pub(super) async fn fingerprint_of(
    run: &Arc<BrowserRun>,
    own: &Values,
    plan: &SessionIdentityPlan,
    seed: IdentitySeed,
    saved_narrowing: Option<&goodfetch_engine::saved_identities::SavedIdentityNarrowing>,
    context: &CallContext,
) -> Result<Option<FingerprintPlan>, CallError> {
    let identity = match plan.narrowing() {
        Some(narrowing) => {
            let saved = saved_narrowing.cloned();
            let regenerate_saved = saved.is_some()
                && plan
                    .profile
                    .as_ref()
                    .is_some_and(|profile| profile.generated_identity);
            let family = plan
                .profile
                .as_ref()
                .map_or(goodfetch_identity_profile::EngineFamily::Chromium, |p| {
                    p.family
                });
            run.identity
                .owner()
                .blocking(move || match (regenerate_saved, saved) {
                    (true, Some(saved)) => {
                        crate::identity_binding::regenerate_from_saved(seed, family, &saved)
                            .map(Some)
                    }
                    _ => narrowing.identity(seed),
                })
                .await
                .map_err(|error| {
                    let settings = SessionSettings::new(
                        own,
                        run.identity.settings().map(RunSettings::resolved),
                    );
                    Refusal::outside_population(&settings, &error).call_error(context)
                })?
        }
        None => None,
    };
    Ok(FingerprintPlan::of(plan, identity))
}

/// Builds a [`RequestSigner`] for `run` from `plan`, resolving its Secret
/// reference once for the Session (so a rotated key is the next Session's),
/// validating its Ed25519 JWK and `identified.signature_agent`, and drawing
/// nonces from the Run's `Entropy` (ADR 0045; issues 1551 and 2497).
///
/// # Errors
///
/// The Secret provider's own error when the reference cannot be resolved, and
/// `setting_invalid` naming the setting (never its value) when the key or
/// agent cannot sign.
///
/// # Cancel safety
///
/// Dropping the future stops resolving the secret and leaves no Session state
/// mutated.
pub async fn open_signing_plan(
    run: &Arc<BrowserRun>,
    plan: &SigningPlan,
    context: &CallContext,
) -> Result<Arc<RequestSigner>, CallError> {
    let purpose = Purpose {
        placeholder: IDENTIFIED_SIGNING_KEY.name,
        domain: None,
        domains: &[],
        layer: Some(plan.layer),
        run_id: Some(run.identity.id()),
    };
    let key = run
        .keys
        .secrets()
        .resolve(&plan.key, &purpose)
        .await
        .map_err(|error| secret_error(&error))?;
    let signer = RequestSigner::new(&key, &plan.agent, plan.profile, run.entropy.fork().await)
        .map_err(|error| {
            let setting = match error {
                KeyError::BadAgent => &IDENTIFIED_SIGNATURE_AGENT,
                KeyError::NotJwk
                | KeyError::NotEd25519
                | KeyError::BadPrivateKey
                | KeyError::MismatchedPublicKey => &IDENTIFIED_SIGNING_KEY,
            };
            settings_error(
                &SettingsError::Invalid {
                    key: setting.name.to_owned(),
                    layer: Some(plan.layer),
                    reason: error.to_string(),
                },
                context,
            )
        })?;
    Ok(Arc::new(signer))
}

pub(super) async fn open_signing(
    run: &Arc<BrowserRun>,
    plan: Option<&SigningPlan>,
    context: &CallContext,
) -> Result<Option<Arc<RequestSigner>>, CallError> {
    let Some(plan) = plan else {
        return Ok(None);
    };
    open_signing_plan(run, plan, context).await.map(Some)
}

pub(super) fn requested_proxy_provider(run: &BrowserRun, own: &Values) -> Option<String> {
    if let Some(value) = own.get(PROXY_PROVIDER.name) {
        return value.as_str().map(str::to_owned);
    }
    run.identity
        .settings()
        .and_then(|settings| settings.resolved().get::<Option<&str>>(&PROXY_PROVIDER))
        .map(str::to_owned)
}

pub(super) fn has_configured_proxy_kind(run: &BrowserRun, own: &Values) -> bool {
    use goodfetch_protocol::page::proxy::PROXY_KIND;
    if let Some(value) = own.get(PROXY_KIND.name) {
        return !value.is_null();
    }
    run.identity
        .settings()
        .and_then(|settings| settings.resolved().get::<Option<&str>>(&PROXY_KIND))
        .is_some()
}

/// The proxy a Session of `run` opens with: the one its own settings `own`
/// name, beneath the Run's, within the Run's locks and each key's
/// authority, or the Run's. Its tasks are `tasks`', the Session's owner's.
pub(super) async fn open_proxy(
    (run, tasks): (&Arc<BrowserRun>, &TaskStarter),
    own: &Values,
    context: &CallContext,
    position: u32,
    proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
    sticky_session: Option<&str>,
) -> Result<Option<Arc<SessionProxy>>, CallError> {
    let Some(settings) = run.identity.settings() else {
        return match own.keys().next() {
            Some(key) => Err(settings_error(
                &SettingsError::NotApplicable {
                    key: key.to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "start the Run with its settings".to_owned(),
                },
                context,
            )),
            None => Ok(None),
        };
    };
    let resolved = if own.is_empty() {
        settings.resolved().clone()
    } else {
        settings
            .resolved()
            .beneath(own)
            .map_err(|error| settings_error(&error, context))?
    };
    // A Proxy provider's price must be in the currency of each currency
    // Limit on `proxy_bytes` that holds the Run (ADR 0101).
    let currencies = if resolved.get::<Option<&str>>(&PROXY_PROVIDER).is_none() {
        Vec::new()
    } else {
        runs::usage(&run.charging, &run.state)
            .await
            .map_err(|error| match error {
                ChargeError::State(error) => unavailable_state(run, &error, context),
                ChargeError::Refused(error) => unavailable(run, &error, context),
            })?
            .limits
            .into_iter()
            .filter(|limit| limit.usage_kind == PROXY_BYTES)
            .filter_map(|limit| limit.currency)
            .collect()
    };
    let session = session_id(run.identity.id(), position);
    let opening = Opening {
        session: &session,
        ordinal: u64::from(position),
        currencies: &currencies,
        proxy_kind,
    };
    Ok(
        SessionProxy::open_with_sticky(&resolved, &proxy_run(run, tasks), &opening, sticky_session)
            .await?
            .map(Arc::new),
    )
}

/// Refuses a proxy under a Borrowed browser: no proxy can be put under a
/// browser that is already running (ADR 0056).
pub(super) fn no_proxy_under(
    borrowed: Option<&BorrowedTarget>,
    proxy: Option<&SessionProxy>,
) -> Result<(), CallError> {
    let (Some(target), Some(_)) = (borrowed, proxy) else {
        return Ok(());
    };
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "A Session on the Borrowed browser at {} takes no `proxy.*`: no proxy can be put under a browser that is already running. Leave the `proxy.*` keys unset for it.",
            target.cdp_url.address()
        ),
        &CapabilityUnavailableDetails {
            key: SESSION_SOURCE.name.to_owned(),
            layer: target.cdp_url.origin.layer,
            kind: target.source_kind.to_owned(),
            fix: "leave the `proxy.*` keys unset".to_owned(),
        },
    ))
}

/// Records in its Run's Provenance, once, how the network of the Session
/// `session` is held: through its egress relay, at the relay's loopback
/// address, which checks the address each connection uses; or, on a
/// Borrowed browser or with no relay, by interception alone, the browser
/// resolving each request's host itself, so an answer that changes after
/// the engine's check (DNS rebinding) reaches the browser (ADR 0056).
///
/// # Cancel safety
///
/// Dropping the future may lose the entry.
pub(in crate::sessions) async fn mark_egress(open: &Session, session: &SessionId) {
    open.egress_marked
        .get_or_init(|| async {
            let entry = match &open.relay {
                Some(relay) => {
                    let mut entry = json!({
                        "action": EGRESS_RELAY,
                        "session_id": session,
                        "egress": EGRESS_RELAY,
                        "address": relay.endpoint().address.to_string(),
                    });
                    if let Some(local) = relay.local_addresses() {
                        entry["local_addresses"] = json!({
                            "ipv4": local.ipv4.map(|address| address.to_string()),
                            "ipv6": local.ipv6.map(|address| address.to_string()),
                        });
                    }
                    entry
                }
                None => json!({
                    "action": INTERCEPTION_ONLY,
                    "session_id": session,
                    "egress": INTERCEPTION_ONLY,
                    "gap": "dns_rebinding",
                }),
            };
            trace::provenance(&open.run.trace, entry).await;
        })
        .await;
}

/// Records egress, Fingerprint method and human-like input choices for an
/// opened Session.
pub(super) async fn mark_opened_session(run: &BrowserRun, open: &Session, session: &SessionId) {
    mark_egress(open, session).await;
    if let Some(fingerprint) = &open.fingerprint {
        fingerprint.chosen(run, session).await;
    }
    if let Some(human_input) = &open.human_input {
        human_input.chosen(run, session).await;
    }
}

/// The human-like input plan of a `stealth` Session whose
/// `stealth.human_input` is on, loaded once per Run from the Browser cache
/// or falling back to the ghost-cursor port (ADRs 0035, 0140).
pub(super) async fn human_input_of(
    cell: &OnceCell<human_input::Plan>,
    run: &Arc<BrowserRun>,
    plan: &SessionIdentityPlan,
    context: &CallContext,
) -> Option<human_input::Plan> {
    if !plan
        .profile
        .as_ref()
        .is_some_and(|profile| profile.human_input)
    {
        return None;
    }
    let loaded = cell
        .get_or_init(|| async {
            let pinned_by = PinnedBy {
                product: context.identity().product,
                product_version: context.identity().product_version.clone(),
            };
            human_input::Plan::open(context.engine().home(), &run.identity, &pinned_by).await
        })
        .await;
    Some(loaded.clone())
}

/// Takes a seat in `pool`: a Borrowed seat when `borrowed` names a browser,
/// else a pooled seat under `placement`, `egress`, and `emulation`.
pub(super) fn open_seat(
    pool: &Pool,
    borrowed: Option<&BorrowedTarget>,
    carried: Option<&Carried>,
    placement: SeatPlacement,
    egress: SessionEgress,
    emulation: SessionEmulation,
    tasks: TaskStarter,
) -> Seat {
    match borrowed {
        Some(target) => match &target.running_browser_key {
            Some(data_dir) => Seat::running_browser(
                pool,
                data_dir.clone(),
                target.cdp_url.clone(),
                egress,
                tasks,
            ),
            None => Seat::borrowed(pool, target.cdp_url.clone(), egress, tasks),
        },
        None => match carried.filter(|carried| !carried.is_empty()) {
            Some(carried) => {
                Seat::with_carried(pool, placement, egress, emulation, carried.clone(), tasks)
            }
            None => Seat::new(pool, placement, egress, emulation, tasks),
        },
    }
}

/// Where a Session of `run` whose pages mask their fingerprint as `fingerprint`
/// says, and whose Global Privacy Control plan is `gpc`, is placed in its
/// Run's browser pool (ADRs 0048 and 0129), and the window its browser shows
/// them in: a `stealth` Session's own, and otherwise the one its
/// `browser.headless` (own over the Run's) asks for. A dedicated GPC,
/// profile, or custom `user_agent` (`#4001`) browser is never shared with
/// another Session.
pub(super) fn placement(
    run: &BrowserRun,
    own: &Values,
    fingerprint: Option<&FingerprintPlan>,
    gpc: GpcPlan,
    profile: Option<&crate::profile_directory::ProfileDirectory>,
) -> SeatPlacement {
    let mode = if fingerprint.is_some() {
        LaunchMode::Stealth
    } else {
        LaunchMode::Standard
    };
    let window = if let Some(fingerprint) = fingerprint {
        fingerprint.window()
    } else {
        let settings =
            SessionSettings::new(own, run.identity.settings().map(RunSettings::resolved));
        Window::of(value_as(
            &BROWSER_HEADLESS,
            settings.scoped(&BROWSER_HEADLESS).0,
        ))
    };
    let user_agent = fingerprint.and_then(|plan| plan.launch_user_agent().map(str::to_owned));
    let browser_placement = if let Some(profile) = profile {
        BrowserPlacement::OwnProcess {
            gpc: gpc.own_browser_gpc(),
            profile: Some(profile.clone()),
            user_agent,
        }
    } else if gpc.own_browser_gpc() {
        BrowserPlacement::OwnProcess {
            gpc: true,
            profile: None,
            user_agent,
        }
    } else if fingerprint.is_some_and(|plan| plan.placement() == Placement::OwnProcess) {
        BrowserPlacement::OwnProcess {
            gpc: false,
            profile: None,
            user_agent,
        }
    } else {
        BrowserPlacement::Shared
    };
    SeatPlacement {
        placement: browser_placement,
        window,
        mode,
    }
}

/// The side of the interception of the Session `session` of `run`, which
/// the Session holds: one no egress relay is under, `relayed` false, on a
/// Borrowed browser at `borrowed` or launched with none, behind a proxy
/// when `proxied`, is held by interception alone, its requests' hosts
/// resolved through the Run's `network.resolve`, and a name the engine
/// cannot resolve judged by where it would be resolved (ADR 0056; #2435);
/// its requests are signed by `signing` when it is `identified`, and carry
/// `Sec-GPC: 1` when `send_gpc_header` is set (ADR 0048).
pub(super) fn session_interception(params: SessionInterceptionParams<'_>) -> SessionInterception {
    let SessionInterceptionParams {
        session,
        run,
        borrowed,
        relayed,
        signing,
        send_gpc_header,
        identified,
        own_settings,
        source_domains,
        saved_identity_name,
        approvals,
        proxy,
        fingerprint,
        emulation,
    } = params;
    let proxied = proxy.is_some();
    let resolve = resolve_of(run.identity.settings().map(RunSettings::resolved));
    let replay_script = run
        .engine
        .recordings()
        .replay_init_script(run.identity.id(), &resolve);
    let lookups = held_browser(borrowed.map(|target| &target.cdp_url), relayed, proxied)
        .map(|browser| Lookups::new(resolve, browser, run.identity.clock()));
    // Its requests are answered from its Run's sources, as the HTTP tier's
    // are, so an entry either stored serves the other where the key
    // matches (ADR 0046). The partition is built once per Session from its
    // keeper, proxy exit country, Identity profile language (or locale
    // override) and device class.
    let country = proxy.and_then(SessionProxy::country);
    let language = fingerprint
        .and_then(FingerprintPlan::language)
        .or(emulation.locale.as_deref());
    let device = fingerprint
        .and_then(FingerprintPlan::device)
        .or_else(|| emulation.is_mobile.then_some("mobile"));
    let keeper = match saved_identity_name {
        Some(name) => goodfetch_engine::response_cache::Keeper::SavedIdentity(name.to_owned()),
        None => goodfetch_engine::response_cache::Keeper::Session {
            run_id: run.identity.id().clone(),
            session_id: session.clone(),
        },
    };
    let caching = run.identity.settings().and_then(|settings| {
        Caching::of(
            run.engine
                .response_source_for(run.identity.id(), settings.resolved())
                .active_effects(run.send_window.active_bodies()),
            CALLER,
            run.identity.id().clone(),
            run.identity.clock(),
        )
        .map(|caching| {
            caching
                .with_masks(run.keys.secrets().mask().masks().clone())
                .of_session_partition(keeper, country, language, device)
        })
    });
    let approval_ctx = approvals.map(|(approvals, context)| {
        (
            approvals.clone(),
            Arc::clone(run),
            caller_actor_label(context, run.identity.is_recipe_run()),
        )
    });
    SessionInterception::new(
        session.clone(),
        lookups,
        signing,
        send_gpc_header,
        identified,
        own_settings,
    )
    .with_caching(caching)
    .with_source_domains(source_domains, approval_ctx)
    .with_replay_script(replay_script)
}

/// Forgets what `open`, the Session `session` that ended, kept in its own
/// partition of its Run's cache, once no task of its own stores more
/// (ADR 0046).
pub(in crate::sessions) async fn forget_cached(open: &Session, session: &SessionId) {
    if let Some(caching) = open.interception.caching() {
        caching.forget(session).await;
    }
}

/// The browser interception alone holds for a Session: a Borrowed one at
/// `borrowed`, or one launched with no egress relay, `relayed` false,
/// behind a proxy when `proxied`; none when a relay holds the Session,
/// which checks each connection's address itself (ADRs 0017 and 0056;
/// #2435).
pub(in crate::sessions) fn held_browser(
    borrowed: Option<&CdpUrl>,
    relayed: bool,
    proxied: bool,
) -> Option<HeldBrowser> {
    match borrowed {
        Some(cdp_url) => Some(HeldBrowser::Borrowed(cdp_url.clone())),
        None if relayed => None,
        None => Some(HeldBrowser::Launched { proxied }),
    }
}

/// Loads `session.http_credentials` once when a Session opens, from the
/// Session's own settings beneath its Run's (ADR 0092, ticket #733).
pub(super) fn http_credentials_of(
    run: &Arc<BrowserRun>,
    own: &Values,
) -> Option<Arc<crate::cdp::driver::HttpCredentials>> {
    use goodfetch_protocol::secret_reference::SecretReference;
    use goodfetch_protocol::settings::SESSION_HTTP_CREDENTIALS;
    use goodfetch_protocol::settings::http_credentials::HttpCredential;
    let resolved = run.identity.settings().map(|settings| {
        settings
            .resolved()
            .beneath(own)
            .expect("invariant: the Session's own settings opened beneath its Run's")
    })?;
    let effective = resolved.effective(&SESSION_HTTP_CREDENTIALS)?;
    let raw: Vec<HttpCredential> = serde_json::from_value(effective.value.clone()).ok()?;
    let entries: Vec<crate::cdp::driver::BoundHttpCredential> = raw
        .into_iter()
        .filter_map(|entry| {
            let password = SecretReference::parse(&entry.password).ok()?;
            Some(crate::cdp::driver::BoundHttpCredential {
                username: entry.username,
                password,
                domains: entry.domains,
            })
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    Some(Arc::new(crate::cdp::driver::HttpCredentials {
        run_id: run.identity.id().clone(),
        secrets: run.keys.secrets().clone(),
        entries,
        layer: Some(effective.layer),
    }))
}

/// What a Session's connections leave through: `proxy`, `relay` and
/// `http_credentials`.
pub(super) fn egress(
    proxy: Option<&Arc<SessionProxy>>,
    relay: Option<&Arc<EgressRelay>>,
    http_credentials: Option<&Arc<crate::cdp::driver::HttpCredentials>>,
) -> SessionEgress {
    SessionEgress {
        proxy: proxy.cloned(),
        relay: relay.cloned(),
        http_credentials: http_credentials.cloned(),
    }
}

/// The egress relay of a Session of `run`, bound to the addresses of the
/// `address_ordinal`-th position of the Run's local-address rotation, whose
/// upstream proxy is `proxy`, while `security.raw_cdp_egress_proxy` is on, the
/// Run's `pool` has the relay's certificate authority, for its certificate
/// exceptions, or the Run sets `egress.local_addresses`, its connections
/// then bound to the Session's addresses, none of which the switch ever
/// removes (ADRs 0042 and 0044): none on a Borrowed browser, whose network
/// the engine does not hold (ADR 0056), or with the switch off and neither;
/// such a Session is held by interception alone. Its tasks are `tasks`',
/// the Session's owner's.
///
/// # Errors
///
/// `local_address_unavailable` when the Session's local addresses give
/// none now; the relay's bind failing.
pub(super) async fn open_relay(
    owner: RelayOwner<'_>,
    settings: &Values,
    proxy: Option<&Arc<SessionProxy>>,
    borrowed: bool,
    pool: &Pool,
    address_ordinal: u64,
    context: &CallContext,
) -> Result<Option<Arc<EgressRelay>>, CallError> {
    let RelayOwner { run, tasks } = owner;
    if borrowed {
        return Ok(None);
    }
    let local = match pool.local(settings, address_ordinal).await {
        Ok(local) => local,
        Err(LocalFailure::Unavailable(unavailable)) => return Err(unavailable.into()),
        Err(LocalFailure::Unreadable(error)) => return Err(unavailable(run, &error, context)),
    };
    let on = run
        .identity
        .settings()
        .map(RunSettings::resolved)
        .is_none_or(egress_relay::relayed);
    let tls = pool.relay_tls().await;
    if local.is_none() && !on && tls.authority.is_none() {
        return Ok(None);
    }
    let chain = proxy.map(SessionProxy::chain);
    EgressRelay::open(relay_run(run, tasks), chain, tls, local)
        .await
        .map(|relay| Some(Arc::new(relay)))
        .map_err(|error| unavailable(run, &error, context))
}

/// Inputs for preparing the shared per-Session runtime resources (human input,
/// child task owner, proxy, egress relay, HTTP credentials, identity
/// resolution, interception, and browser seat) used by both `new_session` and
/// `open_held_with_settings` (#5212).
pub(super) struct PrepareSessionResources<'a> {
    pub(super) run: &'a Arc<BrowserRun>,
    pub(super) settings: &'a Values,
    pub(super) resolved: &'a ResolvedSource,
    pub(super) identity: &'a SessionIdentityPlan,
    pub(super) emulation: SessionEmulation,
    pub(super) browser_family: BrowserFamily,
    pub(super) seed: IdentitySeed,
    pub(super) fingerprint: Option<&'a FingerprintPlan>,
    pub(super) signing: Option<Arc<RequestSigner>>,
    pub(super) gpc: GpcPlan,
    pub(super) position: u32,
    pub(super) pool: &'a Pool,
    pub(super) human_cell: &'a OnceCell<human_input::Plan>,
    pub(super) proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
    pub(super) address_ordinal: u64,
    pub(super) local_cdp: Option<String>,
    pub(super) suppress_favicon: bool,
    pub(super) approvals: &'a Approvals,
}

/// Runtime resources prepared before registering a Session in [`Index`].
pub(super) struct PreparedSession {
    pub(super) session: SessionId,
    pub(super) owner: TaskOwner,
    pub(super) human_input: Option<human_input::Plan>,
    pub(super) proxy: Option<Arc<SessionProxy>>,
    pub(super) relay: Option<Arc<EgressRelay>>,
    pub(super) http_credentials: Option<Arc<crate::cdp::driver::HttpCredentials>>,
    pub(super) session_identity: SessionIdentityInit,
    pub(super) window: Window,
    pub(super) interception: Arc<SessionInterception>,
    pub(super) seat: Seat,
}

async fn open_validated_relay(
    params: &PrepareSessionResources<'_>,
    owner: &TaskStarter,
    proxy: Option<&Arc<SessionProxy>>,
    context: &CallContext,
) -> Result<Option<Arc<EgressRelay>>, CallError> {
    let opened = &params.resolved.opened;
    let borrowed = opened.borrowed();
    no_proxy_under(borrowed, proxy.map(Arc::as_ref))?;
    if let Some(saved) = opened.saved_identity() {
        let actual_proxy = proxy.map(|p| p.binding());
        crate::saved_identity::check_proxy_binding(saved, actual_proxy.as_ref())?;
        crate::saved_identity::check_machine_binding(
            saved.machine_binding.as_deref(),
            proxy.is_some(),
            params.run.identity.id(),
            context,
        )
        .await?;
    }
    let relay = open_relay(
        RelayOwner {
            run: params.run,
            tasks: owner,
        },
        params.settings,
        proxy,
        borrowed.is_some() || params.local_cdp.is_some(),
        params.pool,
        params.address_ordinal,
        context,
    )
    .await?;
    if let Some(saved) = opened.saved_identity() {
        crate::saved_identity::audit_reused(saved, params.run.identity.id(), context).await?;
    }
    Ok(relay)
}

/// Prepares the shared Session resources (human input, task owner, proxy,
/// validated relay, HTTP credentials, identity, placement, interception, and
/// seat) before inserting the Session into the membership index.
pub(super) async fn prepare_session_resources(
    params: PrepareSessionResources<'_>,
    context: &CallContext,
) -> Result<PreparedSession, CallError> {
    let opened = &params.resolved.opened;
    let borrowed = opened.borrowed();
    let human_input = human_input_of(params.human_cell, params.run, params.identity, context).await;
    let owner = params.run.identity.owner().child();
    let requested_provider = requested_proxy_provider(params.run, params.settings);
    let reuse_sticky = opened.saved_identity().and_then(|saved| {
        crate::identity_binding::sticky_session_for_reuse(
            saved.proxy_binding.as_ref(),
            requested_provider.as_deref(),
        )
    });
    let proxy = match open_proxy(
        (params.run, &owner),
        params.settings,
        context,
        params.position,
        params.proxy_kind,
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
    let relay = match open_validated_relay(&params, &owner, proxy.as_ref(), context).await {
        Ok(relay) => relay,
        Err(error) => {
            owner.stop().await;
            return Err(error);
        }
    };
    let http_credentials = http_credentials_of(params.run, params.settings);
    let session_identity = SessionIdentityInit::resolve(SessionIdentityContext {
        browser_family: params.browser_family,
        identity: params.identity,
        seed: params.seed,
        fingerprint: params.fingerprint,
        emulation: &params.emulation,
        has_proxy: proxy.is_some(),
        opened,
        host_zone: context.engine().host_zone(),
    });
    let session = session_id(params.run.identity.id(), params.position);
    let seat_placement = placement(
        params.run,
        params.settings,
        params.fingerprint,
        params.gpc,
        opened.profile(),
    );
    let window = seat_placement.window;
    let interception = Arc::new(
        session_interception(SessionInterceptionParams {
            session: &session,
            run: params.run,
            borrowed,
            relayed: relay.is_some(),
            signing: params.signing,
            send_gpc_header: params.gpc.header_only(),
            identified: params.identity.mode == crate::access_mode::AccessMode::Identified,
            own_settings: params.settings.clone(),
            source_domains: params.resolved.source_domains.clone(),
            saved_identity_name: opened.saved_identity().map(|s| s.name.as_str()),
            approvals: Some((params.approvals, context)),
            proxy: proxy.as_deref(),
            fingerprint: params.fingerprint,
            emulation: &params.emulation,
        })
        .with_suppress_favicon(params.suppress_favicon),
    );
    let seat = match (borrowed, params.local_cdp) {
        (None, Some(ws_url)) => Seat::local_cdp(params.pool, ws_url, TaskStarter::clone(&owner)),
        _ => open_seat(
            params.pool,
            borrowed,
            opened.carried(),
            seat_placement,
            egress(proxy.as_ref(), relay.as_ref(), http_credentials.as_ref()),
            params.emulation,
            TaskStarter::clone(&owner),
        ),
    };
    Ok(PreparedSession {
        session,
        owner,
        human_input,
        proxy,
        relay,
        http_credentials,
        session_identity,
        window,
        interception,
        seat,
    })
}

/// Rolls back a newly indexed [`Session`] synchronously if the opening future
/// is dropped before commit (e.g. caller cancellation during `seat.open()`,
/// `ensure_external_driver()`, or `record()`), preventing leaked index entries
/// or borrowed-browser claims (#743, #5212).
pub(in crate::sessions) struct OpeningGuard<'a> {
    sessions: &'a Sessions,
    session: SessionId,
    open: Arc<Session>,
    close_seat: bool,
    armed: bool,
}

impl<'a> OpeningGuard<'a> {
    pub(in crate::sessions) fn new(
        sessions: &'a Sessions,
        session: SessionId,
        open: Arc<Session>,
        close_seat: bool,
    ) -> Self {
        Self {
            sessions,
            session,
            open,
            close_seat,
            armed: true,
        }
    }

    pub(super) fn set_close_seat(&mut self, close_seat: bool) {
        self.close_seat = close_seat;
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.sessions.index.session_ended_on_drop(
            &self.session,
            &self.open,
            self.open.take_borrowed_browser_key_on_drop(),
            false,
        );
        let closing = matches!(
            self.open.life.apply(SessionEvent::Close, None),
            Ok(SessionEffect::AbandonOpen
                | SessionEffect::CloseChildren
                | SessionEffect::EndAttachAndClose)
        );
        self.open.interception.close_on_drop();
        let open = Arc::clone(&self.open);
        let close_seat = self.close_seat;
        self.open.run.identity.spawn(async move {
            if close_seat {
                open.seat.close().await;
            }
            open.seat.release_provider_permit().await;
            open.release_saved_identity_pin().await;
            open.owner.stop().await;
            if closing {
                let _ = open.life.apply(SessionEvent::ChildrenClosed, None);
            }
        });
    }
}

/// Returns `call_cancelled` if `run` stopped or `open` closed while an async
/// opening step (`seat.open()`, `ensure_external_driver()`, or `record()`) was
/// in flight (#1763, #5212).
pub(super) fn open_cancelled_error(
    sessions: &Sessions,
    run: &BrowserRun,
    open: &Session,
) -> Option<CallError> {
    if sessions.index.has_run(run.identity.id()) && open.life.serves() {
        return None;
    }
    if !sessions.index.has_run(run.identity.id()) || run.identity.owner().is_cancelled() {
        Some(cancelled(CancelledBy::Program, ClosedValue::Run))
    } else {
        Some(cancelled(CancelledBy::Program, ClosedValue::Session))
    }
}
