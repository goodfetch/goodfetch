//! The resolver (ADR 0028 as amended): every key the Run's Product honours
//! takes its built-in default, then the Operator policy's value, then user
//! and project configuration's, the Recipe's and the run's, each higher
//! layer winning only where no lower layer locked the value, within an
//! Operator policy's cap, a Recipe's exposed bounds and the key's own
//! authority: which layers may set it, and whether a Recipe or the run
//! may only narrow it. A pure function of its layers.
//!
//! Size: one concern, the order of the layers and every rule that limits
//! one over another, so a key's authority, caps and bounds read side by
//! side.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;

use goodfetch_protocol::audit::AUDIT_RETENTION;
use goodfetch_protocol::browser_cache::MAX_UNUSED_AGE;
use goodfetch_protocol::catalog::{Authority, Product, Setting, ValueKind};
use goodfetch_protocol::connection::TIMEOUT_HELLO;
use goodfetch_protocol::entries::{
    ANALYSIS_BUDGET_RULE, PRESET_SOURCES, PresetSource, YIELDING, others_part,
    plugin_kind_chosen_by,
};
use goodfetch_protocol::governor::{SAMPLE_INTERVAL, THREAD_COUNT_SHAPE, ThreadCount};
use goodfetch_protocol::page::EXTRACTOR_NAME_SHAPE;
use goodfetch_protocol::plugin::hook::HOOKS;
use goodfetch_protocol::plugin::settings::PLUGINS;
use goodfetch_protocol::politeness::POLITENESS_DEGRADED_MAX;
use goodfetch_protocol::recipe::RecipeManifest;
use goodfetch_protocol::run::durability::{
    BATCH_THRESHOLD_SHAPE, BatchThreshold, RUN_STATE_COMMIT_INTERVAL,
};
use goodfetch_protocol::run::{
    RUN_STATE_BATCH_BYTES, RUN_STATE_BATCH_INTERVAL, RUN_STATE_BATCH_PAGES,
    RUN_STATE_BATCH_PER_ATTEMPT, RUN_STATE_MEMORY_BUDGET,
};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::TIMEOUT_SECRET;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    ExplainedSetting, Exposure, RunOrigin, SESSION_SOURCE, SettingLimit, SettingPreset,
    SettingsExplanation, SettingsFile, SettingsLayer, TIMEOUT_CLOSE, TIMEOUT_FIRST_BYTE,
    TIMEOUT_LAUNCH, TIMEOUT_PLUGIN, WeakenedSetting,
};
use serde_json::Value;

use super::error::SettingsError;
use super::hosts;
use super::keys::{self, Key};
use super::values::{Given, Values, by_entry, check_plugin_entries, over};

/// An Operator policy: what it sets, locks and caps, and its per-Group-member
/// machine-specific settings (ADRs 0028 and 0055).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Policy {
    /// The values it sets.
    pub settings: Values,
    /// The values it sets and locks.
    pub lock: Values,
    /// Its caps on counts and durations.
    pub cap: Values,
    /// Machine-specific settings scoped to named Group members (`[group_member.<name>]`).
    pub group_members: BTreeMap<String, Values>,
    /// Its version, which the run report names.
    pub version: Option<String>,
    /// Its `[managed]` table, which marks it managed and names the install
    /// Limits each engine of its major writes to the Usage ledger.
    pub managed: Option<goodfetch_protocol::usage::Managed>,
}

/// Whether a setting of `kind` accepts an Operator policy cap (a count or a
/// duration).
const fn can_cap(kind: &ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::Count | ValueKind::CountUpTo(_) | ValueKind::Duration
    )
}

