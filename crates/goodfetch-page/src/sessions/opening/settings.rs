//! Session and page settings validation, access-mode/emulation planning,
//! strict-replay checks, extractor availability, and egress/TLS refusal guards
//! (ADRs 0021, 0042, 0044, 0056, 0083, 0092; #5212).

use std::sync::Arc;

use goodfetch_engine::local_addresses::Unavailable;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{
    RunSettings, SettingsError, Values, check_recipe_entry_in_product, setting, value_as,
};
use goodfetch_engine::settings_error::{settings_error, settings_error_for_recipe};
use goodfetch_engine::{CallContext, CallError};
use goodfetch_extractor::BuiltIn;
use goodfetch_protocol::catalog::{Authority, SettingScope};
use goodfetch_protocol::egress::{EGRESS_LOCAL_ADDRESSES, LocalAddressFailure};
use goodfetch_protocol::page::{
    BROWSER_HEADLESS, CONTENT_EXTRACTOR, CONTENT_EXTRACTORS, SessionId,
};
use goodfetch_protocol::setting_scopes;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{RunOrigin, SESSION_SOURCE, SettingLimit, SettingsLayer};
use goodfetch_protocol::tls::{
    CERTIFICATE_EXCEPTION_UNSUPPORTED, CertificateExceptionUnsupportedDetails,
    TLS_ACCEPT_INVALID_CERTS, TLS_TRUSTED_CAS,
};
use serde_json::{Map, Value};

use crate::access_mode::{self, BrowserFamily, SessionIdentityPlan, SessionSettings};
use crate::browser_run::BrowserRun;
use crate::emulation::{self, SessionEmulation};
use crate::page_value::HeldPlace;
use crate::sessions::lifecycle::Source;
use crate::sessions::{BorrowedTarget, ResolvedSource};

/// A Session source, with the layer that named it and whether a Client
/// acting for a model gave it or opens the Session.
pub(in crate::sessions) struct NamedSource {
    pub(in crate::sessions) source: SessionSource,
    pub(in crate::sessions) layer: SettingsLayer,
    pub(in crate::sessions) acting_for_model: bool,
}

/// Who opens a Session no `run.new_session` call opens.
pub(in crate::sessions) enum Opener {
    /// The Run's first `run.new_page`: its default Session, kept in run
    /// state.
    Default,
    /// A crawl's Session pool, which keeps its Sessions itself: a resumed
    /// Run reopens none of them, the pool opening each again at its next
    /// page. Its egress relay binds the rotation position the pool gave
    /// it, when it gave one.
    Pool {
        id: SessionId,
        address_ordinal: Option<u64>,
        proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
        local_cdp: Option<String>,
        place: HeldPlace,
    },
}

impl Opener {
    pub(super) fn held_place(&self) -> HeldPlace {
        match self {
            Self::Pool { place, .. } => place.clone(),
            Self::Default => HeldPlace::default(),
        }
    }

    pub(super) fn proxy_kind(&self) -> Option<goodfetch_protocol::page::proxy::ProxyKind> {
        match self {
            Self::Pool { proxy_kind, .. } => *proxy_kind,
            Self::Default => None,
        }
    }

    pub(super) fn address_ordinal(&self, position: u32) -> u64 {
        match self {
            Self::Pool {
                address_ordinal: Some(ordinal),
                ..
            } => *ordinal,
            Self::Default | Self::Pool { .. } => rotation_ordinal(position),
        }
    }

    pub(super) fn local_cdp(&self) -> Option<&str> {
        match self {
            Self::Pool { local_cdp, .. } => local_cdp.as_deref(),
            Self::Default => None,
        }
    }
}

/// The position of the Run's local-address rotation that the program's
/// Session, or the Run's default one, at `position` binds: they take the
/// rotation's positions in their order, the first the first (ADR 0044's
/// #638 note).
pub(super) fn rotation_ordinal(position: u32) -> u64 {
    u64::from(position.saturating_sub(1))
}

