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
use goodfetch_protocol::page::access_mode::IDENTIFIED_SIGNING_KEY;
use goodfetch_protocol::page::browser_host::BROWSER_HOST;
use goodfetch_protocol::page::proxy::{PROXY_PROVIDER, PROXY_PROVIDERS, PROXY_SERVER};
use goodfetch_protocol::plugin::hook::HOOKS;
use goodfetch_protocol::plugin::kinds::{BROWSER_BACKEND, CHALLENGE_SOLVER, SEARCH_PROVIDER};
use goodfetch_protocol::plugin::settings::PLUGINS;
use goodfetch_protocol::plugin::{Grant, NetworkLevel, PluginKindName};
use goodfetch_protocol::politeness::store::POLITENESS_STORE;
use goodfetch_protocol::response_cache::{REPLAY_NOT_ALLOWED, ReplayNotAllowedDetails};
use goodfetch_protocol::run::{Recording, RecordingMode};
use goodfetch_protocol::secrets::code_sources::CODE_SOURCES;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDERS_AWS_SM_ENDPOINT, SECRET_PROVIDERS_AWS_SM_REGION,
    SECRET_PROVIDERS_AZURE_KV_AUTHORITY, SECRET_PROVIDERS_AZURE_KV_ENDPOINT,
    SECRET_PROVIDERS_BW_COMMAND, SECRET_PROVIDERS_GCP_SM_ENDPOINT, SECRET_PROVIDERS_OP_COMMAND,
    SECRET_PROVIDERS_VAULT_ADDRESS, SECRETS_RESOLVE_EACH_USE,
};
use goodfetch_protocol::security::{
    SECURITY_BROWSER_SANDBOX, SECURITY_RAW_CDP_EGRESS_PROXY, SECURITY_RESOLVED_IP_CHECK,
};
use goodfetch_protocol::settings::{
    CLEAN_UP_FOLLOW_LATEST, CLEAN_UP_UPDATE, CLEAN_UP_VERSION, FILTER_LISTS_EXTRA, NETWORK_RESOLVE,
    SESSION_HTTP_CREDENTIALS, SESSION_SOURCE, SettingsLayer,
};
use goodfetch_protocol::tls::TLS_CLIENT_CERTIFICATES;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::call_error::CallError;
use crate::plugin_store::PluginStore;
use crate::sandbox_probe::SandboxProbe;
use crate::settings::Resolved;
use crate::tasks::TaskOwner;

mod endpoints;

use endpoints::{
    check_configured_endpoints, check_confinement_and_mapping, is_external_secret_reference,
};