impl Policy {
    /// Checks that each cap is on a count or a duration, the only kinds a
    /// cap bounds.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a cap on any other kind.
    pub fn check_caps(&self) -> Result<(), SettingsError> {
        for name in self.cap.keys() {
            let capped = keys::find(name).map(|key| key.setting.kind);
            if !capped.as_ref().is_some_and(can_cap) {
                return Err(SettingsError::Invalid {
                    key: (*name).to_owned(),
                    layer: Some(SettingsLayer::OperatorPolicy),
                    reason: "only a count or a duration takes a cap; lock it instead".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// The Recipe whose manifest opened a Run: its name and the Product its
/// manifest declares (ADR 0096).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunRecipe {
    /// The Recipe's name.
    pub name: String,
    /// The Product its manifest names.
    pub product: Product,
}

/// A Recipe's layer: the settings it declares, locked unless exposed, those it
/// exposes with their bounds (ADR 0028), and the Secret placeholder names it
/// declares without binding (ADR 0092).
#[derive(Clone, Debug, PartialEq)]
pub struct Recipe {
    name: String,
    product: Product,
    declared: Values,
    expose: BTreeMap<&'static str, Exposure>,
    declared_placeholders: BTreeSet<String>,
}

/// Whether `exposure` carries no bounds (`minimum`, `maximum`, or `one_of`).
fn is_empty_exposure(exposure: &Exposure) -> bool {
    exposure.minimum.is_none() && exposure.maximum.is_none() && exposure.one_of.is_empty()
}

/// Validates a Recipe `expose` entry declaring a Secret placeholder name
/// (`secrets.placeholders.<name>`) without binding or bounds (ADR 0092).
fn read_declared_placeholder(
    name: &str,
    placeholder: &str,
    exposure: &Exposure,
    manifest_product: Product,
    engine: Product,
) -> Result<String, SettingsError> {
    if placeholder.trim().is_empty() {
        return Err(SettingsError::Invalid {
            key: name.to_owned(),
            layer: Some(SettingsLayer::Recipe),
            reason:
                "a Recipe placeholder declaration must name a placeholder after `secrets.placeholders.`"
                    .to_owned(),
        });
    }
    if !is_empty_exposure(exposure) {
        return Err(SettingsError::Invalid {
            key: name.to_owned(),
            layer: Some(SettingsLayer::Recipe),
            reason: "a Recipe declares a Secret placeholder without bounds or bindings; leave its exposure table empty"
                .to_owned(),
        });
    }
    let key = keys::find(SECRETS_PLACEHOLDERS.name)
        .expect("invariant: `secrets.placeholders` is in the catalog");
    if !engine.contains(key.product) {
        return Err(SettingsError::NotInProduct {
            key: name.to_owned(),
            needs: key.product,
        });
    }
    if !manifest_product.contains(key.product) {
        return Err(not_applicable_for_product(
            name,
            SettingsLayer::Recipe,
            key.product,
            manifest_product,
        ));
    }
    Ok(placeholder.to_owned())
}

impl Recipe {
    /// Reads `manifest`'s settings, on an engine of `engine`.
    ///
    /// # Errors
    ///
    /// `not_in_product` for a Recipe that names a Product `engine` lacks
    /// (ADR 0096), and the refusals of [`Values::read`] for its keys.
    pub fn read(manifest: &RecipeManifest, engine: Product) -> Result<Self, SettingsError> {
        if !engine.contains(manifest.product) {
            return Err(SettingsError::NotInProduct {
                key: manifest.name.clone(),
                needs: manifest.product,
            });
        }
        let declared = Values::read(SettingsLayer::Recipe, &manifest.settings, engine)?;
        let mut expose = BTreeMap::new();
        let mut declared_placeholders = BTreeSet::new();
        for (name, exposure) in &manifest.expose {
            if let Some(placeholder) = name.strip_prefix("secrets.placeholders.") {
                let declared_name = read_declared_placeholder(
                    name,
                    placeholder,
                    exposure,
                    manifest.product,
                    engine,
                )?;
                declared_placeholders.insert(declared_name);
                continue;
            }
            if name == SECRETS_PLACEHOLDERS.name && !is_empty_exposure(exposure) {
                return Err(SettingsError::Invalid {
                    key: name.clone(),
                    layer: Some(SettingsLayer::Recipe),
                    reason: "a Recipe exposes `secrets.placeholders` without bounds or bindings; leave its exposure table empty"
                        .to_owned(),
                });
            }
            let key = keys::find(name).ok_or_else(|| SettingsError::Unknown {
                key: name.clone(),
                layer: Some(SettingsLayer::Recipe),
                closest: keys::closest(name).map(str::to_owned),
            })?;
            if !engine.contains(key.product) {
                return Err(SettingsError::NotInProduct {
                    key: name.clone(),
                    needs: key.product,
                });
            }
            if let Some((_, needs)) = plugin_kind_chosen_by(name)
                && !manifest.product.contains(needs)
            {
                return Err(SettingsError::NotInProduct {
                    key: name.clone(),
                    needs,
                });
            }
            if !manifest.product.contains(key.product) {
                return Err(not_applicable_for_product(
                    name,
                    SettingsLayer::Recipe,
                    key.product,
                    manifest.product,
                ));
            }
            expose.insert(key.setting.name, exposure.clone());
        }
        Ok(Self {
            name: manifest.name.clone(),
            product: manifest.product,
            declared,
            expose,
            declared_placeholders,
        })
    }

    /// Restores a Recipe layer carrying only its persisted identity (`name`
    /// and `product`) for a resumed Run (ADR 0096).
    ///
    /// # Errors
    ///
    /// `not_in_product` when `engine` lacks `identity.product`.
    pub(crate) fn from_identity(
        identity: &RunRecipe,
        engine: Product,
    ) -> Result<Self, SettingsError> {
        if !engine.contains(identity.product) {
            return Err(SettingsError::NotInProduct {
                key: identity.name.clone(),
                needs: identity.product,
            });
        }
        Ok(Self {
            name: identity.name.clone(),
            product: identity.product,
            declared: Values::default(),
            expose: BTreeMap::new(),
            declared_placeholders: BTreeSet::new(),
        })
    }

    /// The Recipe's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The Product the Recipe's manifest names (ADR 0096).
    pub fn product(&self) -> Product {
        self.product
    }

    /// Marks this Recipe's declared settings as supplied by a Client acting
    /// for a model (ADR 0092), so inline Recipe manifests cannot widen a
    /// model's authority beyond the run layer.
    #[must_use]
    pub(crate) fn for_model(mut self) -> Self {
        self.declared = self.declared.from_model();
        self
    }

    /// The Secret placeholder names this Recipe declares without binding
    /// (ADR 0092).
    pub fn declared_placeholders(&self) -> &BTreeSet<String> {
        &self.declared_placeholders
    }
}

/// The defaults an engine gives in place of the catalog's: those it chose
/// for its host, such as the encrypted local file's
/// `run_state.key_reference` on a host with no OS keychain, and those of
/// its Product version, such as `daemon.address`'s port; still the default
/// layer's, as `config explain` shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostDefaults(BTreeMap<&'static str, Value>);

impl HostDefaults {
    /// The same, with `value` in place of `setting`'s catalog default.
    #[must_use]
    pub fn with(mut self, setting: &Setting, value: Value) -> Self {
        self.0.insert(setting.name, value);
        self
    }

    /// The same, with each of `other`'s defaults in place of its own.
    #[must_use]
    pub fn and(mut self, other: Self) -> Self {
        self.0.extend(other.0);
        self
    }

    /// Whether this host gives `setting` a default of its own.
    fn gives(&self, setting: &Setting) -> bool {
        self.0.contains_key(setting.name)
    }

    /// The default of `setting` on this host.
    pub fn of(&self, setting: &Setting) -> Value {
        self.0
            .get(setting.name)
            .cloned()
            .unwrap_or_else(|| (setting.default)())
    }
}

/// Every layer a Run's settings resolve through.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layers {
    /// The defaults this host gives in place of the catalog's.
    pub host: HostDefaults,
    /// The Operator policy.
    pub operator_policy: Policy,
    /// User configuration.
    pub user_configuration: Values,
    /// This Group member's own machine-specific settings (ADRs 0028 and 0055).
    pub group_member: Values,
    /// Project configuration.
    pub project_configuration: Values,
    /// The Recipe, when the Run is one's.
    pub recipe: Option<Recipe>,
    /// The run layer's values with the origin `registered`, the lowest of
    /// its origins: the setting that alone chooses a Plugin kind, set to
    /// the Connection's only SDK handler of that kind (ADR 0104's amendment
    /// of ADR 0083). Every value of `run` replaces one; configuration does
    /// not, and a lock wins over one with no refusal.
    pub registered: Values,
    /// The Connection's own settings at the run layer, resolved beneath `run`
    /// with the Connection's own authority so a per-call model invocation on a
    /// shared SDK Connection inherits trusted Connection settings (ADR 0092).
    pub connection: Values,
    /// The run itself.
    pub run: Values,
}

/// One key's effective value.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    /// The value.
    pub value: Value,
    /// The layer that set it.
    pub layer: SettingsLayer,
    /// For a setting whose layers set each entry on its own, as `plugins`
    /// does, the layer that set each entry of its value.
    pub entries: BTreeMap<String, SettingsLayer>,
    /// Of those entries, the ones a Client acting for a model gave (ADR
    /// 0092).
    pub entries_for_model: BTreeSet<String>,
    /// For the run layer, where it came from.
    pub origin: Option<RunOrigin>,
    /// When a level's preset gave it, at `layer`, that level (ADR 0142).
    pub preset: Option<SettingPreset>,
    /// Whether a Client acting for a model gave it: in the run layer, or
    /// in the project configuration it sent (ADR 0092).
    pub for_model: bool,
    /// The layer that locked it.
    pub locked_by: Option<SettingsLayer>,
    /// The Operator policy's cap on it.
    pub cap: Option<Value>,
    /// The smallest Product that honours it.
    pub product: Product,
    /// Whether its value weakens a guarantee or switches off a costly
    /// control.
    pub weakens: bool,
}

/// A key a configuration file holds that only the other Product honours,
/// listed, never applied (ADR 0087).
#[derive(Clone, Debug, PartialEq)]
pub struct Unapplied {
    /// The value its highest layer wrote.
    pub value: Value,
    /// That layer.
    pub layer: SettingsLayer,
    /// The Product that honours it.
    pub product: Product,
}

/// Every effective value of a Run, or of an engine before any Run.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    settings: BTreeMap<&'static str, Effective>,
    unapplied: BTreeMap<&'static str, Unapplied>,
    policy_version: Option<String>,
    /// The Recipe whose layer took part, when the Run is one's (ADR 0096).
    recipe: Option<RunRecipe>,
    /// Whether the Client that opened the Run reached an Exposed Daemon's
    /// address (ADR 0049).
    exposed: bool,
    /// Keys explicitly set at the Session scope beneath the Run (ADR 0083;
    /// issue #3082), which sit closer than a Run-layer key when computing
    /// `yields_to` overruling.
    session_keys: BTreeSet<&'static str>,
}

impl Resolved {
    /// `setting`'s effective value, with the layer that set it, when the
    /// Run's Product honours it.
    pub fn effective(&self, setting: &Setting) -> Option<&Effective> {
        self.settings.get(setting.name)
    }

    /// The layer behind [`Self::get`], including the catalog default for
    /// settings the Run's Product does not honour.
    #[must_use]
    pub fn layer_or_default(&self, setting: &Setting) -> SettingsLayer {
        self.effective(setting)
            .map_or(SettingsLayer::Default, |effective| effective.layer)
    }

    /// The effective value of the setting named `name`, when the Product
    /// honours it.
    pub(crate) fn effective_named(&self, name: &str) -> Option<&Effective> {
        self.settings.get(name)
    }

    /// Records a setting inherited from a higher scope (such as a Connection's
    /// `sinks` on a Collie Run) that does not apply to this Run, so
    /// `config.explain` lists it as unapplied / inactive (ADR 0103).
    pub(crate) fn add_unapplied(&mut self, key: &'static str, unapplied: Unapplied) {
        self.unapplied.insert(key, unapplied);
    }

    /// Returns a copy of these resolved settings with any tightened Operator
    /// policy caps in `caps` applied downward-only (ADR 0031), or `None` when
    /// no effective value exceeds a cap in `caps`.
    ///
    /// Loosened or absent caps never widen a value the Run already resolved
    /// under, and `policy_version` stays the one the Run opened with.
    #[must_use]
    pub fn with_tightened_caps(&self, caps: &Values) -> Option<Self> {
        let mut tightened = None;
        for (name, cap) in caps.applied() {
            if let Some(effective) = self.tighten_value(&mut tightened, name, cap) {
                effective.layer = SettingsLayer::OperatorPolicy;
                effective.origin = None;
                effective.preset = None;
                effective.for_model = false;
                effective.cap = Some(cap.clone());
                effective.weakens = keys::find(name)
                    .and_then(|key| key.setting.weakens)
                    .is_some_and(|weakens| weakens(&effective.value));
            }
        }
        tightened
    }

    /// Merges any strictly tighter count or duration bounds from `candidate`
    /// downward-only into `self`, preserving every other setting and never
    /// widening an existing bound. Returns `None` when nothing tightens.
    #[must_use]
    pub(crate) fn tighten_from(&self, candidate: &Self) -> Option<Self> {
        let mut tightened = None;
        for key in keys::all().filter(|key| can_cap(&key.setting.kind)) {
            let name = key.setting.name;
            let Some(incoming) = candidate.settings.get(name) else {
                continue;
            };
            if let Some(effective) = self.tighten_value(&mut tightened, name, &incoming.value) {
                effective.layer = incoming.layer;
                effective.origin.clone_from(&incoming.origin);
                effective.preset.clone_from(&incoming.preset);
                effective.for_model = incoming.for_model;
                effective.cap.clone_from(&incoming.cap);
                effective.weakens = key
                    .setting
                    .weakens
                    .is_some_and(|weakens| weakens(&effective.value));
            }
        }
        tightened
    }

    /// Keep the Run's opening policy version. Clone the settings only on the
    /// first decrease, leaving the caller to record where each bound came from.
    fn tighten_value<'a>(
        &self,
        tightened: &'a mut Option<Self>,
        name: &str,
        value: &Value,
    ) -> Option<&'a mut Effective> {
        let bound = value.as_u64()?;
        if !above(&self.settings.get(name)?.value, bound) {
            return None;
        }
        let resolved = tightened.get_or_insert_with(|| self.clone());
        let effective = resolved.settings.get_mut(name)?;
        effective.value = value.clone();
        Some(effective)
    }

    /// The layer that set the entry `entry` of `setting`, one whose layers
    /// set each entry on its own, as `plugins` does; none for an entry no
    /// layer set.
    pub fn entry_layer(&self, setting: &Setting, entry: &str) -> Option<SettingsLayer> {
        self.effective(setting)?.entries.get(entry).copied()
    }

    /// Whether a Client acting for a model gave the entry `entry` of
    /// `setting`, as [`Self::entry_layer`] reads it (ADR 0092).
    pub fn entry_for_model(&self, setting: &Setting, entry: &str) -> bool {
        self.effective(setting)
            .is_some_and(|effective| effective.entries_for_model.contains(entry))
    }