/// Whether a Foxhound browser-tier pool Session suppresses Chromium's implicit
/// `/favicon.ico` subresource probes in interception (#2100).
///
/// Headless, non-stealth, engine-launched pool Sessions suppress default
/// `/favicon.ico` requests so pool pages stay visible (`Visibility::Visible`,
/// keeping `window.innerHeight` and `IntersectionObserver` functional) without
/// sending spurious favicon traffic to target sites. Headful, `stealth`,
/// Borrowed-browser, and interactive (`Opener::Default`) Sessions leave
/// `/favicon.ico` untouched.
pub(in crate::sessions) fn pool_suppresses_favicon(
    opener: &Opener,
    own: &Values,
    run: &BrowserRun,
    access_mode: crate::access_mode::AccessMode,
    borrowed: Option<&BorrowedTarget>,
) -> bool {
    if !matches!(opener, Opener::Pool { .. })
        || access_mode == crate::access_mode::AccessMode::Stealth
        || borrowed.is_some()
    {
        return false;
    }
    let settings = SessionSettings::new(own, run.identity.settings().map(RunSettings::resolved));
    value_as(&BROWSER_HEADLESS, settings.scoped(&BROWSER_HEADLESS).0)
}

/// Reads a Session's or page's own `settings` map at the run layer with
/// `origin: settings`, keeping `for_model` even when the map is empty so a
/// Session's own `source` argument carries its caller's model flag.
fn read_scope_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let mut values = if settings.is_empty() {
        Values::default()
    } else {
        let recipe = run.identity.recipe();
        let values = Values::read(SettingsLayer::Run, settings, context.identity().product)
            .map_err(|error| settings_error_for_recipe(&error, recipe, context))?
            .from_origin(RunOrigin::Settings);
        if let Some(recipe) = recipe {
            for (name, value) in values.applied() {
                check_recipe_entry_in_product(name, value, recipe.product)
                    .map_err(|error| settings_error_for_recipe(&error, Some(recipe), context))?;
            }
        }
        values
    };
    if context.acts_for_model() {
        values = values.from_model();
    }
    Ok(values)
}

/// Reads a Session's own `settings` (ADRs 0083 and 0092): the Clean-up
/// rules' keys, which its pages take over the Run's (ADR 0047), its Page
/// check, `session.page_check` (ADR 0092), and the `proxy.*` keys, its one
/// proxy (ADR 0021; SA-22), which a Client acting for a model may not set;
/// and `setting_locked` for one the Run's layers lock. Any other key is
/// refused with `setting_not_applicable`.
pub(in crate::sessions) fn own_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let values = read_scope_settings(settings, run, context)?;
    if settings.is_empty() {
        return Ok(values);
    }
    let refused = if values.get(SESSION_SOURCE.name).is_some() {
        Some((
            SESSION_SOURCE.name,
            "pass it as `run.new_session`'s own `source`",
        ))
    } else {
        values
            .keys()
            .find(|key| !applies_to(key, SettingScope::Session))
            .map(|key| {
                (
                    key,
                    set_outside_code(key)
                        .unwrap_or("set it on the Run, whose Sessions all take it"),
                )
            })
    };
    if let Some((key, fix)) = refused {
        return Err(settings_error(
            &SettingsError::NotApplicable {
                key: key.to_owned(),
                layer: SettingsLayer::Run,
                fix: fix.to_owned(),
            },
            context,
        ));
    }
    let values = not_locked(values, run, "Session", context)?;
    if let Some(run_settings) = run.identity.settings() {
        run_settings
            .resolved()
            .check_beneath(&values)
            .map_err(|error| settings_error(&error, context))?;
    }
    Ok(values)
}

/// `values`, a scope's own settings, unless the Run's layers lock one of
/// them: then `setting_locked`, its fix naming `scope`.
fn not_locked(
    values: Values,
    run: &Arc<BrowserRun>,
    scope: &str,
    context: &CallContext,
) -> Result<Values, CallError> {
    let locked = values.keys().find_map(|key| {
        let effective = run
            .identity
            .settings()?
            .resolved()
            .effective(setting(key)?)?;
        effective.locked_by.map(|layer| SettingLimit {
            key: key.to_owned(),
            value: effective.value.clone(),
            layer,
            origin: None,
        })
    });
    match locked {
        Some(limit) => Err(settings_error(
            &SettingsError::Locked {
                key: limit.key.clone(),
                layer: SettingsLayer::Run,
                fix: format!(
                    "leave `{}` out of the {scope}'s settings: the `{}` layer locks it for the Run",
                    limit.key,
                    limit.layer.as_str()
                ),
                limit,
            },
            context,
        )),
        None => Ok(values),
    }
}

