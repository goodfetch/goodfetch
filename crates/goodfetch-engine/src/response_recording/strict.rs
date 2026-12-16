//! Pre-startup and pre-resume validation for `strict_replay` Response
//! recordings (ADR 0105, #4868).
//!
//! Refuses any incompatible inherited service, loopback `network.resolve`
//! mapping, disabled browser egress relay, network Sink, callback, Notification
//! channel, external Secret/Model provider, remote `cdp_url`, OTLP endpoint,
//! Clean-up update source, browser mirror, custom Plugin index, object-storage
//! Checkpoint, unapproved remote transfer, or unconfined/network-capable Plugin
//! before starting any work, and produces a deterministic restrictions
//! fingerprint pinned alongside `archive_sha256` in `StartInput::Recording`.
//!
//! Size: one concern, pre-start and pre-resume zero-egress validation plus the
//! matching restrictions fingerprint, so every refused outbound setting and
//! service stays in lockstep with the fingerprinted snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use goodfetch_protocol::audit::AUDIT_OTLP;
use goodfetch_protocol::browser_cache::BROWSER_MIRROR;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT, CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
    CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT, CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
    CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN, CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID, CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_REGION, CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
    CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
};
use goodfetch_protocol::egress::{
    EGRESS_ALLOWED_DOMAINS, EGRESS_BLOCKED_DOMAINS, EGRESS_PRIVATE_RANGES,
};
use goodfetch_protocol::http_listener::PUBLIC_URL as HTTP_LISTENER_PUBLIC_URL;
use goodfetch_protocol::log::{OTLP_LOGS_ENDPOINT, OTLP_TRACES_ENDPOINT};
use goodfetch_protocol::notifications::NOTIFICATIONS_CHANNELS;
use goodfetch_protocol::ops::OTLP_METRICS_ENDPOINT;
use goodfetch_protocol::page::CONTENT_EXTRACTOR;
use goodfetch_protocol::page::browser_host::BROWSER_HOST;
use goodfetch_protocol::page::proxy::{PROXY_PROVIDER, PROXY_PROVIDERS, PROXY_SERVER};
use goodfetch_protocol::plugin::hook::HOOKS;
use goodfetch_protocol::plugin::index::PLUGIN_INDEX_URL;
use goodfetch_protocol::plugin::kinds::{BROWSER_BACKEND, CHALLENGE_SOLVER, SEARCH_PROVIDER};
use goodfetch_protocol::plugin::settings::PLUGINS;
use goodfetch_protocol::plugin::{Grant, NetworkLevel, PluginKindName};
use goodfetch_protocol::response_cache::{REPLAY_NOT_ALLOWED, ReplayNotAllowedDetails};
use goodfetch_protocol::run::{Recording, RecordingMode};
use goodfetch_protocol::secrets::code_sources::CODE_SOURCES;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDERS_AWS_SM_ENDPOINT, SECRET_PROVIDERS_AWS_SM_REGION,
    SECRET_PROVIDERS_AZURE_KV_AUTHORITY, SECRET_PROVIDERS_AZURE_KV_ENDPOINT,
    SECRET_PROVIDERS_BW_COMMAND, SECRET_PROVIDERS_GCP_SM_ENDPOINT, SECRET_PROVIDERS_OP_COMMAND,
    SECRET_PROVIDERS_VAULT_ADDRESS,
};
use goodfetch_protocol::security::{
    SECURITY_BROWSER_SANDBOX, SECURITY_RAW_CDP_EGRESS_PROXY, SECURITY_RESOLVED_IP_CHECK,
};
use goodfetch_protocol::settings::{
    CLEAN_UP_FOLLOW_LATEST, CLEAN_UP_UPDATE, CLEAN_UP_VERSION, FILTER_LISTS_EXTRA, NETWORK_RESOLVE,
    SESSION_SOURCE, SettingsLayer,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::call_error::CallError;
use crate::dns::HostMapping;
use crate::plugin_store::PluginStore;
use crate::sandbox_probe::SandboxProbe;
use crate::settings::Resolved;
use crate::tasks::TaskOwner;

/// Foxhound setting names checked by name so `goodfetch-engine` does not import
/// `goodfetch_protocol::foxhound` (ADRs 0087 and 0099).
const CRAWL_SYNDICATION_WEBSUB_MODE_NAME: &str = "crawl.syndication.websub.mode";
const FETCH_BACKEND_NAME: &str = "fetch.backend";
const PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME: &str = "paid_fetch.chain_rpc_endpoints";
const PAID_FETCH_DOMAINS_NAME: &str = "paid_fetch.domains";
const SESSION_POOL_SOURCES_NAME: &str = "session.pool.sources";
const SINKS_NAME: &str = "sinks";

/// Pinned canonical `StartInput::Recording` record persisted for
/// `RecordingMode::StrictReplay` Runs (#4868): pins exact archive content and
/// effective confinement/service restrictions across `start` resume and
/// `run.resume`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrictRecordingInput {
    /// Always [`RecordingMode::StrictReplay`].
    pub mode: RecordingMode,
    /// Original archive path as given when the Run started.
    pub path: String,
    /// Whether the caller explicitly allowed transfer to an Exposed/remote
    /// Daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_remote_transfer: bool,
    /// Lowercase hex SHA-256 digest of the exact archive bytes (or sorted
    /// multi-file WARC directory contents).
    pub archive_sha256: String,
    /// Lowercase hex SHA-256 digest of the Run's effective confinement and
    /// service restriction state.
    pub restrictions_fingerprint: String,
}