    /// Derives every engine wait duration from these resolved settings
    /// (ADR 0059).
    #[must_use]
    pub fn waits(&self) -> crate::waits::Waits {
        crate::waits::Waits::from_inputs(crate::waits::WaitInputs {
            timeout_hello: self.get(&TIMEOUT_HELLO),
            timeout_close: self.get(&TIMEOUT_CLOSE),
            timeout_launch: self.get(&TIMEOUT_LAUNCH),
            timeout_secret: self.get(&TIMEOUT_SECRET),
            timeout_plugin: self.get(&TIMEOUT_PLUGIN),
            timeout_first_byte: self.get(&TIMEOUT_FIRST_BYTE),
            max_unused_age: self.get(&MAX_UNUSED_AGE),
            audit_retention: self.get(&AUDIT_RETENTION),
            governor_sample_interval: self.get(&SAMPLE_INTERVAL),
            politeness_degraded_max: self.get(&POLITENESS_DEGRADED_MAX),
            run_state_commit_interval: self.get(&RUN_STATE_COMMIT_INTERVAL),
        })
    }

    /// Each `timeout.*` Duration setting the Product honours that resolves a
    /// timeout, with its value and the layer that set it, in the catalog's
    /// order: what `hello`'s result reports, so a Client bounds a call it
    /// queues with no timeout of its own (issue 3193).
    pub fn timeouts(&self) -> Vec<SettingLimit> {
        keys::all()
            .map(|key| key.setting)
            .filter(|setting| {
                setting.kind == ValueKind::Duration && setting.name.starts_with("timeout.")
            })
            .filter_map(|setting| {
                let effective = self.settings.get(setting.name)?;
                effective.value.as_u64()?;
                Some(SettingLimit {
                    key: setting.name.to_owned(),
                    value: effective.value.clone(),
                    layer: effective.layer,
                    origin: effective.origin,
                })
            })
            .collect()
    }

    /// `setting`'s value as it is written, its catalog default where the
    /// Run's Product does not honour it.
    pub fn value(&self, setting: &Setting) -> &Value {
        self.settings
            .get(setting.name)
            .map_or_else(|| keys::default_of(setting), |effective| &effective.value)
    }

    /// Whether `fetch.strict_http` is enabled for this Run (Spec #4754 /
    /// #4850; ADR 0048). Always `false` on plain `Product::Collie` Runs via
    /// catalog default.
    #[must_use]
    pub fn is_strict_http(&self) -> bool {
        self.get::<bool>(goodfetch_protocol::entries::STRICT_HTTP_RULE.setting)
    }

    /// `setting`'s value as `T`, its catalog default where the Run's
    /// Product does not honour it: `T` is the Rust type of its kind, such
    /// as `u64` for a count, and an `Option` of it exactly when the setting
    /// is clearable, `None` meaning cleared.
    ///
    /// # Panics
    ///
    /// When `T` is not the type of `setting`'s kind and clearability, a
    /// mistake of the reading code, never of a layer's values.
    pub fn get<'a, T: SettingValue<'a>>(&'a self, setting: &Setting) -> T {
        read(setting, self.value(setting))
    }