/// Reads a page's own `settings` (ADR 0083): the page-scoped keys
/// (`content.extractor`, `locator.test_id_attribute`, and `action.force`, per
/// `setting_scopes`), which a page takes over its Session's and its Run's;
/// `setting_locked` when the Run's layers lock one. Any other key is refused
/// with `setting_not_applicable`, so none is silently ignored.
pub(in crate::sessions) fn page_settings(
    settings: &Map<String, Value>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let values = read_scope_settings(settings, run, context)?;
    if settings.is_empty() {
        return Ok(values);
    }
    if let Some(key) = values
        .keys()
        .find(|key| !applies_to(key, SettingScope::Page))
    {
        let fix = set_outside_code(key).unwrap_or(if setting_scopes::fixed_for_the_session(key) {
            "a Session keeps its Access mode, Identity profile and proxy for its life: open a new Session with it"
        } else {
            "set it on the page's Session or its Run, whose pages all take it"
        });
        return Err(settings_error(
            &SettingsError::NotApplicable {
                key: key.to_owned(),
                layer: SettingsLayer::Run,
                fix: fix.to_owned(),
            },
            context,
        ));
    }
    let values = not_locked(values, run, "page", context)?;
    Ok(values)
}

/// Validates Session/Page overrides against `strict_replay` zero-egress
/// invariants before launching or connecting any browser, proxy, or extractor
/// (#4868).
pub(in crate::sessions) async fn validate_strict_replay_override(
    run: &Arc<BrowserRun>,
    layers: &[&Values],
    source_override: Option<&SessionSource>,
    context: &CallContext,
) -> Result<(), CallError> {
    if !run.identity.is_strict_replay() {
        return Ok(());
    }
    let Some(run_settings) = run.identity.settings() else {
        return Ok(());
    };
    let mut layered = run_settings.resolved().clone();
    for own in layers {
        if !own.is_empty() {
            layered = layered
                .beneath(own)
                .map_err(|error| settings_error(&error, context))?;
        }
    }
    if let Some(source) = source_override {
        let mut table = Map::new();
        table.insert(
            SESSION_SOURCE.name.to_owned(),
            serde_json::to_value(source).expect("invariant: SessionSource serializes to JSON"),
        );
        let source_values = Values::read(SettingsLayer::Run, &table, context.identity().product)
            .map_err(|error| settings_error(&error, context))?;
        layered = layered
            .beneath(&source_values)
            .map_err(|error| settings_error(&error, context))?;
    }
    goodfetch_engine::run::validate_strict_replay_for_context(&layered, true, None, context)
        .await?;
    Ok(())
}

/// `values`, a Session's or a page's own settings, unless their
/// `content.extractor` names no built-in and no installed Plugin of the
/// Extractor kind: then `setting_invalid` (spec #596). Nothing starts
/// here: the Plugin starts as a page first reads with it.
pub(in crate::sessions) async fn extractor_installed(
    values: Values,
    run: &Arc<BrowserRun>,
    context: &CallContext,
) -> Result<Values, CallError> {
    let Some(name) = values
        .get(CONTENT_EXTRACTOR.name)
        .and_then(Value::as_str)
        .filter(|name| BuiltIn::named(name).is_none())
        .map(str::to_owned)
    else {
        return Ok(values);
    };
    match run.plugins.check_extractor(&name).await {
        Ok(()) => Ok(values),
        Err(error) => Err(settings_error(
            &SettingsError::Invalid {
                key: CONTENT_EXTRACTOR.name.to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: format!(
                    "{error}: name a built-in ({}), install an Extractor Plugin, or register an SDK handler",
                    CONTENT_EXTRACTORS.join(", ")
                ),
            },
            context,
        )),
    }
}