impl StrictRecordingInput {
    /// Builds a pinned strict-replay input record from the start's `recording`,
    /// opened archive `archive_sha256`, and validated
    /// `restrictions_fingerprint`.
    #[must_use]
    pub fn new(
        recording: &Recording,
        archive_sha256: String,
        restrictions_fingerprint: String,
    ) -> Self {
        Self {
            mode: RecordingMode::StrictReplay,
            path: recording.path.clone(),
            allow_remote_transfer: recording.allow_remote_transfer,
            archive_sha256,
            restrictions_fingerprint,
        }
    }

    /// Converts back to the base [`Recording`] value.
    #[must_use]
    pub fn to_recording(&self) -> Recording {
        Recording {
            mode: self.mode,
            path: self.path.clone(),
            allow_remote_transfer: self.allow_remote_transfer,
        }
    }
}

/// Inputs required to validate a `strict_replay` Run's effective settings,
/// Plugins, callbacks, and endpoint exposure before starting or resuming any
/// work (#4868).
pub struct StrictReplayContext<'a> {
    /// Resolved settings for the Run (including inherited machine/project/
    /// connection layers).
    pub resolved: &'a Resolved,
    /// Whether this call reached an Exposed (remote) Daemon.
    pub exposed: bool,
    /// Whether the caller explicitly opted into remote archive transfer.
    pub allow_remote_transfer: bool,
    /// Optional checkpoint path/URI passed to `start` or `resume`.
    pub checkpoint: Option<&'a str>,
    /// Installed Plugin store used to inspect enabled Plugins' manifests.
    pub plugin_store: &'a PluginStore,
    /// Engine sandbox/confinement probe for checking Plugin confinement.
    pub sandbox_probe: &'a SandboxProbe,
    /// Connection-registered SDK handlers (callbacks), keyed by Plugin kind to
    /// declared handler names, when any.
    pub sdk_handlers: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    /// Engine task owner for blocking Plugin-store and sandbox-probe reads.
    pub owner: &'a TaskOwner,
}

/// SDK callback Plugin kinds that represent external/outbound services or
/// callbacks incompatible with zero-egress strict replay.
const FORBIDDEN_SDK_CALLBACK_KINDS: &[&str] = &[
    "model",
    "secret",
    "notification",
    "proxy",
    "sink",
    "search",
    "challenge",
    "decision",
    "browser",
    "code",
];

/// Plugin kinds whose manifests represent outbound services incompatible with
/// strict replay.
const OUTBOUND_PLUGIN_KINDS: &[&str] = &[
    "sink",
    "notification",
    "secret",
    "model",
    "decision",
    "proxy",
    "search",
    "challenge",
    "code",
    "browser",
];

/// Local-only built-in Sink types that never make network connections on their
/// own (when carrying neither `embedding` nor `webhook` config).
const LOCAL_SINK_TYPES: &[&str] = &["sqlite", "duckdb"];

/// Validates that `context` satisfies every zero-egress strict-replay
/// precondition (all 11 `CONFIGURED_KINDS`, loopback `network.resolve`,
/// `security.raw_cdp_egress_proxy`, network Sinks, callbacks, Notification
/// channels, Model/Secret providers, remote `cdp_url`, OTLP, Clean-up updates,
/// browser mirrors, custom Plugin index, object-storage Checkpoints, remote
/// transfer opt-in, and unconfined/network-capable Plugins) and returns the
/// canonical `restrictions_fingerprint` SHA-256 hex digest (#4868).
///
/// # Errors
///
/// Returns `replay_not_allowed` with structured [`ReplayNotAllowedDetails`]
/// naming the first incompatible setting, service, layer, and fix.
pub async fn validate_strict_replay(
    context: &StrictReplayContext<'_>,
) -> Result<String, CallError> {
    if context.exposed && !context.allow_remote_transfer {
        return Err(refuse(
            "remote_transfer_not_allowed",
            None,
            Some("remote_engine"),
            None,
            "Run strict replay locally on an Attached or local Daemon engine, or set `allow_remote_transfer: true` on `recording` to explicitly transfer the archive.",
            "Strict replay refuses transferring a local Response recording to a remote engine unless `allow_remote_transfer: true` is explicitly set.",
        ));
    }

    if let Some(checkpoint) = context.checkpoint
        && is_remote_checkpoint_uri(checkpoint)
    {
        return Err(refuse(
            "remote_checkpoint_not_allowed",
            None,
            Some("checkpoint_storage"),
            None,
            "Copy the Checkpoint to a local file before resuming a `strict_replay` Run.",
            format!(
                "Strict replay cannot load remote Checkpoint `{checkpoint}`; only local Checkpoint files are allowed."
            ),
        ));
    }

    let resolved = context.resolved;
    check_confinement_and_mapping(resolved)?;
    check_configured_endpoints(resolved)?;
    check_sinks_and_callbacks(resolved, context.sdk_handlers)?;
    check_plugins(
        resolved,
        context.plugin_store,
        context.sandbox_probe,
        context.owner,
    )
    .await?;

    Ok(restrictions_fingerprint(resolved, context.sdk_handlers))
}