    /// `setting`'s value as host names, each with its addresses, as
    /// `network.resolve` holds them (ADR 0059), from which a resolver's
    /// mapping is built; empty when it holds none.
    pub fn hosts(&self, setting: &Setting) -> Vec<(String, Vec<IpAddr>)> {
        self.value(setting)
            .as_object()
            .into_iter()
            .flatten()
            .map(|(host, addresses)| {
                let addresses = addresses
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|address| address.as_str()?.parse().ok())
                    .collect();
                (host.clone(), addresses)
            })
            .collect()
    }

    /// The settings of a scope opened beneath these, such as one Session
    /// of the Run: `own`, the scope's own values at the run layer, each
    /// taken over the value here unless a lower layer locked or capped it,
    /// and within its key's authority, so a Client acting for a model sets
    /// none a model may not (ADRs 0028, 0083 and 0092).
    ///
    /// # Errors
    ///
    /// `setting_locked` for a value a lower layer locked or capped, or that
    /// its key's authority refuses `own`; `setting_not_applicable` for a key
    /// these settings' Product does not honour; `capability_unavailable`
    /// for a key whose feature the engine does not build yet
    /// ([`Resolved::refuse_unbuilt`]).
    pub fn beneath(&self, own: &Values) -> Result<Self, SettingsError> {
        let mut beneath = self.clone();
        beneath.apply_run_values(own)?;
        beneath.session_keys.extend(own.keys());
        Ok(beneath)
    }

    /// Validates `own`, a nearer scope's values at the run layer, against
    /// locks, caps, authority, Product applicability, and unbuilt features
    /// without cloning the resolved settings map.
    ///
    /// # Errors
    ///
    /// Same as [`Resolved::beneath`].
    pub fn check_beneath(&self, own: &Values) -> Result<(), SettingsError> {
        let mut unbuilt_updates = Vec::new();
        for (name, value) in own.applied() {
            let effective = self.resolve_run_value(name, value, own.given())?;
            if keys::unbuilt().any(|(setting, _)| setting.name == name) {
                unbuilt_updates.push((name, effective));
            }
        }
        for (setting, feature) in keys::unbuilt() {
            let effective = unbuilt_updates
                .iter()
                .find(|(name, _)| *name == setting.name)
                .map(|(_, effective)| effective)
                .or_else(|| self.settings.get(setting.name));
            let Some(effective) = effective else {
                continue;
            };
            let default = (setting.default)();
            if effective.layer == SettingsLayer::Default || effective.value == default {
                continue;
            }
            return Err(SettingsError::Unavailable {
                key: setting.name.to_owned(),
                layer: effective.layer,
                feature: feature.to_owned(),
                fix: format!("`{}: {default}`", setting.name),
            });
        }
        Ok(())
    }

    /// Resolves a single run-layer setting `name` = `value` over `self`.
    fn resolve_run_value(
        &self,
        name: &'static str,
        value: &Value,
        given: Given,
    ) -> Result<Effective, SettingsError> {
        let (Some(key), Some(effective)) = (keys::find(name), self.settings.get(name)) else {
            return Err(SettingsError::NotApplicable {
                key: name.to_owned(),
                layer: SettingsLayer::Run,
                fix: format!("`{name}` does not apply to this Run's Product; leave it out"),
            });
        };
        let mut state = State {
            effective: effective.clone(),
            locked: effective
                .locked_by
                .map(|layer| limit(name, &effective.value, layer)),
            cap: effective
                .cap
                .as_ref()
                .map(|cap| limit(name, cap, SettingsLayer::OperatorPolicy)),
            exposure: None,
        };
        take(&mut state, key, SettingsLayer::Run, value, Some(given))?;
        Ok(state.effective)
    }

    /// Enforce current authority, locks and caps for both a nearer scope and
    /// settings inherited from a Run file or Checkpoint.
    pub(super) fn apply_run_values(&mut self, own: &Values) -> Result<(), SettingsError> {
        for (name, value) in own.applied() {
            let effective = self.resolve_run_value(name, value, own.given())?;
            self.settings.insert(name, effective);
        }
        self.refuse_unbuilt()
    }

    /// The settings of an already-opened Session beneath this Run: its own
    /// `settings` map (`origin: settings`) and optional `source` argument
    /// (`origin: argument`; `None` inherits the Run's `session.source`,
    /// `Some(None)` clears it to `null`, `Some(Some(source))` sets it),
    /// overlaid over this Run's effective values while preserving lower-layer
    /// locks and caps (ADR 0083; issue #3082).
    #[must_use]
    pub fn for_session(&self, own: &Values, own_source: Option<&Option<SessionSource>>) -> Self {
        let mut beneath = self.clone();
        let given = own.given();
        for (name, value) in own.applied() {
            let (Some(key), Some(effective)) = (keys::find(name), beneath.settings.get_mut(name))
            else {
                continue;
            };
            let next = over(key.setting, &effective.value, value);
            apply_effective(
                effective,
                key.setting,
                SettingsLayer::Run,
                value,
                next,
                given,
            );
            beneath.session_keys.insert(name);
        }
        if let Some(source) = own_source
            && let Some(effective) = beneath.settings.get_mut(SESSION_SOURCE.name)
        {
            let value = match source {
                Some(source) => serde_json::to_value(source.redacted())
                    .expect("invariant: SessionSource serializes to JSON"),
                None => Value::Null,
            };
            let source_given = Given {
                origin: Some(RunOrigin::Argument),
                ..given
            };
            apply_effective(
                effective,
                &SESSION_SOURCE,
                SettingsLayer::Run,
                &value,
                value.clone(),
                source_given,
            );
            beneath.session_keys.insert(SESSION_SOURCE.name);
        }
        beneath
    }

    /// Refuses these settings when one whose feature the engine does not
    /// build yet (`Setting::unbuilt`) is set away
    /// from its default: nothing reads it, so the scope would open as if
    /// the value applied (ADR 0083).
    ///
    /// # Errors
    ///
    /// `capability_unavailable` naming the first such key, the layer that
    /// set it and its default.
    pub fn refuse_unbuilt(&self) -> Result<(), SettingsError> {
        for (setting, feature) in keys::unbuilt() {
            let Some(effective) = self.settings.get(setting.name) else {
                continue;
            };
            let default = (setting.default)();
            if effective.layer == SettingsLayer::Default || effective.value == default {
                continue;
            }
            return Err(SettingsError::Unavailable {
                key: setting.name.to_owned(),
                layer: effective.layer,
                feature: feature.to_owned(),
                fix: format!("`{}: {default}`", setting.name),
            });
        }
        Ok(())
    }

    /// Whether the Run is a Recipe's.
    pub fn recipe_run(&self) -> bool {
        self.recipe.is_some()
    }

    /// The Recipe whose manifest opened this Run, if any (ADR 0096).
    pub fn recipe(&self) -> Option<&RunRecipe> {
        self.recipe.as_ref()
    }

    /// Whether the Client that opened the Run reached an Exposed Daemon's
    /// address (ADR 0049), whose loopback is not the program's own machine
    /// (ADR 0056).
    pub fn on_an_exposed_daemon(&self) -> bool {
        self.exposed
    }

    /// The same, opened by a Client that reached an Exposed Daemon's
    /// address.
    #[must_use]
    pub(crate) fn opened_on_an_exposed_daemon(mut self) -> Self {
        self.exposed = true;
        self
    }

    /// The version of the Operator policy it resolved under.
    pub fn policy_version(&self) -> Option<&str> {
        self.policy_version.as_deref()
    }

    /// Each setting the Run's Product honours that is not fixed for its
    /// life, with its effective value and its catalog default, in
    /// declaration order: what a resume may change (ADR 0102).
    pub(crate) fn changeable(
        &self,
    ) -> impl Iterator<Item = (&'static str, &Effective, &'static Value)> {
        keys::all()
            .map(|key| key.setting)
            .filter(|setting| !setting.fixed_for_run)
            .filter_map(|setting| {
                let effective = self.settings.get(setting.name)?;
                Some((setting.name, effective, keys::default_of(setting)))
            })
    }

    /// Every setting whose value weakens a guarantee or switches off a
    /// costly control, with its value, layer and origin, which the results
    /// it touches are marked with (ADR 0028).
    pub fn weakened(&self) -> Vec<WeakenedSetting> {
        self.settings
            .iter()
            .filter(|(_, effective)| effective.weakens)
            .map(|(key, effective)| WeakenedSetting {
                key: (*key).to_owned(),
                value: explain_value(key, &effective.value),
                layer: effective.layer,
                origin: effective.origin,
                preset: effective.preset.clone(),
            })
            .collect()
    }

    /// What `config explain` shows for the keys `prefixes` name (every key
    /// when empty), with the files read.
    pub fn explain(&self, prefixes: &[String], files: Vec<SettingsFile>) -> SettingsExplanation {
        let wanted = |key: &str| {
            prefixes.is_empty()
                || prefixes.iter().any(|prefix| {
                    key == prefix
                        || key
                            .strip_prefix(prefix.as_str())
                            .is_some_and(|rest| rest.starts_with('.'))
                })
        };
        let mut settings: Vec<ExplainedSetting> = self
            .settings
            .iter()
            .map(|(key, effective)| ExplainedSetting {
                key: (*key).to_owned(),
                products: honouring(effective.product),
                applied: true,
                value: explain_value(key, &effective.value),
                layer: effective.layer,
                origin: effective.origin,
                preset: effective.preset.clone(),
                locked_by: effective.locked_by,
                cap: effective.cap.clone(),
                weakens: effective.weakens,
                user_settable: effective.locked_by.is_none() && user_settable(key),
                fixed_for_run: keys::fixed_for_run(key),
                yields_to: self.yields_to(key, effective),
                inactive: Vec::new(),
                note: self.note(key, effective),
            })
            .chain(
                self.unapplied
                    .iter()
                    .map(|(key, unapplied)| ExplainedSetting {
                        key: (*key).to_owned(),
                        products: honouring(unapplied.product),
                        applied: false,
                        value: explain_value(key, &unapplied.value),
                        layer: unapplied.layer,
                        origin: None,
                        preset: None,
                        locked_by: None,
                        cap: None,
                        weakens: false,
                        user_settable: false,
                        fixed_for_run: keys::fixed_for_run(key),
                        yields_to: None,
                        inactive: Vec::new(),
                        note: None,
                    }),
            )
            .filter(|setting| wanted(&setting.key))
            .collect();
        settings.sort_by(|left, right| left.key.cmp(&right.key));
        SettingsExplanation {
            policy_version: self.policy_version.clone(),
            files,
            settings,
            plugins: Vec::new(),
        }
    }

    /// Derived note for `config explain` when two settings combine into a
    /// concrete figure (spec #2194).
    fn note(&self, key: &str, effective: &Effective) -> Option<String> {
        if key != ANALYSIS_BUDGET_RULE.scope.name
            || effective.value.as_str() != Some(ANALYSIS_BUDGET_RULE.all_bodies)
        {
            return None;
        }
        let budget: Option<u64> = self.get(ANALYSIS_BUDGET_RULE.max_pending_bytes);
        let max_body: u64 = self.get(ANALYSIS_BUDGET_RULE.max_body_size);
        let budget = budget?;
        if max_body == 0 || budget < max_body {
            return None;
        }
        let concurrent = budget / max_body;
        Some(format!("at most {concurrent} requests download at once"))
    }

    /// The setting `key`'s value, `effective` for the Run, yields to, with
    /// its value and layer: the first rule of [`YIELDING`] whose values
    /// hold it and whose setting holds a value it yields to, unless its
    /// overruling setting holds an overruling value at a closer layer
    /// (#2418; spec #599). A built-in default yields to nothing.
    fn yields_to(&self, key: &str, effective: &Effective) -> Option<SettingLimit> {
        if effective.layer == SettingsLayer::Default {
            return None;
        }
        YIELDING
            .into_iter()
            .filter(|rule| rule.key.name == key && (rule.when)(&effective.value))
            .find_map(|rule| {
                let to = self
                    .effective(rule.to)
                    .filter(|to| (rule.to_values)(&to.value))?;
                let overruled = rule.unless.as_ref().is_some_and(|unless| {
                    self.effective(unless.by).is_some_and(|by| {
                        (by.layer, self.session_keys.contains(unless.by.name))
                            > (to.layer, self.session_keys.contains(rule.to.name))
                            && (unless.when)(&by.value)
                    })
                });
                (!overruled).then(|| SettingLimit {
                    key: rule.to.name.to_owned(),
                    value: explain_value(rule.to.name, &to.value),
                    layer: to.layer,
                    origin: to.origin,
                })
            })
    }
}

/// Redacts raw secret material (currently `session.source`'s `cookie_header`
/// `header`) before exposing a setting's value in `config.explain`,
/// `yields_to`, or `weakened` (STYLE.md; ADR 0092).
fn explain_value(key: &str, value: &Value) -> Value {
    if key == SESSION_SOURCE.name {
        SessionSource::redact_json_value(value)
    } else {
        value.clone()
    }
}

/// The Rust type a setting's values read as, by its kind: the reading of a
/// value the resolver let through, which a kind it reads always has.
pub trait SettingValue<'a>: Sized {
    /// Whether it reads a clearable setting, whose `null` it reads as
    /// cleared: only an `Option` does.
    const CLEARABLE: bool = false;

    /// Whether it reads values of `kind`.
    fn reads(kind: &ValueKind) -> bool;

    /// `value`, of a kind it reads, as this type.
    fn read(value: &'a Value) -> Option<Self>;
}

impl SettingValue<'_> for bool {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Boolean)
    }

    fn read(value: &Value) -> Option<Self> {
        value.as_bool()
    }
}

impl SettingValue<'_> for u64 {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Count | ValueKind::CountUpTo(_))
    }

    fn read(value: &Value) -> Option<Self> {
        value.as_u64()
    }
}

impl SettingValue<'_> for std::num::NonZeroU64 {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::CountFromOne)
    }

    fn read(value: &Value) -> Option<Self> {
        value.as_u64().and_then(Self::new)
    }
}

impl SettingValue<'_> for Duration {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Duration)
    }

    fn read(value: &Value) -> Option<Self> {
        value.as_u64().map(Duration::from_millis)
    }
}

/// Text, a choice's value, or an Extractor's name, which is text.
impl<'a> SettingValue<'a> for &'a str {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Text | ValueKind::Choice(_))
            || matches!(kind, ValueKind::Shape(shape) if **shape == EXTRACTOR_NAME_SHAPE)
    }

    fn read(value: &'a Value) -> Option<Self> {
        value.as_str()
    }
}

impl SettingValue<'_> for BatchThreshold {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Shape(shape) if **shape == BATCH_THRESHOLD_SHAPE)
    }

    fn read(value: &Value) -> Option<Self> {
        Self::read(value).ok()
    }
}

impl SettingValue<'_> for ThreadCount {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::Shape(shape) if **shape == THREAD_COUNT_SHAPE)
    }

    fn read(value: &Value) -> Option<Self> {
        Self::read(value).ok()
    }
}

impl SettingValue<'_> for SecretReference {
    fn reads(kind: &ValueKind) -> bool {
        matches!(kind, ValueKind::SecretReference)
    }

    fn read(value: &Value) -> Option<Self> {
        SecretReference::parse(value.as_str()?).ok()
    }
}

