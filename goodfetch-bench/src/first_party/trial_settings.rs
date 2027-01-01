//! Resolve first-party trial settings for each job, crawl and Engine.

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_engine::home::Home;
use goodfetch_engine::settings::{catalog_value, nested};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::USER_CONFIGURATION;
use goodfetch_protocol::foxhound::crawl::{CRAWL_HANDLER_CONCURRENCY, CRAWL_RETRY_MAX};
use goodfetch_protocol::foxhound::settings::SITE_PREFERENCES_RESPECT_ROBOTS_TXT;
use goodfetch_protocol::politeness::POLITENESS_SHARING;
use goodfetch_protocol::response_cache::CACHE_MODE;
use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
use serde_json::{Value, json};

use super::{
    EngineTransportMode, FoxhoundScenarioSettings, foxhound_settings_for_scenario,
    validate_foxhound_default_settings_preserve_normal_work,
};
use crate::adapter::AdapterTrialSpec;
use crate::competitor::GuaranteeAxis;
use crate::schema::MicroError;
use crate::types::{
    BrowserCacheVerifyMode, DocumentCacheState, HttpClientSettings, HttpScope,
    RenderedIdentityEffectiveSettings, RenderedIdentityProfile, SessionRotationSettings,
    ViewportSize,
};
use crate::witness::rendered::{DEFAULT_RENDERED_VIEWPORT, build_rendered_identity_settings};

/// Only ordinary Matched jobs replace the engine's per-reply timeout.
pub(super) fn with_job_deadline<T>(
    spec: &AdapterTrialSpec,
    started: Instant,
    work: impl FnOnce() -> T,
) -> T {
    if spec.guarantee_axis == GuaranteeAxis::Matched
        && !crate::antibot_w8::is_w8_scenario(&spec.scenario)
    {
        crate::ablation::with_rpc_budget(started, Duration::from_millis(spec.timeout_ms), work)
    } else {
        work()
    }
}

/// Align adjustable browser deadlines without changing the per-action limit.
/// The controller still bounds the entire job, including setup and shutdown.
pub(super) fn apply_browser_timeouts(spec: &AdapterTrialSpec, settings: &mut Value) {
    if spec.guarantee_axis == GuaranteeAxis::Matched {
        settings["timeout"]["launch"] = json!(spec.timeout_ms);
        settings["timeout"]["navigation"] = json!(spec.timeout_ms);
    }
}

/// The witness discloses the full identity. Only run-scoped settings go to `crawl.start`.
pub(super) struct TrialSettings {
    pub(super) crawl: FoxhoundScenarioSettings,
    pub(super) rendered_identity: Option<RenderedIdentityEffectiveSettings>,
}

impl TrialSettings {
    pub(super) fn from_spec(
        spec: &AdapterTrialSpec,
        site_ip: &str,
        hosts: &[String],
    ) -> Result<Self, MicroError> {
        let transport = EngineTransportMode::from_spec(spec);
        let mut crawl = foxhound_settings_for_scenario(
            &spec.scenario,
            spec.guarantee_axis,
            site_ip,
            hosts,
            spec.concurrency,
            transport,
        );
        if spec.guarantee_axis == GuaranteeAxis::Matched
            && crate::types::is_http_scenario(&spec.scenario)
        {
            // The fetch tier bounds the response head separately from the whole hop.
            crawl.settings_json["timeout"]["first_byte"] = json!(spec.timeout_ms);
            crawl.settings_json["timeout"]["navigation"] = json!(spec.timeout_ms);
        }
        let rendered_identity = if spec.scenario == "rendered" {
            apply_browser_timeouts(spec, &mut crawl.settings_json);
            Some(rendered_identity_from_spec(spec, &mut crawl.settings_json)?)
        } else {
            None
        };
        if spec.guarantee_axis == GuaranteeAxis::Default {
            let pacing_override = crate::types::DefaultPacingOverride {
                declared_delay_ms: Some(0),
                declared_domain_concurrency: Some(spec.concurrency.max(1)),
                normal_work_preserved: true,
                weakened_non_pacing_controls: Vec::new(),
            };
            if let Err(violations) = validate_foxhound_default_settings_preserve_normal_work(
                &crawl.settings_json,
                &pacing_override,
            ) {
                return Err(MicroError::InvalidArgument(format!(
                    "Default Foxhound settings weakened normal work for scenario `{}`: {}",
                    spec.scenario,
                    violations.join("; ")
                )));
            }
        }
        Ok(Self {
            crawl,
            rendered_identity,
        })
    }