/// Checks browser egress relay confinement and `network.resolve`.
fn check_confinement_and_mapping(resolved: &Resolved) -> Result<(), CallError> {
    if !resolved.get::<bool>(&SECURITY_RAW_CDP_EGRESS_PROXY) {
        return Err(refuse_setting(
            resolved,
            &SECURITY_RAW_CDP_EGRESS_PROXY,
            "browser_egress_relay",
            "Keep `security.raw_cdp_egress_proxy: true` for `strict_replay`.",
            "Strict replay requires `security.raw_cdp_egress_proxy: true` so browser children are confined behind the deny-all loopback egress relay.",
        ));
    }

    if !HostMapping::of(resolved).is_empty() {
        return Err(refuse_setting(
            resolved,
            &NETWORK_RESOLVE,
            "network_resolve",
            "Clear `network.resolve` before starting or resuming a `strict_replay` Run (or use ordinary `mode: \"replay\"` when mixing live loopback hosts).",
            "Strict replay refuses live `network.resolve` host mappings (including loopback overrides) so no request bypasses the recording.",
        ));
    }

    Ok(())
}

/// Checks all outbound `ConfiguredKind` settings (proxies, remote browsers,
/// OTLP, Clean-up updates, browser mirrors, Plugin index, object-storage
/// Checkpoints, external Secret providers, Notification channels, Model/Search/
/// Challenge/Code-source/Paid-fetch endpoints).
fn check_configured_endpoints(resolved: &Resolved) -> Result<(), CallError> {
    check_proxy_and_browser_endpoints(resolved)?;
    check_telemetry_and_rule_endpoints(resolved)?;
    check_storage_and_secret_endpoints(resolved)?;
    check_external_service_endpoints(resolved)
}

fn check_proxy_and_browser_endpoints(resolved: &Resolved) -> Result<(), CallError> {
    // 1. Proxies (ConfiguredKind::Proxy)
    reject_non_empty_text(
        resolved,
        &PROXY_SERVER,
        "proxy",
        "Remove `proxy.server` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_text(
        resolved,
        &PROXY_PROVIDER,
        "proxy",
        "Remove `proxy.provider` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_map(
        resolved,
        &PROXY_PROVIDERS,
        "proxy",
        "Clear `proxy.providers` before starting or resuming a `strict_replay` Run.",
    )?;

    // 2. Remote browser / cdp_url / browser.host / browser.backend (ConfiguredKind::CdpUrl)
    if session_source_has_cdp_url(resolved.value(&SESSION_SOURCE)) {
        return Err(refuse_setting(
            resolved,
            &SESSION_SOURCE,
            "cdp_url",
            "Remove `cdp_url` from `session.source` so strict replay launches a confined local browser.",
            "Strict replay refuses `session.source.cdp_url` because an external browser cannot be confined to zero egress.",
        ));
    }
    if effective_value_named(resolved, SESSION_POOL_SOURCES_NAME)
        .as_array()
        .is_some_and(|sources| sources.iter().any(session_source_has_cdp_url))
    {
        return Err(refuse_setting_named(
            resolved,
            SESSION_POOL_SOURCES_NAME,
            "cdp_url",
            "Remove `cdp_url` entries from `session.pool.sources` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses `cdp_url` entries in `session.pool.sources` because an external browser cannot be confined to zero egress.",
        ));
    }
    if !resolved.value(&BROWSER_HOST).is_null() {
        return Err(refuse_setting(
            resolved,
            &BROWSER_HOST,
            "browser_host",
            "Clear `browser.host` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses configured `browser.host` because a remote Browser host cannot be confined to zero egress.",
        ));
    }
    reject_non_empty_text(
        resolved,
        &BROWSER_BACKEND,
        "browser_backend",
        "Clear `browser.backend` before starting or resuming a `strict_replay` Run.",
    )?;
    Ok(())
}