impl<'a, T: SettingValue<'a>> SettingValue<'a> for Option<T> {
    const CLEARABLE: bool = true;

    fn reads(kind: &ValueKind) -> bool {
        !T::CLEARABLE && T::reads(kind)
    }

    fn read(value: &'a Value) -> Option<Self> {
        if value.is_null() {
            Some(None)
        } else {
            T::read(value).map(Some)
        }
    }
}

/// `setting`'s catalog default as `T`, as [`Resolved::get`] reads it, for
/// a scope that resolved no settings.
///
/// # Panics
///
/// As [`Resolved::get`].
pub fn catalog_default<T: SettingValue<'static>>(setting: &Setting) -> T {
    read(setting, keys::default_of(setting))
}

/// `setting`'s value in `settings` as [`Resolved::get`] reads it, or its
/// catalog default when the scope resolved none, such as a Run started
/// with no settings.
///
/// # Panics
///
/// As [`Resolved::get`].
pub fn get_or_default<'a, T: SettingValue<'a>>(
    settings: Option<&'a Resolved>,
    setting: &Setting,
) -> T {
    settings.map_or_else(
        || read(setting, keys::default_of(setting)),
        |settings| settings.get(setting),
    )
}

/// `setting`'s catalog default as it is written.
pub fn catalog_value(setting: &Setting) -> &'static Value {
    keys::default_of(setting)
}

/// `value`, `setting`'s in a layer the resolver checked or its catalog
/// default, as `T`, as [`Resolved::get`] reads it.
///
/// # Panics
///
/// As [`Resolved::get`].
pub fn value_as<'a, T: SettingValue<'a>>(setting: &Setting, value: &'a Value) -> T {
    read(setting, value)
}

/// `value`, `setting`'s, as `T`.
fn read<'a, T: SettingValue<'a>>(setting: &Setting, value: &'a Value) -> T {
    let name = setting.name;
    assert!(
        T::reads(&setting.kind) && T::CLEARABLE == setting.clearable,
        "invariant: `{name}` ({:?}, clearable: {}) is read as `{}`",
        setting.kind,
        setting.clearable,
        std::any::type_name::<T>(),
    );
    T::read(value).unwrap_or_else(|| {
        panic!("invariant: the resolver lets only `{name}`'s kind through, not `{value}`")
    })
}

/// Whether user configuration may hold `key`, by its authority.
fn user_settable(key: &str) -> bool {
    keys::find(key).is_some_and(|found| {
        !matches!(
            found.setting.authority,
            Authority::OperatorPolicy
                | Authority::OperatorPolicyAlone
                | Authority::ProjectFileAlone
                | Authority::ConnectionAlone
                | Authority::Fixed
        )
    })
}

/// The Products that honour a key of `product`'s mark.
fn honouring(product: Product) -> Vec<Product> {
    [Product::Collie, Product::Foxhound]
        .into_iter()
        .filter(|honours| honours.contains(product))
        .collect()
}

/// Builds the `setting_not_applicable` error for a key belonging to `product`
/// that was set explicitly on a Run of `run` (ADRs 0083 and 0096).
fn not_applicable_for_product(
    name: &str,
    layer: SettingsLayer,
    product: Product,
    run: Product,
) -> SettingsError {
    SettingsError::NotApplicable {
        key: name.to_owned(),
        layer,
        fix: format!(
            "`{name}` applies to a {} Run only; leave it out of a {} Run",
            product.name(),
            run.name()
        ),
    }
}

/// Checks whether one explicit setting entry (`name`, `value`) asks for a
/// Plugin kind or Hook stage outside a Recipe's declared Product `run`
/// (ADR 0096).
///
/// Non-plugin Foxhound settings such as `crawl.max_requests` pass here so the
/// caller keeps ADR 0083's `setting_not_applicable` on a Foxhound engine
/// running a Collie-named Recipe.
///
/// # Errors
///
/// `not_in_product` for a setting that chooses a Plugin kind `run` lacks (such
/// as `fetch.backend` or `sinks`), or a `hooks` entry naming a Hook stage or
/// field `run` lacks (such as `sample_crawled_page`).
pub fn check_recipe_entry_in_product(
    name: &str,
    value: &Value,
    run: Product,
) -> Result<(), SettingsError> {
    if let Some((_, needs)) = plugin_kind_chosen_by(name)
        && !run.contains(needs)
    {
        return Err(SettingsError::NotInProduct {
            key: name.to_owned(),
            needs,
        });
    }
    if name == HOOKS.name
        && let Some(part) = others_part(&HOOKS, value, run)
    {
        return Err(SettingsError::NotInProduct {
            key: part.first,
            needs: part.needs,
        });
    }
    Ok(())
}

/// Resolves `layers` for a Run that needs `run` on an engine of `engine`.
///
/// # Errors
///
/// The first refusal, by key: `not_in_product` for a Plugin kind or Hook stage
/// outside a Recipe's declared Product (ADR 0096); `setting_locked` for a value
/// a lower layer locked, capped or reserved, or outside a Recipe's bounds;
/// `setting_not_applicable` for a key set in a layer that may not hold it,
/// or on a Run of a Product that does not honour it.
pub fn resolve(layers: &Layers, engine: Product, run: Product) -> Result<Resolved, SettingsError> {
    for (layer, values) in explicit_layers(layers) {
        for (name, value) in values.applied() {
            if layers.recipe.is_some() {
                check_recipe_entry_in_product(name, value, run)?;
            }
            let product = keys::find(name).map_or(Product::Collie, |key| key.product);
            if !run.contains(product) {
                return Err(not_applicable_for_product(name, layer, product, run));
            }
        }
    }
    let honoured = |key: &Key| engine.contains(key.product) && run.contains(key.product);
    let mut preset_selectors: Vec<(PresetSource, Effective)> = Vec::new();
    for source in PRESET_SOURCES {
        if let Some(key) = keys::find(source.setting.name).filter(honoured) {
            let effective = resolve_key(layers, key, None, run)?;
            preset_selectors.push((source, effective));
        }
    }
    let mut settings = BTreeMap::new();
    for key in keys::all().filter(honoured) {
        let effective = if let Some((_, effective)) = preset_selectors
            .iter()
            .find(|(source, _)| source.setting.name == key.setting.name)
        {
            effective.clone()
        } else {
            let unfolded = preset_selectors
                .iter()
                .find_map(|(source, effective)| unfolded(*source, effective, key));
            resolve_key(layers, key, unfolded.as_ref(), run)?
        };
        settings.insert(key.setting.name, effective);
    }
    refuse_unbounded_memory(&settings)?;
    Ok(Resolved {
        settings,
        unapplied: unapplied(layers, run),
        policy_version: layers.operator_policy.version.clone(),
        recipe: layers.recipe.as_ref().map(|recipe| RunRecipe {
            name: recipe.name.clone(),
            product: recipe.product,
        }),
        exposed: false,
        session_keys: BTreeSet::new(),
    })
}

/// Refuses a memory budget of 0 with every batch threshold `none` on the
/// batched path (`!run_state.batch.per_attempt`): no batch would be sealed and
/// nothing written may stay in memory, so nothing would ever leave it (spec
/// #2138, G-11 Q9; spec #4746, #4780). When `run_state.batch.per_attempt` is
/// true, the three batch thresholds are unused because each attempt is its own
/// batch.
///
/// # Errors
///
/// `setting_invalid` naming the budget, at its layer, and the three
/// thresholds.
fn refuse_unbounded_memory(
    settings: &BTreeMap<&'static str, Effective>,
) -> Result<(), SettingsError> {
    if settings
        .get(RUN_STATE_BATCH_PER_ATTEMPT.name)
        .and_then(|effective| effective.value.as_bool())
        == Some(true)
    {
        return Ok(());
    }
    let thresholds = [
        &RUN_STATE_BATCH_PAGES,
        &RUN_STATE_BATCH_INTERVAL,
        &RUN_STATE_BATCH_BYTES,
    ];
    let Some(budget) = settings.get(RUN_STATE_MEMORY_BUDGET.name) else {
        return Ok(());
    };
    let never = |setting: &Setting| {
        settings.get(setting.name).is_some_and(|effective| {
            BatchThreshold::read(&effective.value) == Ok(BatchThreshold::Never)
        })
    };
    if budget.value.as_u64() != Some(0) || !thresholds.into_iter().all(never) {
        return Ok(());
    }
    Err(SettingsError::Invalid {
        key: RUN_STATE_MEMORY_BUDGET.name.to_owned(),
        layer: Some(budget.layer),
        reason: format!(
            "a budget of 0 with `{}`, `{}` and `{}` all `none` never lets anything leave memory; \
             set a budget above 0 or one of those thresholds",
            RUN_STATE_BATCH_PAGES.name, RUN_STATE_BATCH_INTERVAL.name, RUN_STATE_BATCH_BYTES.name
        ),
    })
}

/// The layers whose values are explicit for the Run: the Recipe's, the
/// Connection's, and the run's.
fn explicit_layers(layers: &Layers) -> Vec<(SettingsLayer, &Values)> {
    let mut explicit = Vec::new();
    if let Some(recipe) = &layers.recipe {
        explicit.push((SettingsLayer::Recipe, &recipe.declared));
    }
    explicit.push((SettingsLayer::Run, &layers.connection));
    explicit.push((SettingsLayer::Run, &layers.run));
    explicit
}