    pub(super) fn browser_home(&self) -> Option<BrowserHomeSettings> {
        self.rendered_identity
            .as_ref()
            .map(|identity| BrowserHomeSettings {
                sandbox: identity.security_browser_sandbox,
                cache_verify: identity.browser_cache_verify,
            })
    }
}

/// Read the same overrides sent to `crawl.start`. Isolated homes and a clean
/// environment leave the remaining controls at their catalog defaults. A job
/// that failed before configuration cannot claim even those defaults.
pub(super) fn http_settings(submitted: Option<&Value>) -> HttpClientSettings {
    let settings = submitted.and_then(Value::as_object);
    let value = |key: &Setting| match settings {
        Some(settings) => nested(settings, key.name).unwrap_or_else(|| catalog_value(key)),
        None => &Value::Null,
    };
    let count = |key: &Setting| u32::try_from(value(key).as_u64()?).ok();
    let policy_scope = match (
        value(&SITE_PREFERENCES_RESPECT_ROBOTS_TXT).as_bool(),
        value(&POLITENESS_SHARING).as_str(),
    ) {
        (Some(false), _) => Some(HttpScope::Disabled),
        (Some(true), Some("run")) => Some(HttpScope::Job),
        (Some(true), Some("shared")) => Some(HttpScope::Shared),
        _ => None,
    };
    HttpClientSettings {
        worker_limit: count(&CRAWL_HANDLER_CONCURRENCY),
        page_budget: None,
        request_timeout_ms: value(&TIMEOUT_NAVIGATION).as_u64(),
        retry_limit: count(&CRAWL_RETRY_MAX),
        // ADR 0118 bounds resends per hop. The transport can also retry a
        // cancelled checkout, so that bound cannot describe a whole dispatch.
        transport_retry_limit: None,
        // Foxhound opens one HTTP tier per Run, even on a reused engine.
        client_scope: settings.map(|_| HttpScope::Job),
        policy_scope,
        document_cache: (value(&CACHE_MODE) == "off").then_some(DocumentCacheState::Bypassed),
    }
}

/// A warm engine can reuse its temporary home only while both settings agree.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BrowserHomeSettings {
    sandbox: bool,
    cache_verify: BrowserCacheVerifyMode,
}

impl BrowserHomeSettings {
    pub(super) fn from_spec(spec: &AdapterTrialSpec) -> Result<Self, MicroError> {
        Ok(Self {
            sandbox: override_setting(spec, "require_sandbox")?.unwrap_or(true),
            cache_verify: override_setting(spec, "browser_cache_verify")?.unwrap_or_default(),
        })
    }

    pub(super) fn cache_verify(self) -> BrowserCacheVerifyMode {
        self.cache_verify
    }

    pub(super) fn write_to(self, home_dir: &Path) -> Result<(), MicroError> {
        let version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
        let home = Home::new(home_dir.to_owned());
        let files = goodfetch_engine::settings::SettingsFiles::of(&home, &version);
        let path = files.user_configuration();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
                context: format!(
                    "creating Goodfetch user configuration dir `{}`",
                    parent.display()
                ),
                source,
            })?;
        }
        // As in the settings editor, start a new file with its format version.
        let mut toml = format!("version = \"{}\"\n", USER_CONFIGURATION.version);
        for (setting, value) in [
            (
                &goodfetch_protocol::security::SECURITY_BROWSER_SANDBOX,
                Value::Bool(self.sandbox),
            ),
            (
                &goodfetch_protocol::browser_cache::VERIFY,
                json!(self.cache_verify.as_str()),
            ),
        ] {
            toml = goodfetch_engine::settings::set(
                &toml,
                "settings",
                setting.name,
                &value,
                &USER_CONFIGURATION,
                &version,
                setting.arrived_in,
            )
            .map_err(|err| {
                MicroError::InvalidArgument(format!(
                    "writing `{}={value}` user configuration failed: {err}",
                    setting.name
                ))
            })?;
        }
        std::fs::write(path, toml).map_err(|source| MicroError::Io {
            context: format!("writing Goodfetch user configuration `{}`", path.display()),
            source,
        })
    }
}

