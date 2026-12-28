//! Spend accounting for a process Plugin's calls (ADR 0033, issue 940):
//! reserves each declared spend unit's `max_per_call * price` before a call
//! goes and settles it once the call ends against what the Plugin reported via
//! `usage.report`, connecting directly to the live Run's [`RunCharging`] and
//! [`ReportWarnings`], and owns the canonical `limit_reached` and
//! `limit_not_understood` error builders.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use goodfetch_protocol::catalog::PriceValue;
use goodfetch_protocol::connection::INTERNAL;
use goodfetch_protocol::plugin::Spend;
use goodfetch_protocol::plugin::settings::SpendOverride;
use goodfetch_protocol::plugin::spend::{PLUGIN_PRICE_UNKNOWN, PluginPriceUnknownDetails};
use goodfetch_protocol::run::warning::{PLUGIN_FIGURES, PLUGIN_QUANTITY_ABOVE_MAXIMUM};
use goodfetch_protocol::run::{ReachedLimit, RunWarning};
use goodfetch_protocol::usage::{
    LIMIT_NOT_UNDERSTOOD, LIMIT_REACHED, Limit, LimitNotUnderstoodDetails, PLUGIN_UNITS,
};

use crate::call_error::CallError;
use crate::ledger::{
    ChargeError, Counted, PluginUnitOutcome, PluginUnitReservation, PluginUnitReserve, Refusal,
    RunCharging, plugin_unit_qty_part,
};
use crate::run_warnings::ReportWarnings;
use crate::tasks::TaskStarter;

/// `limit_reached`, naming the Limit's scope, Usage kind and period.
#[must_use]
pub fn limit_reached(reached: &ReachedLimit) -> CallError {
    let period = reached
        .period
        .as_ref()
        .map(|period| format!(" this {} ({})", period.every.as_str(), period.time_zone))
        .unwrap_or_default();
    CallError::new(
        &LIMIT_REACHED,
        format!(
            "The {} Limit on {} has nothing left{period}; wait for its next period, or ask a person to raise it.",
            reached.scope.kind, reached.usage_kind
        ),
        reached,
    )
}

/// `limit_not_understood`, naming the Limit.
#[must_use]
pub fn limit_not_understood(limit: Limit) -> CallError {
    CallError::new(
        &LIMIT_NOT_UNDERSTOOD,
        format!(
            "A newer engine set a {} Limit on {} that this engine cannot evaluate; upgrade it.",
            limit.scope.kind, limit.usage_kind
        ),
        &LimitNotUnderstoodDetails { limit },
    )
}

/// Spend accounting and operator price overrides handed to a
/// [`PluginInstance`](super::instance::PluginInstance) (ADR 0033, issues 940
/// and 3677).
#[derive(Clone, Debug)]
pub struct PluginSpend {
    /// The Run's spend accountant.
    pub accountant: SpendAccountant,
    /// Operator policy price overrides (`plugins.<name>.spend.<unit>.price`),
    /// replacing the manifest's declared prices in reservations and settlements.
    pub overrides: BTreeMap<String, SpendOverride>,
}

impl PluginSpend {
    /// Spend accounting with no operator price overrides.
    #[must_use]
    pub fn new(accountant: SpendAccountant) -> Self {
        Self {
            accountant,
            overrides: BTreeMap::new(),
        }
    }

    /// Attaches operator price overrides from Operator policy.
    #[must_use]
    pub fn with_overrides(mut self, overrides: BTreeMap<String, SpendOverride>) -> Self {
        self.overrides = overrides;
        self
    }
}

/// One parsed spend unit declared in a Plugin manifest (after applying any
/// operator price override).
#[derive(Clone, Debug)]
pub struct DeclaredUnit {
    /// The declared unit name.
    pub unit: String,
    /// The declared maximum quantity per call.
    pub max_per_call: u64,
    /// Its resolved price per unit, or none when unpriced.
    pub price: Option<PriceValue>,
}