fn unapplied(layers: &Layers, run: Product) -> BTreeMap<&'static str, Unapplied> {
    let policy = &layers.operator_policy;
    let mut unapplied = BTreeMap::new();
    for (layer, values) in [
        (SettingsLayer::OperatorPolicy, &policy.settings),
        (SettingsLayer::OperatorPolicy, &policy.lock),
        (SettingsLayer::UserConfiguration, &layers.user_configuration),
        (SettingsLayer::GroupMember, &layers.group_member),
        (
            SettingsLayer::ProjectConfiguration,
            &layers.project_configuration,
        ),
    ] {
        for (name, aside) in values.others() {
            unapplied.insert(
                name,
                Unapplied {
                    value: aside.value.clone(),
                    layer,
                    product: aside.product,
                },
            );
        }
        for (name, value) in values.applied() {
            if let Some(key) = keys::find(name)
                && !run.contains(key.product)
            {
                unapplied.insert(
                    name,
                    Unapplied {
                        value: value.clone(),
                        layer,
                        product: key.product,
                    },
                );
            } else if name == HOOKS.name
                && let Some(part) = others_part(&HOOKS, value, run)
            {
                unapplied.insert(
                    name,
                    Unapplied {
                        value: part.theirs,
                        layer,
                        product: part.needs,
                    },
                );
            }
        }
    }
    unapplied
}

/// A Durability level's value for one key of its preset, carried into that
/// key's resolution: the level unfolds at the layer that set it, and a lock
/// on it locks the key (ADR 0142).
struct Unfolded {
    preset: SettingPreset,
    value: Value,
    layer: SettingsLayer,
    /// Who gave the level, which gives the key as well.
    given: Given,
    locked_by: Option<SettingsLayer>,
}

/// What `source`'s effective value `selector` gives `key`, when its preset
/// sets that key.
fn unfolded(source: PresetSource, selector: &Effective, key: Key) -> Option<Unfolded> {
    let name = selector.value.as_str()?;
    let preset = (source.values)(name)
        .iter()
        .find(|preset| preset.setting.name == key.setting.name)?;
    Some(Unfolded {
        preset: SettingPreset {
            key: source.setting.name.to_owned(),
            value: selector.value.clone(),
        },
        value: (preset.value)(),
        layer: selector.layer,
        given: Given {
            origin: selector.origin,
            for_model: selector.for_model,
            run_authority: false,
        },
        locked_by: selector.locked_by,
    })
}

/// The value so far and what holds it.
struct State {
    effective: Effective,
    locked: Option<SettingLimit>,
    cap: Option<SettingLimit>,
    exposure: Option<Exposure>,
}

impl Unfolded {
    /// The level's value for the key, when the level was set at `layer`.
    fn at(unfolded: Option<&Self>, layer: SettingsLayer) -> Option<&Self> {
        unfolded.filter(|unfolded| unfolded.layer == layer)
    }

    /// Whether `layer` locks the level, and so the key.
    fn locks_at(unfolded: Option<&Self>, layer: SettingsLayer) -> bool {
        unfolded.is_some_and(|unfolded| unfolded.locked_by == Some(layer))
    }
}

/// Strips parts of `value` that only a Product `run` lacks honours (Foxhound-only
/// Hook stages and fields on `hooks`), so shared configuration layers read on a
/// Foxhound engine match Collie's engine for a Collie-named Recipe run (ADR 0096).
fn strip_for_run<'a>(name: &str, value: &'a Value, run: Product) -> Cow<'a, Value> {
    if name == HOOKS.name
        && let Some(part) = others_part(&HOOKS, value, run)
    {
        Cow::Owned(part.kept)
    } else {
        Cow::Borrowed(value)
    }
}

fn resolve_key(
    layers: &Layers,
    key: Key,
    unfolded: Option<&Unfolded>,
    run: Product,
) -> Result<Effective, SettingsError> {
    let setting = key.setting;
    let name = setting.name;
    let policy = &layers.operator_policy;
    let mut state = State::start(layers, key, unfolded);
    unfold(&mut state, key, unfolded, SettingsLayer::OperatorPolicy)?;
    let locked = policy.lock.get(name);
    let set = locked.or_else(|| policy.settings.get(name));
    if let Some(value) = set {
        let value = strip_for_run(name, value, run);
        take(&mut state, key, SettingsLayer::OperatorPolicy, &value, None)?;
    }
    if locked.is_some() || Unfolded::locks_at(unfolded, SettingsLayer::OperatorPolicy) {
        state.locked = Some(limit(
            name,
            &state.effective.value,
            SettingsLayer::OperatorPolicy,
        ));
    }
    unfold(&mut state, key, unfolded, SettingsLayer::UserConfiguration)?;
    if let Some(value) = layers.user_configuration.get(name) {
        let value = strip_for_run(name, value, run);
        take(
            &mut state,
            key,
            SettingsLayer::UserConfiguration,
            &value,
            None,
        )?;
    }
    unfold(&mut state, key, unfolded, SettingsLayer::GroupMember)?;
    if let Some(value) = layers.group_member.get(name) {
        if !goodfetch_protocol::setting_scopes::group_member_sets(name) {
            return Err(SettingsError::NotApplicable {
                key: name.to_owned(),
                layer: SettingsLayer::GroupMember,
                fix: format!(
                    "`{name}` is shared across the group: only machine-specific settings (local addresses, TLS files and browser paths) may be set at the group-member scope"
                ),
            });
        }
        let value = strip_for_run(name, value, run);
        take(&mut state, key, SettingsLayer::GroupMember, &value, None)?;
    }
    unfold(
        &mut state,
        key,
        unfolded,
        SettingsLayer::ProjectConfiguration,
    )?;
    if let Some(value) = layers.project_configuration.get(name) {
        let value = strip_for_run(name, value, run);
        take(
            &mut state,
            key,
            SettingsLayer::ProjectConfiguration,
            &value,
            Some(layers.project_configuration.given()),
        )?;
    }
    if let Some(recipe) = &layers.recipe {
        from_recipe(&mut state, policy, recipe, key, unfolded)?;
    }
    unfold(&mut state, key, unfolded, SettingsLayer::Run)?;
    if let Some(value) = layers.registered.get(name) {
        let registered = Given {
            origin: Some(RunOrigin::Registered),
            ..Given::default()
        };
        take(&mut state, key, SettingsLayer::Run, value, Some(registered))?;
    }
    for run_values in [&layers.connection, &layers.run] {
        if let Some(value) = run_values.get(name) {
            take(
                &mut state,
                key,
                SettingsLayer::Run,
                value,
                Some(run_values.given()),
            )?;
        }
    }
    if let Some(cap) = &state.cap
        && state.effective.layer == SettingsLayer::Default
        && cap
            .value
            .as_u64()
            .is_some_and(|bound| above(&state.effective.value, bound))
    {
        state.effective.value = cap.value.clone();
        state.effective.layer = SettingsLayer::OperatorPolicy;
    }
    state.effective.locked_by = state.locked.as_ref().map(|locked| locked.layer);
    state.effective.weakens = setting
        .weakens
        .is_some_and(|weakens| weakens(&state.effective.value));
    Ok(state.effective)
}

impl State {
    /// `key` at its default, which a level set by no layer gives unless the
    /// host gives the key, with its fixed lock and its Operator policy's cap.
    fn start(layers: &Layers, key: Key, unfolded: Option<&Unfolded>) -> Self {
        let setting = key.setting;
        let name = setting.name;
        let (default, preset) = match Unfolded::at(unfolded, SettingsLayer::Default) {
            Some(unfolded) if !layers.host.gives(setting) => {
                (unfolded.value.clone(), Some(unfolded.preset.clone()))
            }
            _ => (layers.host.of(setting), None),
        };
        let mut state = Self {
            effective: Effective {
                value: default.clone(),
                layer: SettingsLayer::Default,
                entries: BTreeMap::new(),
                entries_for_model: BTreeSet::new(),
                origin: None,
                preset,
                for_model: false,
                locked_by: None,
                cap: None,
                product: key.product,
                weakens: false,
            },
            locked: None,
            cap: None,
            exposure: None,
        };
        if matches!(setting.authority, Authority::Fixed) {
            state.locked = Some(limit(name, &default, SettingsLayer::Default));
        }
        if let Some(cap) = layers.operator_policy.cap.get(name) {
            state.cap = Some(limit(name, cap, SettingsLayer::OperatorPolicy));
            state.effective.cap = Some(cap.clone());
        }
        state
    }
}

/// Takes the level's value for `key` at `layer`, when the level was set
/// there, naming the level's preset as its source.
fn unfold(
    state: &mut State,
    key: Key,
    unfolded: Option<&Unfolded>,
    layer: SettingsLayer,
) -> Result<(), SettingsError> {
    if let Some(unfolded) = Unfolded::at(unfolded, layer) {
        take(state, key, layer, &unfolded.value, Some(unfolded.given))?;
        state.effective.preset = Some(unfolded.preset.clone());
    }
    Ok(())
}

/// The Recipe's layer: its value for `key`, and the lock or the bounds it
/// puts on the run layer; a Recipe that declares the level declares the
/// keys of its preset.
fn from_recipe(
    state: &mut State,
    policy: &Policy,
    recipe: &Recipe,
    key: Key,
    unfolded: Option<&Unfolded>,
) -> Result<(), SettingsError> {
    let name = key.setting.name;
    unfold(state, key, unfolded, SettingsLayer::Recipe)?;
    if let Some(value) = recipe.declared.get(name) {
        let given = recipe.declared.given();
        if !given.for_model {
            recipe_may_set(policy, key.setting, &state.effective)?;
        }
        take(state, key, SettingsLayer::Recipe, value, Some(given))?;
    }
    let declared =
        recipe.declared.get(name).is_some() || Unfolded::locks_at(unfolded, SettingsLayer::Recipe);
    match recipe.expose.get(name) {
        Some(exposure) => state.exposure = Some(exposure.clone()),
        None if declared && state.locked.is_none() => {
            state.locked = Some(limit(name, &state.effective.value, SettingsLayer::Recipe));
        }
        None => {}
    }
    Ok(())
}