fn override_setting<'a, T: serde::Deserialize<'a>>(
    spec: &'a AdapterTrialSpec,
    name: &str,
) -> Result<Option<T>, MicroError> {
    spec.extra
        .get(name)
        .map(|value| {
            T::deserialize(value).map_err(|error| {
                MicroError::InvalidArgument(format!("invalid browser setting {name}: {error}"))
            })
        })
        .transpose()
}

fn rendered_identity_from_spec(
    spec: &AdapterTrialSpec,
    settings_json: &mut Value,
) -> Result<RenderedIdentityEffectiveSettings, MicroError> {
    let profile = crate::witness::rendered::requested_identity_profile(spec)
        .map_err(MicroError::InvalidArgument)?
        .unwrap_or_default();
    let contexts_per_process = override_setting(spec, "contexts_per_process")?;
    let home = BrowserHomeSettings::from_spec(spec)?;
    let page_reuse = override_setting(spec, "page_reuse")?.unwrap_or(true);
    let spare_page = override_setting(spec, "spare_page")?.unwrap_or("live");
    let mut defaults = SessionRotationSettings::default();
    if profile == RenderedIdentityProfile::SharedPublicIdentity {
        // A public job should not retire its only Session halfway through
        // an otherwise healthy crawl. Explicit rotation sweeps stay intact.
        defaults.max_uses = defaults.max_uses.max(spec.expected_pages);
        defaults.max_age_ms = defaults.max_age_ms.max(spec.timeout_ms);
    }
    let rotation = SessionRotationSettings {
        max_uses: override_setting(spec, "session_max_uses")?.unwrap_or(defaults.max_uses),
        max_age_ms: override_setting(spec, "session_max_age_ms")?.unwrap_or(defaults.max_age_ms),
        max_error_score: override_setting(spec, "session_max_error_score")?
            .unwrap_or(defaults.max_error_score),
    };

    let mut effective = build_rendered_identity_settings(
        profile,
        spec.concurrency.max(1),
        contexts_per_process,
        rotation,
        page_reuse,
        spare_page,
        home.cache_verify,
        home.sandbox,
    )
    .map_err(MicroError::InvalidArgument)?;
    let requested_viewport = requested_viewport_from_spec(spec)?;
    merge_rendered_identity_settings(settings_json, &mut effective, requested_viewport);
    if profile == RenderedIdentityProfile::ActualDefaults
        && (effective.contexts_per_process != 8
            || effective.rotation != defaults
            || !effective.page_reuse
            || effective.spare_page != "live")
    {
        return Err(MicroError::InvalidArgument(
            "actual_defaults cannot change the shipped Session pool or page reuse controls"
                .to_owned(),
        ));
    }
    Ok(effective)
}

pub(super) fn requested_viewport_from_spec(
    spec: &AdapterTrialSpec,
) -> Result<ViewportSize, MicroError> {
    let viewport = override_setting(spec, "viewport")?.unwrap_or(DEFAULT_RENDERED_VIEWPORT);
    if viewport.width == 0 || viewport.height == 0 {
        return Err(MicroError::InvalidArgument(
            "viewport dimensions must be positive".to_owned(),
        ));
    }
    Ok(viewport)
}

fn merge_rendered_identity_settings(
    settings_json: &mut Value,
    effective: &mut RenderedIdentityEffectiveSettings,
    requested_viewport: ViewportSize,
) {
    let identity = &mut effective.resolved_settings;
    for key in ["session", "governor"] {
        settings_json[key] = identity[key].take();
    }
    for key in ["handler", "browser"] {
        settings_json["crawl"][key] = identity["crawl"][key].take();
    }
    settings_json["browser"]["viewport"] = json!(requested_viewport);

    // Disclose the settings actually sent after merging, plus the two
    // user-scoped controls applied through the isolated trial home.
    let mut resolved = settings_json.clone();
    resolved["browser_cache"]["verify"] = identity["browser_cache"]["verify"].take();
    resolved["security"] = identity["security"].take();
    *identity = resolved;
}