/// Foxhound setting names checked by name so `goodfetch-engine` does not import
/// `goodfetch_protocol::foxhound` (ADRs 0087 and 0099).
const CRAWL_SYNDICATION_WEBSUB_MODE_NAME: &str = "crawl.syndication.websub.mode";
const FETCH_BACKEND_NAME: &str = "fetch.backend";
const PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME: &str = "paid_fetch.chain_rpc_endpoints";
const PAID_FETCH_DOMAINS_NAME: &str = "paid_fetch.domains";
/// Checked by name so `strict_replay` guards `plugin.index.url` without
/// counting as a product reader while `plugin_index_refresh` is marked unbuilt
/// (ADR 0083).
const PLUGIN_INDEX_URL_NAME: &str = "plugin.index.url";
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
    /// Optional lowercase hex SHA-256 digest of sorted per-Label confinement
    /// and service restriction digests for crawls with per-Label session
    /// overrides (pinned separately from `restrictions_fingerprint` so
    /// `run.resume` verifies Run-level state while `crawl.start` resume also
    /// detects Label drift).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_restrictions_fingerprint: Option<String>,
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
            label_restrictions_fingerprint: None,
        }
    }

    /// Attaches the sorted per-Label restrictions digest for crawl starts.
    #[must_use]
    pub fn with_label_restrictions_fingerprint(
        mut self,
        label_restrictions_fingerprint: Option<String>,
    ) -> Self {
        self.label_restrictions_fingerprint = label_restrictions_fingerprint;
        self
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
///
/// # Cancel safety
///
/// Pure validation plus read-only Plugin-manifest checks on `TaskOwner::blocking`;
/// dropping the future before completion mutates nothing.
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

/// Checks configured Sinks (refusing network Sinks, SDK handlers, external
/// secret destinations, and embedding model calls) and Connection-registered
/// outbound SDK handlers.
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
            let external_destination = config
                .get("destination")
                .and_then(Value::as_str)
                .is_some_and(is_external_secret_reference);
            if external_destination {
                let setting_key = format!("sinks.{name}.destination");
                return Err(refuse(
                    "strict_replay_incompatible",
                    Some(setting_key.as_str()),
                    Some("secret_provider"),
                    layer.as_deref(),
                    &format!(
                        "Replace external Secret reference in `sinks.{name}.destination` with a local `env:`/`file:` reference before starting or resuming a `strict_replay` Run."
                    ),
                    format!(
                        "Strict replay refuses Sink `{name}` because its `destination` uses an external Secret provider reference."
                    ),
                ));
            }
            let local_only = sink_type.is_some_and(|kind| LOCAL_SINK_TYPES.contains(&kind))
                && !has_embedding
                && !has_webhook;
            if !local_only {
                let kind_label = sink_type.unwrap_or("sdk_handler");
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
                        "Strict replay refuses Sink `{name}` (type `{kind_label}`) because it sends records to a network destination, SDK handler, or model."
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

/// Refuses any Connection-registered outbound SDK handler kind.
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
                    "Disconnect or omit the `{kind}` SDK handler (`{first}`) before starting or resuming a `strict_replay` Run."
                ),
                format!(
                    "Strict replay refuses Connection-registered `{kind}` SDK handler `{first}`."
                ),
            ));
        }
    }
    Ok(())
}