/// Refuses a Recipe's value for `setting`, whose effective value below the
/// Recipe is `below`, where its authority wants an allowance `policy` does
/// not give.
fn recipe_may_set(
    policy: &Policy,
    setting: &Setting,
    below: &Effective,
) -> Result<(), SettingsError> {
    let Authority::NotByModelRecipeAllowedBy(allowance) = setting.authority else {
        return Ok(());
    };
    if allows(policy, allowance) {
        return Ok(());
    }
    let name = setting.name;
    Err(SettingsError::Locked {
        key: name.to_owned(),
        layer: SettingsLayer::Recipe,
        limit: limit(name, &below.value, below.layer),
        fix: format!(
            "a Recipe sets `{name}` only where the Operator policy sets `{allowance}` to true"
        ),
    })
}

/// Whether `policy` sets the boolean `allowance` to `true`, locked or not.
fn allows(policy: &Policy, allowance: &str) -> bool {
    policy
        .lock
        .get(allowance)
        .or_else(|| policy.settings.get(allowance))
        == Some(&Value::Bool(true))
}

fn limit(key: &str, value: &Value, layer: SettingsLayer) -> SettingLimit {
    SettingLimit {
        key: key.to_owned(),
        value: value.clone(),
        layer,
        origin: None,
    }
}

/// Whether `value`, a count or a duration, or `null` for no bound, is above
/// `bound`.
fn above(value: &Value, bound: u64) -> bool {
    value.is_null() || value.as_u64().is_some_and(|value| value > bound)
}

/// Takes `value` from `layer` for `key`, as `given` for the run layer and
/// the project configuration a Client sent,
/// unless something holds the key: a lock, an Operator policy's cap the
/// value is past (a clear to no bound is past every cap), a Recipe's
/// bounds or the key's authority. A lock keeps its value over a
/// `registered` one with no refusal.
fn take(
    state: &mut State,
    key: Key,
    layer: SettingsLayer,
    value: &Value,
    given: Option<Given>,
) -> Result<(), SettingsError> {
    let given = given.unwrap_or_default();
    let name = key.setting.name;
    let refused = |limit: SettingLimit, fix: String| SettingsError::Locked {
        key: name.to_owned(),
        layer,
        limit,
        fix,
    };
    let current = limit(name, &state.effective.value, state.effective.layer);
    authority(key, layer, value, given, &current, &refused)?;
    if let Some(locked) = &state.locked {
        // The program never wrote a registered handler's value (ADR 0104).
        if given.origin == Some(RunOrigin::Registered) {
            return Ok(());
        }
        let fix = match locked.layer {
            SettingsLayer::Default => format!("`{name}` is an honesty guarantee no layer changes"),
            SettingsLayer::Recipe => format!("the Recipe does not expose `{name}`"),
            _ => format!("ask the operator to change the Operator policy's lock on `{name}`"),
        };
        return Err(refused(locked.clone(), fix));
    }
    if let Some(cap) = &state.cap
        && cap.value.as_u64().is_some_and(|bound| above(value, bound))
    {
        return Err(refused(
            cap.clone(),
            format!("give `{name}` at most the Operator policy's cap"),
        ));
    }
    if layer == SettingsLayer::Run
        && let Some(exposure) = &state.exposure
        && !within(exposure, value)
    {
        let bounds = serde_json::to_value(exposure).unwrap_or(Value::Null);
        return Err(refused(
            limit(name, &bounds, SettingsLayer::Recipe),
            format!("give `{name}` a value within the Recipe's bounds"),
        ));
    }
    let next = over(key.setting, &state.effective.value, value);
    if name == HOOKS.name {
        check_duplicate_hooks(&next)?;
    }
    apply_effective(&mut state.effective, key.setting, layer, value, next, given);
    Ok(())
}

/// Applies `value` (producing `next`) from `layer` and `given` onto `effective`,
/// keeping per-entry provenance, origin, preset, `for_model`, and `weakens` in sync.
fn apply_effective(
    effective: &mut Effective,
    setting: &Setting,
    layer: SettingsLayer,
    value: &Value,
    next: Value,
    given: Given,
) {
    if !(by_entry(setting) && effective.value.is_object()) {
        effective.entries.clear();
        effective.entries_for_model.clear();
    }
    if by_entry(setting)
        && let Value::Object(nearer) = value
    {
        for entry in nearer.keys() {
            effective.entries.insert(entry.clone(), layer);
            if given.for_model {
                effective.entries_for_model.insert(entry.clone());
            } else {
                effective.entries_for_model.remove(entry);
            }
        }
    }
    effective.value = next;
    effective.layer = layer;
    effective.origin = given.origin;
    effective.preset = None;
    effective.for_model = given.for_model;
    effective.weakens = setting
        .weakens
        .is_some_and(|weakens| weakens(&effective.value));
}

/// Refuses a `hooks` list containing two entries with the same `name`
/// (ADRs 0088 and 0104; issue 954).
fn check_duplicate_hooks(value: &Value) -> Result<(), SettingsError> {
    let Some(entries) = value.as_array() else {
        return Ok(());
    };
    let mut seen = BTreeSet::new();
    for entry in entries {
        let Some(hook) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(hook) {
            let stage = entry
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            return Err(SettingsError::HookDuplicate {
                hook: hook.to_owned(),
                stage,
            });
        }
    }
    Ok(())
}

/// `setting_not_applicable` for `setting`, set in `layer`, unless `layer`
/// is one its authority takes it from: a machine's setting from user
/// configuration or an Operator policy, an Operator's alone from an
/// Operator policy, the project file's alone from the project file, and a
/// Client's own bound from `connect()`'s `settings`, the run layer, which
/// the scope check keeps to the Connection's own.
fn only_in(setting: &Setting, layer: SettingsLayer) -> Result<(), SettingsError> {
    let (layers, where_set): (&[SettingsLayer], &str) = match setting.authority {
        Authority::OperatorPolicyAlone => (&[SettingsLayer::OperatorPolicy], "an Operator policy"),
        Authority::ProjectFileAlone => (
            &[SettingsLayer::ProjectConfiguration],
            "the project file, which `connect()` and the CLI read before they connect",
        ),
        Authority::ConnectionAlone => (
            &[SettingsLayer::Run],
            "`connect()`'s own `settings`, whose Client applies it to its transport",
        ),
        _ => (
            &[
                SettingsLayer::OperatorPolicy,
                SettingsLayer::UserConfiguration,
                SettingsLayer::GroupMember,
            ],
            "user configuration or an Operator policy",
        ),
    };
    if layers.contains(&layer) {
        return Ok(());
    }
    let name = setting.name;
    Err(SettingsError::NotApplicable {
        key: name.to_owned(),
        layer,
        fix: format!("set `{name}` in {where_set}"),
    })
}

/// Refuses `nested`, settings nested by key that may hold only what a
/// Recipe may set, such as those of a crawl declared as data (spec #611's
/// #1514), unless each key, read as the Recipe layer reads it, meets its
/// authority over the Recipe layer, from its catalog default.
///
/// # Errors
///
/// As [`Values::read`] for the Recipe layer; `setting_not_applicable` or
/// `setting_locked` for a key a Recipe never sets, such as `proxy.server`.
pub fn check_recipe_may_set(
    nested: &serde_json::Map<String, Value>,
    engine: Product,
) -> Result<(), SettingsError> {
    let layer = SettingsLayer::Recipe;
    let declared = Values::read(layer, nested, engine)?;
    for (name, value) in declared.applied() {
        let Some(key) = keys::find(name) else {
            continue;
        };
        let refused = |limit: SettingLimit, fix: String| SettingsError::Locked {
            key: name.to_owned(),
            layer,
            limit,
            fix,
        };
        let current = limit(name, keys::default_of(key.setting), SettingsLayer::Default);
        authority(key, layer, value, Given::default(), &current, &refused)?;
    }
    Ok(())
}