fn check_telemetry_and_rule_endpoints(resolved: &Resolved) -> Result<(), CallError> {
    // 3. Notification channels / webhooks (ConfiguredKind::NotificationChannel)
    reject_non_empty_map(
        resolved,
        &NOTIFICATIONS_CHANNELS,
        "notification_channel",
        "Clear `notifications.channels` before starting or resuming a `strict_replay` Run.",
    )?;

    // 4. OTLP telemetry & audit export (ConfiguredKind::Otlp)
    for setting in [
        &OTLP_TRACES_ENDPOINT,
        &OTLP_METRICS_ENDPOINT,
        &OTLP_LOGS_ENDPOINT,
    ] {
        reject_non_empty_text(
            resolved,
            setting,
            "otlp",
            &format!(
                "Clear `{}` before starting or resuming a `strict_replay` Run.",
                setting.name
            ),
        )?;
    }
    if resolved.get::<bool>(&AUDIT_OTLP) {
        return Err(refuse_setting(
            resolved,
            &AUDIT_OTLP,
            "otlp",
            "Set `audit.otlp: false` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses `audit.otlp: true` because it exports Audit events over the network.",
        ));
    }

    // 5. Clean-up rule updates & remote filter lists (ConfiguredKind::CleanUpRulesSource)
    let clean_up_update: &str = resolved.get(&CLEAN_UP_UPDATE);
    if clean_up_update != "release" {
        return Err(refuse_setting(
            resolved,
            &CLEAN_UP_UPDATE,
            "clean_up_rules_source",
            "Set `clean_up.update: \"release\"` before starting or resuming a `strict_replay` Run.",
            format!(
                "Strict replay refuses `clean_up.update: \"{clean_up_update}\"`, which fetches Clean-up rules from remote sources."
            ),
        ));
    }
    reject_non_empty_text(
        resolved,
        &CLEAN_UP_VERSION,
        "clean_up_rules_source",
        "Clear `clean_up.version` before starting or resuming a `strict_replay` Run.",
    )?;
    if resolved.value(&CLEAN_UP_FOLLOW_LATEST).as_bool() == Some(true) {
        return Err(refuse_setting(
            resolved,
            &CLEAN_UP_FOLLOW_LATEST,
            "clean_up_rules_source",
            "Set `clean_up.follow_latest: false` (or unset it) before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses `clean_up.follow_latest: true`, which adopts remotely fetched Clean-up rules.",
        ));
    }
    if has_remote_filter_list(resolved.value(&FILTER_LISTS_EXTRA)) {
        return Err(refuse_setting(
            resolved,
            &FILTER_LISTS_EXTRA,
            "clean_up_rules_source",
            "Remove remote URLs from `filter_lists.extra` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses remote `filter_lists.extra` URLs.",
        ));
    }

    // 6. Browser mirror (ConfiguredKind::BrowserMirror)
    reject_non_default_configured(
        resolved,
        &BROWSER_MIRROR,
        "browser_mirror",
        "Unset `browser.mirror` before starting or resuming a `strict_replay` Run.",
        "Strict replay refuses configured `browser.mirror` endpoints.",
    )?;

    // 7. Plugin index (ConfiguredKind::PluginIndex)
    reject_non_default_configured(
        resolved,
        &PLUGIN_INDEX_URL,
        "plugin_index",
        "Unset `plugin.index.url` before starting or resuming a `strict_replay` Run.",
        "Strict replay refuses configured `plugin.index.url` endpoints.",
    )?;
    Ok(())
}

fn check_storage_and_secret_endpoints(resolved: &Resolved) -> Result<(), CallError> {
    // 8. Object-storage Checkpoints (ConfiguredKind::CheckpointStorage)
    for setting in [
        &CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
        &CHECKPOINT_OBJECT_STORAGE_S3_REGION,
        &CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID,
        &CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
        &CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
        &CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
        &CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN,
        &CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT,
        &CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT,
        &CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
        &CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
    ] {
        reject_non_empty_text(
            resolved,
            setting,
            "checkpoint_storage",
            &format!(
                "Clear `{}` before starting or resuming a `strict_replay` Run.",
                setting.name
            ),
        )?;
    }

    // 9. External Secret providers (ConfiguredKind::SecretProvider)
    for setting in [
        &SECRET_PROVIDERS_OP_COMMAND,
        &SECRET_PROVIDERS_BW_COMMAND,
        &SECRET_PROVIDERS_VAULT_ADDRESS,
        &SECRET_PROVIDERS_AWS_SM_REGION,
        &SECRET_PROVIDERS_AWS_SM_ENDPOINT,
    ] {
        reject_non_empty_text(
            resolved,
            setting,
            "secret_provider",
            &format!(
                "Clear `{}` before starting or resuming a `strict_replay` Run.",
                setting.name
            ),
        )?;
    }
    for setting in [
        &SECRET_PROVIDERS_GCP_SM_ENDPOINT,
        &SECRET_PROVIDERS_AZURE_KV_ENDPOINT,
        &SECRET_PROVIDERS_AZURE_KV_AUTHORITY,
    ] {
        reject_non_default_configured(
            resolved,
            setting,
            "secret_provider",
            &format!(
                "Unset `{}` before starting or resuming a `strict_replay` Run.",
                setting.name
            ),
            format!(
                "Strict replay refuses configured external Secret provider setting `{}`.",
                setting.name
            ),
        )?;
    }
    check_external_secret_references(resolved)
}

