//! The engine's own operations, `engine.*`, `run.*`, `config.*`, `daemon.*`,
//! `key_value_store.*` with its table in every run file, `effect.open` and
//! `effect.close` with the Effect journal's tables and the Run report's
//! uncertain Effects, `download.save_as`
//! with the tables of a Run's kept files, `audit.*`, `certs.*`,
//! `needs_you.*` with the storage entries of "Needs you", the streaming
//! calls `events.subscribe` and `page.body`, and the switchable controls,
//! the `security.*` keys and `egress.private_ranges`, which every Product's
//! composition lists first.

use std::sync::Arc;

use goodfetch_protocol::audit::PRIVATE_ADDRESSES_ALLOWED;
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::egress::EGRESS_PRIVATE_RANGES;
use goodfetch_protocol::engine::{ENGINE_INFO, EngineInfo, EngineInfoParams};
use goodfetch_protocol::plugin::setup::{PLUGIN_SETUP, PluginSetupParams, PluginSetupResult};
use goodfetch_protocol::politeness::{POLITENESS_SHARING, POLITENESS_WEAKENED};
use goodfetch_protocol::security::SECURITY_CONTROLS;

use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::effect::Effects;
use crate::engine_context::CALLER;
use crate::{
    audit_operations, cache_operations, certs_operations, config, daemon, effect, key_value_store,
    needs_you, needs_you_operations, plugin_add, plugin_index_operations, plugin_manage,
    plugin_setup, plugin_update, robots_txt, rpc, run, run_files, run_files_operations, run_trace,
    signing_key_operations, usage,
};

/// What the engine adds to a Browser host's composition (ADRs 0022, 0085 and
/// 0096): `engine.info`, the streaming/log RPC handlers (`events.subscribe`,
/// `page.body`, `connection.set_log_level`), download handlers and tables
/// (`download.save_as`, `run.downloads`, `run_files::TABLES`) so downloads on
/// the Browser host can be replicated to the driving Run, minimal Run
/// lifecycle (`run.start`, `run.finish`, `run.abort`) and security controls,
/// with no Daemon, HTTP listener, Run index, Schedule, Usage or Needs-you
/// operations.
pub fn browser_host_contribution() -> Contribution {
    let contribution = run::browser_host_handlers()
        .into_iter()
        .chain(rpc::handlers())
        .chain(run_files_operations::browser_host_handlers())
        .fold(
            Contribution::new("goodfetch-engine-browser-host")
                .with_handler(Handler::new(&ENGINE_INFO, engine_info))
                .with_run_state_tables(robots_txt::TABLES)
                .with_run_state_tables(run_files::TABLES)
                .with_run_state_tables(run_trace::TABLES),
            Contribution::with_handler,
        );
    SECURITY_CONTROLS
        .into_iter()
        .fold(contribution, Contribution::with_control)
        .with_recorded_listing(&EGRESS_PRIVATE_RANGES, &PRIVATE_ADDRESSES_ALLOWED, "ranges")
}

/// What the engine adds to every composition.
pub fn contribution() -> Contribution {
    contribution_sharing(&Effects::default())
}

/// What the engine adds to every composition, its declared Effects kept in
/// `effects`, the send window its Runs' commands mark (ADR 0106).
pub(crate) fn contribution_sharing(effects: &Effects) -> Contribution {
    let contribution = run::handlers()
        .into_iter()
        .chain(config::handlers())
        .chain(daemon::handlers())
        .chain(rpc::handlers())
        .chain(usage::handlers())
        .chain(key_value_store::handlers())
        .chain(effect::handlers(effects))
        .chain(run_files_operations::handlers())
        .chain(audit_operations::handlers())
        .chain(cache_operations::handlers())
        .chain(certs_operations::handlers())
        .chain(needs_you_operations::handlers())
        .chain(signing_key_operations::handlers())
        .chain(plugin_add::handlers())
        .chain(plugin_index_operations::handlers())
        .chain(plugin_manage::handlers())
        .chain(plugin_update::handlers())
        .fold(
            Contribution::new("goodfetch-engine")
                .with_handler(Handler::new(&ENGINE_INFO, engine_info))
                .with_handler(Handler::new(&PLUGIN_SETUP, plugin_setup_operation))
                .with_run_state_tables(key_value_store::TABLES)
                .with_run_state_tables(run_files::TABLES)
                .with_run_state_tables(run_trace::TABLES)
                .with_run_state_tables(robots_txt::TABLES)
                .with_run_state_tables(effect::TABLES)
                .with_report_part(Arc::new(effect::Report))
                .with_send_window(Arc::new(effects.clone()))
                .with_needs_you_source(needs_you::storage::levels())
                .with_needs_you_source(needs_you::storage::runs_stopped())
                .with_needs_you_source(needs_you::limits::runs_stopped())
                .with_needs_you_source(needs_you::limits::reached_limits())
                .with_needs_you_source(needs_you::consent::walls())
                .with_needs_you_source(needs_you::refetch::stops())
                .with_needs_you_source(needs_you::certificates::changed(CALLER)),
            Contribution::with_handler,
        );
    let contribution = SECURITY_CONTROLS
        .into_iter()
        .fold(contribution, Contribution::with_control)
        .with_recorded_listing(&EGRESS_PRIVATE_RANGES, &PRIVATE_ADDRESSES_ALLOWED, "ranges")
        .with_recorded_weakening(
            &POLITENESS_SHARING,
            &POLITENESS_WEAKENED,
            POLITENESS_SHARING.default,
        );
    crate::control_state::ENGINE_CONTROL_STORES
        .iter()
        .fold(contribution, |contribution, &(store, mode)| {
            contribution.with_control_store(store, mode)
        })
}

async fn engine_info(_: EngineInfoParams, context: CallContext) -> Result<EngineInfo, CallError> {
    let identity = context.identity();
    Ok(EngineInfo {
        product: identity.product,
        product_version: identity.product_version.clone(),
        protocol_version: PROTOCOL_VERSION,
        product_major: identity.product_version.major(),
    })
}

async fn plugin_setup_operation(
    params: PluginSetupParams,
    context: CallContext,
) -> Result<PluginSetupResult, CallError> {
    let trust = context.engine().plugin_attestation_trust_root().clone();
    let component = params
        .component
        .unwrap_or_else(plugin_setup::default_component);
    let target = context
        .engine()
        .plugin_setup_target()
        .cloned()
        .unwrap_or_else(|| plugin_setup::SetupTarget::system_for(component));
    context
        .engine()
        .owner()
        .blocking_threads()
        .run(move || plugin_setup::install_verified(&params, &trust, &target))
        .await
}