/// Raw units reported by the Plugin via `usage.report` during one call.
#[derive(Clone, Debug, Default)]
pub struct ReportedSpend {
    /// Whether the Plugin sent at least one `usage.report` for this call.
    pub any: bool,
    /// Total raw quantity reported per declared unit name.
    pub units: BTreeMap<String, u64>,
}

impl ReportedSpend {
    /// Adds `quantity` for `unit`.
    pub(super) fn add(&mut self, unit: String, quantity: u64) {
        self.any = true;
        let entry = self.units.entry(unit).or_insert(0);
        *entry = entry.saturating_add(quantity);
    }
}

/// Live-Run spend accountant backed by [`RunCharging`] and [`ReportWarnings`]
/// so each call reserves and settles declared spend against the Run's Usage
/// ledger and report (ADR 0033).
#[derive(Clone)]
pub struct SpendAccountant(Arc<SpendAccountantInner>);

struct SpendAccountantInner {
    owner: TaskStarter,
    charging: RunCharging,
    warnings: ReportWarnings,
}

impl fmt::Debug for SpendAccountant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SpendAccountant")
            .finish_non_exhaustive()
    }
}

impl SpendAccountant {
    /// Creates an accountant backed by `charging` and `warnings`.
    #[must_use]
    pub fn new(owner: TaskStarter, charging: RunCharging, warnings: ReportWarnings) -> Self {
        Self(Arc::new(SpendAccountantInner {
            owner,
            charging,
            warnings,
        }))
    }

    /// Reserves declared spend for one call to `plugin` before it goes.
    ///
    /// # Errors
    ///
    /// Returns `plugin_price_unknown` for an unpriced unit under a currency
    /// Limit, `limit_reached` or `limit_not_understood` when a Limit refuses,
    /// or `internal` if ledger storage fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before completion leaves no settled ticket returned.
    pub async fn reserve(
        &self,
        plugin: &str,
        units: Vec<DeclaredUnit>,
    ) -> Result<SpendTicket, CallError> {
        let reserve_units: Vec<PluginUnitReserve> = units
            .iter()
            .map(|entry| PluginUnitReserve {
                unit: entry.unit.clone(),
                max_per_call: entry.max_per_call,
                price: entry.price.clone(),
            })
            .collect();
        let reserved = self
            .0
            .charging
            .reserve_plugin_spend(plugin, reserve_units)
            .await
            .map_err(charge_error)?;
        match reserved {
            Ok(reservations) => Ok(SpendTicket {
                plugin: plugin.to_owned(),
                units,
                reservations,
                owner: self.0.owner.clone(),
                charging: self.0.charging.clone(),
                warnings: self.0.warnings.clone(),
                settled: false,
            }),
            Err(unit) => Err(plugin_price_unknown(plugin, &unit)),
        }
    }
}

/// Open spend reservations held for one in-flight Plugin call.
pub struct SpendTicket {
    plugin: String,
    units: Vec<DeclaredUnit>,
    reservations: Vec<PluginUnitReservation>,
    owner: TaskStarter,
    charging: RunCharging,
    warnings: ReportWarnings,
    settled: bool,
}

impl Drop for SpendTicket {
    fn drop(&mut self) {
        if self.settled || self.reservations.is_empty() {
            return;
        }
        let plugin = std::mem::take(&mut self.plugin);
        let reservations = std::mem::take(&mut self.reservations);
        let charging = self.charging.clone();
        self.owner.spawn(async move {
            if let Err(error) = charging.cancel_plugin_spend(&plugin, reservations).await {
                tracing::warn!(
                    plugin = %plugin,
                    %error,
                    "a dropped Plugin call's spend reservation could not be refunded"
                );
            }
        });
    }
}