fn check_external_service_endpoints(resolved: &Resolved) -> Result<(), CallError> {
    // 10. External Model / Search / Challenge / Code-source / Paid-fetch / WebSub services
    reject_non_empty_text(
        resolved,
        &SEARCH_PROVIDER,
        "search_provider",
        "Clear `search.provider` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_text(
        resolved,
        &CHALLENGE_SOLVER,
        "challenge_solver",
        "Clear `challenge.solver` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_map(
        resolved,
        &CODE_SOURCES,
        "code_source",
        "Clear `code_sources` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_map_named(
        resolved,
        PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME,
        "paid_fetch",
        "Clear `paid_fetch.chain_rpc_endpoints` before starting or resuming a `strict_replay` Run.",
    )?;
    reject_non_empty_array_named(
        resolved,
        PAID_FETCH_DOMAINS_NAME,
        "paid_fetch",
        "Clear `paid_fetch.domains` before starting or resuming a `strict_replay` Run.",
    )?;
    if effective_value_named(resolved, CRAWL_SYNDICATION_WEBSUB_MODE_NAME).as_str() == Some("on") {
        return Err(refuse_setting_named(
            resolved,
            CRAWL_SYNDICATION_WEBSUB_MODE_NAME,
            "websub_callback",
            "Set `crawl.syndication.websub.mode: \"off\"` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses `crawl.syndication.websub.mode: \"on\"` because WebSub subscribes to external hubs.",
        ));
    }
    reject_non_empty_text(
        resolved,
        &HTTP_LISTENER_PUBLIC_URL,
        "websub_callback",
        "Clear `http_listener.public_url` before starting or resuming a `strict_replay` Run.",
    )?;

    Ok(())
}

