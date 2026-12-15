//! Resolve Foxhound trial settings at the scopes consumed by the crawl and the Engine.

use std::path::Path;

use goodfetch_engine::home::Home;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::USER_CONFIGURATION;
use serde_json::{Value, json};

use super::{
    EngineTransportMode, FoxhoundScenarioSettings, foxhound_settings_for_scenario,
    validate_foxhound_default_settings_preserve_normal_work,
};
use crate::adapter::AdapterTrialSpec;
use crate::competitor::GuaranteeAxis;
use crate::schema::MicroError;
use crate::types::{
    BrowserCacheVerifyMode, RenderedIdentityEffectiveSettings, RenderedIdentityProfile,
    SessionRotationSettings, ViewportSize,
};
use crate::witness::rendered::{DEFAULT_RENDERED_VIEWPORT, build_rendered_identity_settings};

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
        let transport = match spec.extra.get("transport").and_then(Value::as_str) {
            Some("attached") => EngineTransportMode::Attached,
            _ => EngineTransportMode::Linked,
        };
        let mut crawl = foxhound_settings_for_scenario(
            &spec.scenario,
            spec.guarantee_axis,
            site_ip,
            hosts,
            spec.concurrency,
            transport,
        );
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
        let rendered_identity = if spec.scenario == "rendered" {
            Some(rendered_identity_from_spec(spec, &mut crawl.settings_json)?)
        } else {
            None
        };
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

/// A warm engine can reuse its temporary home only while both settings agree.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BrowserHomeSettings {
    sandbox: bool,
    cache_verify: BrowserCacheVerifyMode,
}

impl BrowserHomeSettings {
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

fn rendered_identity_from_spec(
    spec: &AdapterTrialSpec,
    settings_json: &mut Value,
) -> Result<RenderedIdentityEffectiveSettings, MicroError> {
    let profile = spec
        .extra
        .get("identity_profile")
        .and_then(Value::as_str)
        .and_then(RenderedIdentityProfile::parse)
        .unwrap_or(RenderedIdentityProfile::ActualDefaults);
    let contexts_per_process = spec
        .extra
        .get("contexts_per_process")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let browser_cache_verify = spec
        .extra
        .get("browser_cache_verify")
        .and_then(Value::as_str)
        .and_then(BrowserCacheVerifyMode::parse)
        .unwrap_or(BrowserCacheVerifyMode::Changed);
    let page_reuse = spec
        .extra
        .get("page_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let spare_page = spec
        .extra
        .get("spare_page")
        .and_then(Value::as_str)
        .unwrap_or("live");
    let require_sandbox = spec
        .extra
        .get("require_sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let rotation = SessionRotationSettings {
        max_uses: spec
            .extra
            .get("session_max_uses")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_uses),
        max_age_ms: spec
            .extra
            .get("session_max_age_ms")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_age_ms),
        max_error_score: spec
            .extra
            .get("session_max_error_score")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_error_score),
    };

    let effective = build_rendered_identity_settings(
        profile,
        spec.concurrency.max(1),
        contexts_per_process,
        rotation,
        page_reuse,
        spare_page,
        browser_cache_verify,
        require_sandbox,
    )
    .map_err(MicroError::InvalidArgument)?;
    let requested_viewport = requested_viewport_from_spec(spec);
    merge_rendered_identity_settings(settings_json, &effective, requested_viewport);
    Ok(effective)
}

fn requested_viewport_from_spec(spec: &AdapterTrialSpec) -> ViewportSize {
    spec.extra
        .get("viewport")
        .and_then(|vp| {
            let w = u32::try_from(vp.get("width")?.as_u64()?).ok()?;
            let h = u32::try_from(vp.get("height")?.as_u64()?).ok()?;
            if w == 0 || h == 0 {
                return None;
            }
            Some(ViewportSize {
                width: w,
                height: h,
            })
        })
        .unwrap_or(DEFAULT_RENDERED_VIEWPORT)
}

fn merge_rendered_identity_settings(
    settings_json: &mut Value,
    effective: &RenderedIdentityEffectiveSettings,
    requested_viewport: ViewportSize,
) {
    let Some(root) = settings_json.as_object_mut() else {
        return;
    };
    let session_concurrency_json = match effective.session_pool_concurrency {
        Some(n) => json!(n),
        None => Value::Null,
    };
    root.insert(
        "session".to_owned(),
        json!({
            "pool": {
                "growth": effective.session_pool_growth,
                "session_concurrency": session_concurrency_json,
                "affinity": effective.session_pool_affinity,
                "max_uses": effective.rotation.max_uses,
                "max_age": effective.rotation.max_age_ms,
                "max_error_score": effective.rotation.max_error_score,
            }
        }),
    );
    root.insert(
        "governor".to_owned(),
        json!({
            "browser": {
                "contexts_per_process": effective.contexts_per_process,
            }
        }),
    );
    if let Some(crawl_obj) = root.get_mut("crawl").and_then(Value::as_object_mut) {
        crawl_obj.insert(
            "handler".to_owned(),
            json!({ "concurrency": effective.concurrent_pages }),
        );
        crawl_obj.insert(
            "browser".to_owned(),
            json!({
                "page_reuse": effective.page_reuse,
                "spare_page": effective.spare_page,
            }),
        );
    }
    let browser_entry = root
        .entry("browser".to_owned())
        .or_insert_with(|| json!({}));
    if let Some(browser_obj) = browser_entry.as_object_mut() {
        browser_obj.insert(
            "viewport".to_owned(),
            json!({
                "width": requested_viewport.width,
                "height": requested_viewport.height,
            }),
        );
    }
}