/// The key's own authority over `layer` (ADR 0028 and its amendments), as
/// `given` says who gave `value`: a Client acting for a model, or one whose
/// value has only the run layer's authority, as a project configuration
/// sent to an Exposed Daemon (ADR 0083).
fn authority(
    key: Key,
    layer: SettingsLayer,
    value: &Value,
    given: Given,
    current: &SettingLimit,
    refused: &dyn Fn(SettingLimit, String) -> SettingsError,
) -> Result<(), SettingsError> {
    let name = key.setting.name;
    if name == PLUGINS.name && layer != SettingsLayer::OperatorPolicy {
        check_plugin_entries(value, layer)?;
    }
    let for_model = given.for_model;
    let above_configuration = above_configuration(layer, given);
    let recipe_or_model = layer == SettingsLayer::Recipe || for_model;
    let exposed = sent_to_an_exposed_daemon(layer, given);
    let lock = |fix: String| Err(refused(current.clone(), fix));
    let configuration_only = || lock(configuration_only(name, exposed, for_model));
    match key.setting.authority {
        Authority::Fixed => lock(format!("`{name}` is an honesty guarantee no layer changes")),
        Authority::Machine
        | Authority::OperatorPolicyAlone
        | Authority::ProjectFileAlone
        | Authority::ConnectionAlone => only_in(key.setting, layer),
        Authority::OperatorPolicy if layer != SettingsLayer::OperatorPolicy => {
            lock(format!("`{name}` is set only in an Operator policy"))
        }
        Authority::Configuration | Authority::ConfigurationProjectLimited(_)
            if above_configuration =>
        {
            configuration_only()
        }
        Authority::ConfigurationExcept(allowed) if above_configuration && !allowed(value) => {
            configuration_only()
        }
        Authority::ConfigurationProjectLimited(allowed)
            if layer == SettingsLayer::ProjectConfiguration && !allowed(value) =>
        {
            lock(format!(
                "a project's configuration gives `{name}` without what only the machine's own layers set, such as a Proxy provider's `price`, which a currency Limit trusts: set the provider's entry, its `price` included, in user configuration or an Operator policy"
            ))
        }
        Authority::NotByRecipe | Authority::NotByRecipeOrModel
            if layer == SettingsLayer::Recipe =>
        {
            lock(format!(
                "a Recipe never sets `{name}`; it may only expose it"
            ))
        }
        Authority::NotByRecipeOrModel
        | Authority::NotByModel
        | Authority::NotByModelRecipeAllowedBy(_)
            if for_model =>
        {
            lock(format!(
                "a Client acting for a model never sets `{name}`: set it in the program's own code, in configuration or in an Operator policy"
            ))
        }
        Authority::Narrowed if above_configuration && !narrows(key, value, &current.value) => {
            lock(only_narrowed(name, exposed, for_model))
        }
        Authority::HostsNarrowedByRecipeOrModel(list)
            if recipe_or_model && !hosts::narrows(list, value, &current.value) =>
        {
            lock(format!(
                "a Recipe or a Client acting for a model only narrows `{name}`: list no host the layers below do not cover in `egress.allowed_domains`, and leave none they list uncovered in `egress.blocked_domains`; widen it in the program's own code, in configuration or in an Operator policy"
            ))
        }
        Authority::NotWeakenedByRecipeOrModel if recipe_or_model => {
            not_weakened(key, value, current, refused)
        }
        Authority::NotWeakenedByModel(direction) if for_model => {
            not_weakened_by_model(key, direction, value, current, refused)
        }
        Authority::Every
        | Authority::HostsNarrowedByRecipeOrModel(_)
        | Authority::NotWeakenedByRecipeOrModel
        | Authority::NotWeakenedByModel(_)
        | Authority::OperatorPolicy
        | Authority::Configuration
        | Authority::ConfigurationExcept(_)
        | Authority::ConfigurationProjectLimited(_)
        | Authority::NotByRecipe
        | Authority::NotByRecipeOrModel
        | Authority::NotByModel
        | Authority::NotByModelRecipeAllowedBy(_)
        | Authority::Narrowed => Ok(()),
    }
}

/// Whether `layer`, as `given` says, has only the authority of layers above
/// trusted configuration (a Recipe, a Run, a project file sent to an Exposed
/// Daemon, or project configuration supplied by a model-acting Client).
fn above_configuration(layer: SettingsLayer, given: Given) -> bool {
    given.run_authority
        || (given.for_model && layer == SettingsLayer::ProjectConfiguration)
        || matches!(layer, SettingsLayer::Recipe | SettingsLayer::Run)
}

/// Whether a value at `layer`, as `given` says, is a project
/// configuration sent to an Exposed Daemon, held to the run layer's
/// authority there (ADR 0083).
fn sent_to_an_exposed_daemon(layer: SettingsLayer, given: Given) -> bool {
    given.run_authority && layer == SettingsLayer::ProjectConfiguration
}

/// The `fix` of `name`, which only configuration and an Operator policy
/// set, refused at a layer above them, from a model-acting Client, or from
/// a project file `exposed` to a Daemon.
fn configuration_only(name: &str, exposed: bool, for_model: bool) -> String {
    if for_model && exposed {
        format!(
            "a Client acting for a model cannot set `{name}` through project configuration sent to an Exposed Daemon: set it in the Daemon's own Operator policy or configuration, on its machine"
        )
    } else if for_model {
        format!(
            "a Client acting for a model never sets `{name}`: set it in user configuration, an Operator policy, or non-model project configuration"
        )
    } else if exposed {
        format!(
            "a project file sent to an Exposed Daemon has only the run layer's authority there: set `{name}` in the Daemon's own Operator policy or configuration, on its machine"
        )
    } else {
        format!("`{name}` is taken only from an Operator policy and user and project configuration")
    }
}

/// The `fix` of `name`, which a Recipe and a run only narrow, widened at
/// a layer above configuration, from a model-acting Client, or from a
/// project file `exposed` to a Daemon.
fn only_narrowed(name: &str, exposed: bool, for_model: bool) -> String {
    if for_model && exposed {
        format!(
            "a Client acting for a model only narrows `{name}` through project configuration sent to an Exposed Daemon: widen it in the Daemon's own Operator policy or configuration, on its machine"
        )
    } else if for_model {
        format!(
            "a Client acting for a model only narrows `{name}`: widen it in user configuration, an Operator policy, or non-model project configuration"
        )
    } else if exposed {
        format!(
            "a project file sent to an Exposed Daemon has only the run layer's authority there, which only narrows `{name}`: widen it in the Daemon's own Operator policy or configuration, on its machine"
        )
    } else {
        format!(
            "a Recipe or a run only narrows `{name}`; widen it in configuration or an Operator policy"
        )
    }
}

/// [`Authority::NotWeakenedByRecipeOrModel`] over a Recipe's `value`, or a
/// Client's acting for a model: never one the key's `weakens` names unless
/// the layers below already give it, `current` (#2434).
fn not_weakened(
    key: Key,
    value: &Value,
    current: &SettingLimit,
    refused: &dyn Fn(SettingLimit, String) -> SettingsError,
) -> Result<(), SettingsError> {
    let weakens = key.setting.weakens.is_some_and(|weakens| weakens(value));
    if !weakens || *value == current.value {
        return Ok(());
    }
    let name = key.setting.name;
    Err(refused(
        current.clone(),
        format!(
            "a Recipe or a Client acting for a model never sets `{name}` to {value}, which weakens the run, unless the layers below already give it: set it in the program's own code, in configuration or in an Operator policy"
        ),
    ))
}

/// [`Authority::NotWeakenedByModel`] over a Client acting for a model's
/// `value`: never a weakening value that presses harder in `direction` than
/// `current`, the value the layers below give (#2446).
fn not_weakened_by_model(
    key: Key,
    direction: goodfetch_protocol::catalog::WeakeningDirection,
    value: &Value,
    current: &SettingLimit,
    refused: &dyn Fn(SettingLimit, String) -> SettingsError,
) -> Result<(), SettingsError> {
    let weakens = key.setting.weakens.is_some_and(|weakens| weakens(value));
    if !weakens || !presses_harder_than(direction, key.setting.clearable, value, &current.value) {
        return Ok(());
    }
    let name = key.setting.name;
    Err(refused(
        current.clone(),
        format!(
            "a Client acting for a model never sets `{name}` to {value}, which presses a site harder than the built-in default and the layers below: set it in the program's own code, in configuration, in a Recipe or in an Operator policy"
        ),
    ))
}

/// Whether `candidate` presses harder than `below` in `direction`; `null` on
/// a `clearable` key removes the cap or delay and presses harder than any
/// finite value, while nothing presses harder than `null`.
fn presses_harder_than(
    direction: goodfetch_protocol::catalog::WeakeningDirection,
    clearable: bool,
    candidate: &Value,
    below: &Value,
) -> bool {
    use goodfetch_protocol::catalog::WeakeningDirection;
    match direction {
        WeakeningDirection::Higher => match (candidate.is_null(), below.is_null()) {
            (true, false) if clearable => true,
            (_, true) if clearable => false,
            _ => match (candidate.as_u64(), below.as_u64()) {
                (Some(candidate), Some(below)) => candidate > below,
                _ => candidate != below,
            },
        },
        WeakeningDirection::Lower => match (candidate.is_null(), below.is_null()) {
            (true, false) if clearable => true,
            (_, true) if clearable => false,
            _ => match (candidate.as_u64(), below.as_u64()) {
                (Some(candidate), Some(below)) => candidate < below,
                _ => candidate != below,
            },
        },
        WeakeningDirection::Equal => candidate != below,
    }
}

/// Whether `higher` allows no more than `lower`; `null`, where a key can be
/// cleared, is no bound.
fn narrows(key: Key, higher: &Value, lower: &Value) -> bool {
    match (higher.is_null(), lower.is_null()) {
        (_, true) if key.setting.clearable => true,
        (true, false) => false,
        _ => key.setting.kind.narrows(higher, lower),
    }
}

/// Whether `value` is within a Recipe's exposed bounds.
fn within(exposure: &Exposure, value: &Value) -> bool {
    let number = value.as_u64();
    let above_minimum = exposure
        .minimum
        .is_none_or(|minimum| number.is_some_and(|number| number >= minimum));
    let below_maximum = exposure
        .maximum
        .is_none_or(|maximum| number.is_some_and(|number| number <= maximum));
    let listed = exposure.one_of.is_empty() || exposure.one_of.contains(value);
    above_minimum && below_maximum && listed
}