/// Checks configured Sinks (refusing network Sinks, callbacks, and embedding
/// model calls) and Connection-registered outbound SDK callbacks.
fn check_sinks_and_callbacks(
    resolved: &Resolved,
    sdk_handlers: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> Result<(), CallError> {
    if let Some(sinks) = effective_value_named(resolved, SINKS_NAME).as_object() {
        let layer = layer_name_named(resolved, SINKS_NAME);
        for (name, config) in sinks {
            let sink_type = config.get("type").and_then(Value::as_str);
            let has_embedding = config.get("embedding").is_some_and(|v| !v.is_null());
            let has_webhook = config.get("webhook").is_some_and(|v| !v.is_null());
            let local_only = sink_type.is_some_and(|kind| LOCAL_SINK_TYPES.contains(&kind))
                && !has_embedding
                && !has_webhook;
            if !local_only {
                let kind_label = sink_type.unwrap_or("sdk_callback");
                let setting_key = format!("sinks.{name}");
                return Err(refuse(
                    "incompatible_sink",
                    Some(setting_key.as_str()),
                    Some("sink"),
                    layer.as_deref(),
                    &format!(
                        "Remove Sink `{name}` (`{kind_label}`) before starting or resuming a `strict_replay` Run."
                    ),
                    format!(
                        "Strict replay refuses Sink `{name}` (type `{kind_label}`) because it sends records to a network destination, external callback, or model."
                    ),
                ));
            }
        }
    }

    if let Some(declared) = sdk_handlers {
        check_declared_callbacks(declared)?;
    }

    Ok(())
}

/// Refuses any Connection-registered outbound SDK callback kind.
fn check_declared_callbacks(
    declared: &std::collections::BTreeMap<String, BTreeSet<String>>,
) -> Result<(), CallError> {
    for kind in FORBIDDEN_SDK_CALLBACK_KINDS {
        if let Some(names) = declared.get(*kind)
            && !names.is_empty()
        {
            let first = names.iter().next().map_or("", String::as_str);
            let service = match *kind {
                "model" | "decision" => "model_provider",
                "secret" => "secret_provider",
                "notification" => "notification_channel",
                "proxy" => "proxy",
                "sink" => "sink",
                _ => "callback",
            };
            return Err(refuse(
                "incompatible_callback",
                None,
                Some(service),
                None,
                &format!(
                    "Disconnect or omit the `{kind}` SDK callback (`{first}`) before starting or resuming a `strict_replay` Run."
                ),
                format!("Strict replay refuses Connection-registered `{kind}` callback `{first}`."),
            ));
        }
    }
    Ok(())
}

/// Inspects every configured or referenced Plugin in the Run and refuses any
/// Plugin that requests network access (`network_level != none`, non-empty
/// `permissions.domains`, `TargetConnections`, outbound Plugin kind) or would
/// run unconfined on this host.
async fn check_plugins(
    resolved: &Resolved,
    plugin_store: &PluginStore,
    sandbox_probe: &SandboxProbe,
    owner: &TaskOwner,
) -> Result<(), CallError> {
    let names = referenced_plugin_names(resolved);
    if names.is_empty() {
        return Ok(());
    }

    let store = plugin_store.clone();
    let probe = sandbox_probe.clone();
    let layer = layer_name(resolved, &PLUGINS);
    let check_names: Vec<String> = names.into_iter().collect();
    let check_result = owner
        .blocking(move || verify_plugin_manifests(&store, &probe, &check_names))
        .await;

    if let Err((name, message)) = check_result {
        return Err(refuse(
            "unconfined_or_network_plugin",
            Some(&format!("plugins.{name}")),
            Some("plugin"),
            layer.as_deref(),
            &format!(
                "Disable or remove Plugin `{name}` before starting or resuming a `strict_replay` Run."
            ),
            message,
        ));
    }

    Ok(())
}

fn referenced_plugin_names(resolved: &Resolved) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Some(map) = resolved.value(&PLUGINS).as_object() {
        for (name, entry) in map {
            let unapproved = entry
                .get("approved")
                .and_then(Value::as_bool)
                .is_some_and(|approved| !approved);
            if !unapproved {
                names.insert(name.clone());
            }
        }
    }
    if let Some(hooks) = resolved.value(&HOOKS).as_object() {
        for value in hooks.values() {
            if let Some(list) = value.as_array() {
                for item in list {
                    if let Some(name) = item.as_str() {
                        names.insert(name.to_owned());
                    } else if let Some(name) = item.get("plugin").and_then(Value::as_str) {
                        names.insert(name.to_owned());
                    }
                }
            }
        }
    }
    if let Some(extractor) = resolved.value(&CONTENT_EXTRACTOR).as_str()
        && !extractor.is_empty()
        && !matches!(extractor, "default" | "dom_smoothie" | "trafilatura")
    {
        names.insert(extractor.to_owned());
    }
    if let Some(backend) = effective_value_named(resolved, FETCH_BACKEND_NAME).as_str()
        && !backend.is_empty()
        && !matches!(backend, "default" | "built_in")
    {
        names.insert(backend.to_owned());
    }
    names
}

fn verify_plugin_manifests(
    store: &PluginStore,
    probe: &SandboxProbe,
    check_names: &[String],
) -> Result<(), (String, String)> {
    let confinement_unavailable = probe.plugin_confinement(NetworkLevel::None).is_err();
    for name in check_names {
        let Ok(installed) = store.installed(name) else {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses Plugin `{name}` whose manifest cannot be verified as confined and network-free."
                ),
            ));
        };
        let manifest = &installed.manifest;
        if manifest.network_level != NetworkLevel::None {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses Plugin `{name}` with network level `{}` (only `none` is allowed).",
                    manifest.network_level.as_str()
                ),
            ));
        }
        if !manifest.permissions.domains.is_empty() {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses Plugin `{name}` because it declares outbound `permissions.domains`."
                ),
            ));
        }
        if manifest
            .permissions
            .grants
            .contains(&Grant::TargetConnections)
        {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses Plugin `{name}` because it requests `target_connections`."
                ),
            ));
        }
        if let Some(kind) = manifest
            .kinds
            .iter()
            .find(|kind| is_outbound_plugin_kind(kind))
        {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses outbound Plugin `{name}` of kind `{}`.",
                    kind.as_str()
                ),
            ));
        }
        if confinement_unavailable {
            return Err((
                name.clone(),
                format!(
                    "Strict replay refuses process Plugin `{name}` on this host because full process confinement is unavailable."
                ),
            ));
        }
    }
    Ok(())
}