impl SpendTicket {
    /// Refunds every reservation for a call that was never sent to the Plugin.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may skip awaiting the refund completion.
    pub async fn cancel(mut self) {
        self.settled = true;
        let plugin = std::mem::take(&mut self.plugin);
        let reservations = std::mem::take(&mut self.reservations);
        let charging = self.charging.clone();
        if let Err(error) = charging.cancel_plugin_spend(&plugin, reservations).await {
            tracing::warn!(
                plugin = %plugin,
                %error,
                "a cancelled Plugin call's spend reservation could not be refunded"
            );
        }
    }

    /// Settles a sent call once it ends (answered normally or abandoned),
    /// recording reported raw units, emitting `plugin_figures` and
    /// `plugin_quantity_above_maximum`, and charging any over-maximum excess.
    ///
    /// # Errors
    ///
    /// Returns `limit_reached`, `limit_not_understood`, or `internal` if
    /// settling over-maximum spend fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after warnings are emitted may skip settlement.
    pub async fn finish(
        mut self,
        answered: bool,
        reported: ReportedSpend,
    ) -> Result<(), CallError> {
        self.settled = true;
        let plugin = std::mem::take(&mut self.plugin);
        let units = std::mem::take(&mut self.units);
        let reservations = std::mem::take(&mut self.reservations);
        let charging = self.charging.clone();
        let warnings = self.warnings.clone();

        emit_spend_warnings(&warnings, &plugin, &units, &reported).await;

        if !answered {
            let mut has_overrun = false;
            let mut raw_only = Vec::new();
            for unit in &units {
                let quantity = reported.units.get(&unit.unit).copied().unwrap_or(0);
                if quantity > unit.max_per_call {
                    has_overrun = true;
                }
                if quantity > 0 {
                    raw_only.push(Counted {
                        usage_kind: PLUGIN_UNITS.to_owned(),
                        currency: None,
                        delta: i64::try_from(quantity).unwrap_or(i64::MAX),
                        part: Some(plugin_unit_qty_part(&plugin, &unit.unit)),
                    });
                }
            }
            if !has_overrun {
                if !raw_only.is_empty() {
                    let _ = charging.record_plugin_spend_counts(raw_only).await;
                }
                drop(reservations);
                return Ok(());
            }
        }

        let mut reservations: BTreeMap<String, PluginUnitReservation> = reservations
            .into_iter()
            .map(|entry| (entry.unit.clone(), entry))
            .collect();
        let outcomes: Vec<PluginUnitOutcome> = units
            .into_iter()
            .map(|unit| {
                let quantity = reported.units.get(&unit.unit).copied().unwrap_or(0);
                let effective_reported = if answered {
                    quantity
                } else {
                    quantity.max(unit.max_per_call)
                };
                let reservation = reservations.remove(&unit.unit).map(|open| open.reservation);
                PluginUnitOutcome {
                    unit: unit.unit,
                    reported: effective_reported,
                    max_per_call: unit.max_per_call,
                    price: unit.price,
                    reservation,
                }
            })
            .collect();
        charging
            .settle_plugin_spend(&plugin, outcomes)
            .await
            .map_err(charge_error)
    }
}

async fn emit_spend_warnings(
    warnings: &ReportWarnings,
    plugin: &str,
    units: &[DeclaredUnit],
    reported: &ReportedSpend,
) {
    if reported.any
        && let Err(error) = warnings
            .warn_once(RunWarning {
                code: PLUGIN_FIGURES.to_owned(),
                message: "Usage figures come from a Plugin.".to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            })
            .await
    {
        tracing::warn!(
            plugin = %plugin,
            %error,
            "could not record `plugin_figures` warning"
        );
    }
    for unit in units {
        let quantity = reported.units.get(&unit.unit).copied().unwrap_or(0);
        if quantity > unit.max_per_call {
            let message = format!(
                "Plugin `{plugin}` reported {quantity} `{}` in one call, above its declared maximum of {}.",
                unit.unit, unit.max_per_call
            );
            if let Err(error) = warnings
                .warn(RunWarning {
                    code: PLUGIN_QUANTITY_ABOVE_MAXIMUM.to_owned(),
                    message,
                    sessions: Vec::new(),
                    folder: None,
                    path: None,
                    details: None,
                })
                .await
            {
                tracing::warn!(
                    plugin = %plugin,
                    unit = %unit.unit,
                    %error,
                    "could not record `plugin_quantity_above_maximum` warning"
                );
            }
        }
    }
}