/// Inspects every configured or referenced Plugin or Hook in the Run and
/// refuses any Script Hook or any Plugin that requests network access
/// (`network_level != none`, non-empty `permissions.domains`,
/// `TargetConnections`, outbound Plugin kind) or would run unconfined on this
/// host.
async fn check_plugins(
    resolved: &Resolved,
    plugin_store: &PluginStore,
    sandbox_probe: &SandboxProbe,
    owner: &TaskOwner,
) -> Result<(), CallError> {
    check_script_hooks(resolved)?;
    let names = referenced_plugin_names(resolved);
    if names.is_empty() {
        return Ok(());
    }

    let store = plugin_store.clone();
    let probe = sandbox_probe.clone();
    let layer = layer_name(resolved, &PLUGINS).or_else(|| layer_name(resolved, &HOOKS));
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

fn check_script_hooks(resolved: &Resolved) -> Result<(), CallError> {
    let Some(entries) = resolved.value(&HOOKS).as_array() else {
        return Ok(());
    };
    let layer = layer_name(resolved, &HOOKS);
    for entry in entries {
        let Some(script) = entry
            .get("script")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        let hook_name = entry.get("name").and_then(Value::as_str).unwrap_or(script);
        let declares_domains = entry
            .get("permissions")
            .and_then(|perms| perms.get("domains"))
            .and_then(Value::as_array)
            .is_some_and(|domains| !domains.is_empty());
        let message = if declares_domains {
            format!(
                "Strict replay refuses Script Hook `{hook_name}` (`{script}`) because it declares outbound `permissions.domains`."
            )
        } else {
            format!(
                "Strict replay refuses Script Hook `{hook_name}` (`{script}`) because Script Hooks cannot be verified as confined and network-free."
            )
        };
        return Err(refuse(
            "unconfined_or_network_plugin",
            Some(HOOKS.name),
            Some("plugin"),
            layer.as_deref(),
            &format!(
                "Remove Script Hook `{hook_name}` from `hooks` before starting or resuming a `strict_replay` Run."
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
            let disallowed = entry.get("allow").and_then(Value::as_bool) == Some(false);
            if !disallowed {
                names.insert(name.clone());
            }
        }
    }
    if let Some(entries) = resolved.value(&HOOKS).as_array() {
        for item in entries {
            if let Some(name) = item
                .get("plugin")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                names.insert(name.to_owned());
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

/// Catalog settings hashed into [`restrictions_fingerprint`].
const FINGERPRINT_SETTINGS: &[&Setting] = &[
    &EGRESS_ALLOWED_DOMAINS,
    &EGRESS_BLOCKED_DOMAINS,
    &EGRESS_PRIVATE_RANGES,
    &SECURITY_RAW_CDP_EGRESS_PROXY,
    &SECURITY_RESOLVED_IP_CHECK,
    &SECURITY_BROWSER_SANDBOX,
    &NETWORK_RESOLVE,
    &NOTIFICATIONS_CHANNELS,
    &PLUGINS,
    &HOOKS,
    &SESSION_SOURCE,
    &SESSION_HTTP_CREDENTIALS,
    &CLEAN_UP_UPDATE,
    &CLEAN_UP_VERSION,
    &CLEAN_UP_FOLLOW_LATEST,
    &FILTER_LISTS_EXTRA,
    &OTLP_TRACES_ENDPOINT,
    &OTLP_METRICS_ENDPOINT,
    &OTLP_LOGS_ENDPOINT,
    &AUDIT_OTLP,
    &BROWSER_MIRROR,
    &BROWSER_HOST,
    &BROWSER_BACKEND,
    &PROXY_SERVER,
    &PROXY_PROVIDER,
    &PROXY_PROVIDERS,
    &SEARCH_PROVIDER,
    &CHALLENGE_SOLVER,
    &CODE_SOURCES,
    &CONTENT_EXTRACTOR,
    &HTTP_LISTENER_PUBLIC_URL,
    &POLITENESS_STORE,
    &RUN_STATE_KEY_REFERENCE,
    &IDENTIFIED_SIGNING_KEY,
    &SECRETS_RESOLVE_EACH_USE,
    &SECRETS_PLACEHOLDERS,
    &TLS_CLIENT_CERTIFICATES,
    &SECRET_PROVIDERS_OP_COMMAND,
    &SECRET_PROVIDERS_BW_COMMAND,
    &SECRET_PROVIDERS_VAULT_ADDRESS,
    &SECRET_PROVIDERS_AWS_SM_REGION,
    &SECRET_PROVIDERS_AWS_SM_ENDPOINT,
    &SECRET_PROVIDERS_GCP_SM_ENDPOINT,
    &SECRET_PROVIDERS_AZURE_KV_ENDPOINT,
    &SECRET_PROVIDERS_AZURE_KV_AUTHORITY,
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
];

/// Foxhound and unbuilt setting names hashed into [`restrictions_fingerprint`].
const FINGERPRINT_NAMED_SETTINGS: &[&str] = &[
    SINKS_NAME,
    SESSION_POOL_SOURCES_NAME,
    PAID_FETCH_DOMAINS_NAME,
    PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME,
    PLUGIN_INDEX_URL_NAME,
    FETCH_BACKEND_NAME,
    CRAWL_SYNDICATION_WEBSUB_MODE_NAME,
];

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

    let mut entries: BTreeMap<&str, Value> = BTreeMap::new();
    entries.insert("version", json!(1));
    for setting in FINGERPRINT_SETTINGS {
        entries.insert(setting.name, resolved.value(setting).clone());
    }
    for name in FINGERPRINT_NAMED_SETTINGS {
        entries.insert(name, effective_value_named(resolved, name).clone());
    }
    entries.insert("sdk_handlers", json!(declared_handlers));

    let payload = serde_json::to_string(&entries)
        .expect("invariant: restrictions fingerprint map encodes as JSON");
    sha256_hex(payload.as_bytes())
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
    reject_non_default_configured_named(resolved, setting.name, service, fix, message)
}

fn reject_non_default_configured_named(
    resolved: &Resolved,
    name: &str,
    service: &str,
    fix: &str,
    message: impl Into<String>,
) -> Result<(), CallError> {
    if resolved
        .effective_named(name)
        .is_some_and(|effective| effective.layer != SettingsLayer::Default)
    {
        return Err(refuse_setting_named(resolved, name, service, fix, message));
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