/// Checks `run_state.key_reference` and `secrets.placeholders` for external
/// Secret provider references (anything other than local `env:`, `file:`,
/// `keychain:`, or `secretfile:`).
fn check_external_secret_references(resolved: &Resolved) -> Result<(), CallError> {
    if let Some(reference) = resolved.value(&RUN_STATE_KEY_REFERENCE).as_str()
        && is_external_secret_reference(reference)
    {
        return Err(refuse_setting(
            resolved,
            &RUN_STATE_KEY_REFERENCE,
            "secret_provider",
            "Use a local `env:` or `file:` key reference (or unset `run_state.key_reference`) for `strict_replay`.",
            format!(
                "Strict replay refuses external Secret provider reference `{reference}` in `run_state.key_reference`."
            ),
        ));
    }
    if let Some(placeholders) = resolved.value(&SECRETS_PLACEHOLDERS).as_object() {
        for (name, value) in placeholders {
            let reference = value
                .as_str()
                .or_else(|| value.get("reference").and_then(Value::as_str));
            if let Some(reference) = reference
                && is_external_secret_reference(reference)
            {
                return Err(refuse_setting(
                    resolved,
                    &SECRETS_PLACEHOLDERS,
                    "secret_provider",
                    &format!(
                        "Replace external Secret placeholder `{name}` with a local `env:`/`file:` reference or remove it before starting or resuming a `strict_replay` Run."
                    ),
                    format!(
                        "Strict replay refuses external Secret provider reference in `secrets.placeholders.{name}`."
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Computes a deterministic SHA-256 fingerprint of the effective confinement
/// and outbound-service settings for pinning in `StartInput::Recording`
/// (#4868).
#[must_use]
pub fn restrictions_fingerprint(
    resolved: &Resolved,
    sdk_handlers: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> String {
    let declared_handlers: Vec<(&str, Vec<&str>)> = sdk_handlers
        .map(|declared| {
            declared
                .iter()
                .map(|(kind, names)| {
                    (
                        kind.as_str(),
                        names.iter().map(String::as_str).collect::<Vec<_>>(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let snapshot = json!({
        "version": 1,
        "egress.allowed_domains": resolved.value(&EGRESS_ALLOWED_DOMAINS),
        "egress.blocked_domains": resolved.value(&EGRESS_BLOCKED_DOMAINS),
        "egress.private_ranges": resolved.value(&EGRESS_PRIVATE_RANGES),
        "security.raw_cdp_egress_proxy": resolved.value(&SECURITY_RAW_CDP_EGRESS_PROXY),
        "security.resolved_ip_check": resolved.value(&SECURITY_RESOLVED_IP_CHECK),
        "security.browser_sandbox": resolved.value(&SECURITY_BROWSER_SANDBOX),
        "network.resolve": resolved.value(&NETWORK_RESOLVE),
        "sinks": effective_value_named(resolved, SINKS_NAME),
        "notifications.channels": resolved.value(&NOTIFICATIONS_CHANNELS),
        "plugins": resolved.value(&PLUGINS),
        "hooks": resolved.value(&HOOKS),
        "session.source": resolved.value(&SESSION_SOURCE),
        "session.pool.sources": effective_value_named(resolved, SESSION_POOL_SOURCES_NAME),
        "clean_up.update": resolved.value(&CLEAN_UP_UPDATE),
        "clean_up.version": resolved.value(&CLEAN_UP_VERSION),
        "clean_up.follow_latest": resolved.value(&CLEAN_UP_FOLLOW_LATEST),
        "filter_lists.extra": resolved.value(&FILTER_LISTS_EXTRA),
        "otlp.traces_endpoint": resolved.value(&OTLP_TRACES_ENDPOINT),
        "otlp.metrics_endpoint": resolved.value(&OTLP_METRICS_ENDPOINT),
        "otlp.logs_endpoint": resolved.value(&OTLP_LOGS_ENDPOINT),
        "audit.otlp": resolved.value(&AUDIT_OTLP),
        "browser.mirror": resolved.value(&BROWSER_MIRROR),
        "browser.host": resolved.value(&BROWSER_HOST),
        "browser.backend": resolved.value(&BROWSER_BACKEND),
        "plugin.index.url": resolved.value(&PLUGIN_INDEX_URL),
        "proxy.server": resolved.value(&PROXY_SERVER),
        "proxy.provider": resolved.value(&PROXY_PROVIDER),
        "proxy.providers": resolved.value(&PROXY_PROVIDERS),
        "search.provider": resolved.value(&SEARCH_PROVIDER),
        "challenge.solver": resolved.value(&CHALLENGE_SOLVER),
        "code_sources": resolved.value(&CODE_SOURCES),
        "paid_fetch.domains": effective_value_named(resolved, PAID_FETCH_DOMAINS_NAME),
        "paid_fetch.chain_rpc_endpoints": effective_value_named(resolved, PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME),
        "content.extractor": resolved.value(&CONTENT_EXTRACTOR),
        "fetch.backend": effective_value_named(resolved, FETCH_BACKEND_NAME),
        "crawl.syndication.websub.mode": effective_value_named(resolved, CRAWL_SYNDICATION_WEBSUB_MODE_NAME),
        "http_listener.public_url": resolved.value(&HTTP_LISTENER_PUBLIC_URL),
        "sdk_handlers": declared_handlers,
    });
    sha256_hex(snapshot.to_string().as_bytes())
}

/// Computes the lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_remote_checkpoint_uri(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("s3://") || lower.starts_with("gs://") || lower.starts_with("az://")
}

fn is_external_secret_reference(reference: &str) -> bool {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((scheme, _)) = trimmed.split_once(':') else {
        return false;
    };
    !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "env" | "file" | "keychain" | "secretfile"
    )
}

fn session_source_has_cdp_url(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "cdp_url" | "running_browser"))
            || object
                .get("cdp_url")
                .and_then(Value::as_str)
                .is_some_and(|url| !url.trim().is_empty())
    })
}

fn has_remote_filter_list(value: &Value) -> bool {
    let is_remote = |text: &str| {
        let lower = text.trim().to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    };
    match value {
        Value::Array(items) => items.iter().any(|item| {
            item.as_str().is_some_and(is_remote)
                || item
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(is_remote)
        }),
        Value::Object(map) => map.values().any(|item| {
            item.as_str().is_some_and(is_remote)
                || item
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(is_remote)
        }),
        _ => false,
    }
}

fn is_outbound_plugin_kind(kind: &PluginKindName) -> bool {
    OUTBOUND_PLUGIN_KINDS.contains(&kind.as_str())
}

fn reject_non_empty_text(
    resolved: &Resolved,
    setting: &Setting,
    service: &str,
    fix: &str,
) -> Result<(), CallError> {
    if resolved
        .value(setting)
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
    {
        return Err(refuse_setting(
            resolved,
            setting,
            service,
            fix,
            format!(
                "Strict replay refuses configured `{}` (`{service}`) to guarantee zero engine egress.",
                setting.name
            ),
        ));
    }
    Ok(())
}

fn effective_value_named<'a>(resolved: &'a Resolved, name: &str) -> &'a Value {
    resolved
        .effective_named(name)
        .map_or(&Value::Null, |effective| &effective.value)
}

fn reject_non_empty_map_named(
    resolved: &Resolved,
    name: &str,
    service: &str,
    fix: &str,
) -> Result<(), CallError> {
    if effective_value_named(resolved, name)
        .as_object()
        .is_some_and(|map| !map.is_empty())
    {
        return Err(refuse_setting_named(
            resolved,
            name,
            service,
            fix,
            format!(
                "Strict replay refuses non-empty `{name}` (`{service}`) to guarantee zero engine egress."
            ),
        ));
    }
    Ok(())
}

fn reject_non_empty_map(
    resolved: &Resolved,
    setting: &Setting,
    service: &str,
    fix: &str,
) -> Result<(), CallError> {
    reject_non_empty_map_named(resolved, setting.name, service, fix)
}

fn reject_non_empty_array_named(
    resolved: &Resolved,
    name: &str,
    service: &str,
    fix: &str,
) -> Result<(), CallError> {
    if effective_value_named(resolved, name)
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        return Err(refuse_setting_named(
            resolved,
            name,
            service,
            fix,
            format!(
                "Strict replay refuses non-empty `{name}` (`{service}`) to guarantee zero engine egress."
            ),
        ));
    }
    Ok(())
}

fn reject_non_default_configured(
    resolved: &Resolved,
    setting: &Setting,
    service: &str,
    fix: &str,
    message: impl Into<String>,
) -> Result<(), CallError> {
    if resolved
        .effective(setting)
        .is_some_and(|effective| effective.layer != SettingsLayer::Default)
    {
        return Err(refuse_setting(resolved, setting, service, fix, message));
    }
    Ok(())
}

fn layer_name(resolved: &Resolved, setting: &Setting) -> Option<String> {
    layer_name_named(resolved, setting.name)
}

fn layer_name_named(resolved: &Resolved, name: &str) -> Option<String> {
    resolved.effective_named(name).and_then(|effective| {
        serde_json::to_value(effective.layer)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
    })
}

fn refuse_setting(
    resolved: &Resolved,
    setting: &Setting,
    service: &str,
    fix: &str,
    message: impl Into<String>,
) -> CallError {
    refuse_setting_named(resolved, setting.name, service, fix, message)
}

fn refuse_setting_named(
    resolved: &Resolved,
    name: &str,
    service: &str,
    fix: &str,
    message: impl Into<String>,
) -> CallError {
    let layer = layer_name_named(resolved, name);
    refuse(
        "strict_replay_incompatible",
        Some(name),
        Some(service),
        layer.as_deref(),
        fix,
        message,
    )
}

fn refuse(
    reason: &str,
    setting: Option<&str>,
    service: Option<&str>,
    layer: Option<&str>,
    fix: &str,
    message: impl Into<String>,
) -> CallError {
    CallError::new(
        &REPLAY_NOT_ALLOWED,
        message.into(),
        &ReplayNotAllowedDetails {
            reason: Some(reason.to_owned()),
            setting: setting.map(str::to_owned),
            service: service.map(str::to_owned),
            layer: layer.map(str::to_owned),
            fix: Some(fix.to_owned()),
        },
    )
}

#[cfg(test)]
mod tests;