fn charge_error(error: ChargeError) -> CallError {
    match error {
        ChargeError::Refused(Refusal::Reached(reached)) => limit_reached(&reached),
        ChargeError::Refused(Refusal::NotUnderstood(limit)) => limit_not_understood(*limit),
        other => CallError::new(
            &INTERNAL,
            format!("Plugin spend accounting failed: {other}"),
            &(),
        ),
    }
}

/// Parsed declared spend entries held by a
/// [`PluginInstance`](super::instance::PluginInstance).
#[derive(Clone, Debug)]
pub(super) struct DeclaredSpend {
    plugin: String,
    units: Vec<DeclaredUnit>,
    accountant: SpendAccountant,
}

impl DeclaredSpend {
    /// Builds spend tracking for `plugin` from its manifest's `spend` table
    /// and any operator price overrides when both `spend` and `plugin_spend`
    /// are present.
    pub(super) fn new(
        plugin: String,
        spend: &BTreeMap<String, Spend>,
        plugin_spend: Option<PluginSpend>,
    ) -> Option<Self> {
        if spend.is_empty() {
            return None;
        }
        let PluginSpend {
            accountant,
            overrides,
        } = plugin_spend?;
        let units = spend
            .iter()
            .map(|(unit, declared)| {
                let effective = overrides
                    .get(unit)
                    .and_then(|entry| entry.price.as_deref())
                    .or(declared.price.as_deref());
                let price = effective.and_then(|text| {
                    let parsed = PriceValue::parse(text);
                    if parsed.is_none() {
                        tracing::warn!(
                            plugin = %plugin,
                            unit = %unit,
                            price = text,
                            "a Plugin spend price cannot be parsed; treating the unit as unpriced"
                        );
                    }
                    parsed
                });
                DeclaredUnit {
                    unit: unit.clone(),
                    max_per_call: declared.max_per_call,
                    price,
                }
            })
            .collect();
        Some(Self {
            plugin,
            units,
            accountant,
        })
    }

    /// Reserves each priced unit before a call goes, refusing an unpriced unit
    /// under a currency Limit with `plugin_price_unknown` and a crossed Limit
    /// with `limit_reached`.
    pub(super) async fn reserve(&self) -> Result<CallSpend, CallError> {
        let ticket = self
            .accountant
            .reserve(&self.plugin, self.units.clone())
            .await?;
        Ok(CallSpend { ticket })
    }
}

/// Open spend ticket for one in-flight Plugin call.
pub(super) struct CallSpend {
    ticket: SpendTicket,
}

impl CallSpend {
    /// Finishes spend accounting for the call once it ends.
    pub(super) async fn finish(
        self,
        sent: bool,
        answered: bool,
        reported: ReportedSpend,
    ) -> Result<(), CallError> {
        if !sent {
            self.ticket.cancel().await;
            return Ok(());
        }
        self.ticket.finish(answered, reported).await
    }
}

/// Builds a `plugin_price_unknown` [`CallError`] for `plugin`'s unpriced `unit`.
#[must_use]
pub fn plugin_price_unknown(plugin: &str, unit: &str) -> CallError {
    CallError::new(
        &PLUGIN_PRICE_UNKNOWN,
        format!(
            "The Plugin `{plugin}` declares spend unit `{unit}` with no price, which a currency Limit treats as unbounded; set `plugins.{plugin}.spend.{unit}.price` in Operator policy."
        ),
        &PluginPriceUnknownDetails {
            plugin: plugin.to_owned(),
            unit: unit.to_owned(),
        },
    )
}