/// Whether the setting `key` names is one `scope`'s own `settings` set
/// (ADR 0083).
fn applies_to(key: &str, scope: SettingScope) -> bool {
    setting(key).is_some_and(|setting| setting_scopes::of(setting).contains(&scope))
}

/// Where the setting `key` names is set when a program's own code sets it
/// at no scope (ADR 0083), as `proxy.providers`, which only configuration
/// sets; `None` when some scope's own `settings` set it.
pub(in crate::sessions) fn set_outside_code(key: &str) -> Option<&'static str> {
    let setting = setting(key).filter(|setting| setting_scopes::of(setting).is_empty())?;
    Some(match setting.authority {
        Authority::OperatorPolicy | Authority::OperatorPolicyAlone => {
            "set it in an Operator policy"
        }
        Authority::ProjectFileAlone => {
            "set it in the project file, which `connect()` and the CLI read before they connect"
        }
        Authority::Fixed => "it keeps its built-in value, which no layer changes",
        _ => "set it in configuration or an Operator policy, which alone set it",
    })
}

/// The Access mode a Session of the Run `identity` names opens in, as its
/// `own` settings, over the Run's, ask for from the source `named` (ADR
/// 0021): the [`access_mode`](crate::access_mode) module's refusal when it
/// does not open or asks for an effect this engine does not build yet
/// (ADR 0083). Its `stealth` identity is drawn, and checked against its
/// browser family's population, by [`super::setup::fingerprint_of`].
fn access_mode_opens(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<SessionIdentityPlan, CallError> {
    let source = named.map(|named| &named.source);
    let settings = SessionSettings::new(own, identity.settings().map(RunSettings::resolved));
    access_mode::resolve(&settings, source, BrowserFamily::of(source))
        .and_then(|plan| plan.built(&settings))
        .map_err(|refusal| refusal.call_error(context))
}

/// The Access mode and device emulation plans a Session of the Run
/// `identity` opens with, from `own` over the Run's settings and `named`
/// (ADR 0083; spec #578, ticket #3289).
pub(in crate::sessions) fn session_plans(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<(SessionIdentityPlan, SessionEmulation), CallError> {
    let access = access_mode_opens(own, identity, named, context)?;
    let emulation = emulation_opens(own, identity, named, context)?;
    Ok((access, emulation))
}

/// The device emulation and network throttling a Session of the Run
/// `identity` opens with, from `own` over the Run's settings and `named`
/// (ADR 0083; spec #578, ticket #3289).
fn emulation_opens(
    own: &Values,
    identity: &RunIdentity,
    named: Option<&NamedSource>,
    context: &CallContext,
) -> Result<SessionEmulation, CallError> {
    let source = named.map(|named| &named.source);
    let source_layer = named.map(|named| named.layer);
    let family = BrowserFamily::of(source);
    let settings = SessionSettings::new(own, identity.settings().map(RunSettings::resolved));
    emulation::resolve(&settings, source, source_layer, family)
        .map_err(|refusal| refusal.call_error(context))
}

pub(super) fn browser_family_from_name(name: &str) -> BrowserFamily {
    match name {
        "firefox" => BrowserFamily::Firefox,
        "webkit" => BrowserFamily::WebKit,
        _ => BrowserFamily::Chromium,
    }
}

pub(super) fn browser_family_for_presented(
    presented: crate::consent::gpc::PresentedBrowser,
    fallback: BrowserFamily,
) -> BrowserFamily {
    match presented {
        crate::consent::gpc::PresentedBrowser::Firefox => BrowserFamily::Firefox,
        crate::consent::gpc::PresentedBrowser::Safari => BrowserFamily::WebKit,
        crate::consent::gpc::PresentedBrowser::Chrome
        | crate::consent::gpc::PresentedBrowser::Edge
        | crate::consent::gpc::PresentedBrowser::Brave => fallback,
    }
}

pub(super) fn browser_family_for_resolved(
    resolved: &ResolvedSource,
    fallback: BrowserFamily,
) -> BrowserFamily {
    if let Some(saved) = resolved.opened.saved_identity() {
        return browser_family_from_name(&saved.browser_family);
    }
    browser_family_for_presented(resolved.presented_browser, fallback)
}

/// The Session source kind of a Session on the Borrowed browser at
/// `borrowed`, else on a browser the engine launches.
pub(super) fn source_of(borrowed: Option<&BorrowedTarget>) -> Source {
    match borrowed {
        Some(_) => Source::Borrowed,
        None => Source::Launched,
    }
}

/// Refuses `egress.local_addresses` for a Session of `run` from `source`
/// whose browser the engine does not launch on this machine, a Borrowed
/// browser, a third-party CDP browser or a Browser host's, with
/// `local_address_unavailable`: an address of this machine is never claimed
/// for another (ADRs 0044 and 0056).
pub(super) fn no_local_address_on(
    run: &Arc<BrowserRun>,
    own: &Values,
    source: Source,
) -> Result<(), CallError> {
    if source.launched_here() || local_addresses_of(run, own).is_none() {
        return Ok(());
    }
    Err(local_address_refused(
        run,
        own,
        LocalAddressFailure::NotLaunchedHere,
    ))
}

/// Refuses a certificate exception (`tls.accept_invalid_certs` or
/// `tls.trusted_cas`) on a Session whose browser the engine cannot route
/// through its TLS relay — a Borrowed browser (`cdp_url`, `running_browser`,
/// `client_browser`) or third-party CDP browser — with
/// `certificate_exception_unsupported` naming the setting (ADRs 0042 and
/// 0056).
pub(crate) fn no_certificate_exception_on(
    run: &BrowserRun,
    own: &Values,
    source: Source,
    source_kind: &str,
) -> Result<(), CallError> {
    if source.supports_certificate_exception() {
        return Ok(());
    }
    let Some(setting) = certificate_exception_setting(run, own) else {
        return Ok(());
    };
    Err(CallError::new(
        &CERTIFICATE_EXCEPTION_UNSUPPORTED,
        format!(
            "A `{source_kind}` Session cannot honour `{setting}`, because the engine cannot make that browser trust its TLS relay: remove `{setting}`, or open the Session on a browser the engine or a Browser host launches.",
        ),
        &CertificateExceptionUnsupportedDetails {
            setting: setting.to_owned(),
            source: source_kind.to_owned(),
            fix: format!(
                "Remove `{setting}` or open the Session on a launched browser or a Browser host."
            ),
        },
    ))
}

/// The certificate exception setting (`tls.accept_invalid_certs` or
/// `tls.trusted_cas`) set in `own` or `run`, when non-empty.
fn certificate_exception_setting(run: &BrowserRun, own: &Values) -> Option<&'static str> {
    let resolved = run.identity.settings().map(RunSettings::resolved);
    for key in [&TLS_ACCEPT_INVALID_CERTS, &TLS_TRUSTED_CAS] {
        let value = match own.get(key.name) {
            Some(value) => value,
            None => match resolved {
                Some(settings) => settings.value(key),
                None => continue,
            },
        };
        if value.as_object().is_some_and(|entries| !entries.is_empty()) {
            return Some(key.name);
        }
    }
    None
}

/// `local_address_unavailable` for `run`'s or `own`'s `egress.local_addresses`,
/// for `failure`.
fn local_address_refused(
    run: &Arc<BrowserRun>,
    own: &Values,
    failure: LocalAddressFailure,
) -> CallError {
    Unavailable {
        entry: local_addresses_of(run, own).unwrap_or_default(),
        failure,
    }
    .into()
}

/// `own`'s `egress.local_addresses`, else `run`'s, as its value writes it,
/// when set: an interface or a prefix as it is, a list as JSON.
fn local_addresses_of(run: &Arc<BrowserRun>, own: &Values) -> Option<String> {
    let value = match own.get(EGRESS_LOCAL_ADDRESSES.name) {
        Some(value) => value,
        None => run
            .identity
            .settings()?
            .resolved()
            .value(&EGRESS_LOCAL_ADDRESSES),
    };
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        value => Some(value.to_string()),
    }
}
