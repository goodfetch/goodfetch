//! Outbound setting and confinement checks for `strict_replay` Response
//! recordings (ADR 0105, #4868).

use goodfetch_protocol::audit::AUDIT_OTLP;
use goodfetch_protocol::browser_cache::BROWSER_MIRROR;
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT, CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
    CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT, CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
    CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN, CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID, CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_REGION, CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
    CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
};
use goodfetch_protocol::http_listener::PUBLIC_URL as HTTP_LISTENER_PUBLIC_URL;
use goodfetch_protocol::log::{OTLP_LOGS_ENDPOINT, OTLP_TRACES_ENDPOINT};
use goodfetch_protocol::notifications::NOTIFICATIONS_CHANNELS;
use goodfetch_protocol::ops::OTLP_METRICS_ENDPOINT;
use goodfetch_protocol::page::access_mode::IDENTIFIED_SIGNING_KEY;
use goodfetch_protocol::page::browser_host::BROWSER_HOST;
use goodfetch_protocol::page::proxy::{PROXY_PROVIDER, PROXY_PROVIDERS, PROXY_SERVER};
use goodfetch_protocol::plugin::kinds::{BROWSER_BACKEND, CHALLENGE_SOLVER, SEARCH_PROVIDER};
use goodfetch_protocol::politeness::store::POLITENESS_STORE;
use goodfetch_protocol::secrets::code_sources::CODE_SOURCES;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDERS_AWS_SM_ENDPOINT, SECRET_PROVIDERS_AWS_SM_REGION,
    SECRET_PROVIDERS_AZURE_KV_AUTHORITY, SECRET_PROVIDERS_AZURE_KV_ENDPOINT,
    SECRET_PROVIDERS_BW_COMMAND, SECRET_PROVIDERS_GCP_SM_ENDPOINT, SECRET_PROVIDERS_OP_COMMAND,
    SECRET_PROVIDERS_VAULT_ADDRESS, SECRETS_RESOLVE_EACH_USE,
};
use goodfetch_protocol::security::SECURITY_RAW_CDP_EGRESS_PROXY;
use goodfetch_protocol::settings::{
    CLEAN_UP_FOLLOW_LATEST, CLEAN_UP_UPDATE, CLEAN_UP_VERSION, FILTER_LISTS_EXTRA, NETWORK_RESOLVE,
    SESSION_HTTP_CREDENTIALS, SESSION_SOURCE,
};
use goodfetch_protocol::tls::TLS_CLIENT_CERTIFICATES;
use serde_json::Value;

use crate::call_error::CallError;
use crate::dns::HostMapping;
use crate::settings::Resolved;

use super::{
    CRAWL_SYNDICATION_WEBSUB_MODE_NAME, PAID_FETCH_CHAIN_RPC_ENDPOINTS_NAME,
    PAID_FETCH_DOMAINS_NAME, PLUGIN_INDEX_URL_NAME, SESSION_POOL_SOURCES_NAME,
    effective_value_named, refuse_setting, refuse_setting_named, reject_non_default_configured,
    reject_non_default_configured_named, reject_non_empty_array_named, reject_non_empty_map,
    reject_non_empty_map_named, reject_non_empty_text,
};

/// Checks browser egress relay confinement and `network.resolve`.
pub(super) fn check_confinement_and_mapping(resolved: &Resolved) -> Result<(), CallError> {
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
pub(super) fn check_configured_endpoints(resolved: &Resolved) -> Result<(), CallError> {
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

    // 2. Remote browser / cdp_url / profile_directory / browser.host / browser.backend
    if session_source_has_cdp_url(resolved.value(&SESSION_SOURCE)) {
        return Err(refuse_setting(
            resolved,
            &SESSION_SOURCE,
            "cdp_url",
            "Remove `cdp_url` from `session.source` so strict replay launches a confined local browser.",
            "Strict replay refuses `session.source.cdp_url` because an external browser cannot be confined to zero egress.",
        ));
    }
    if session_source_is_profile_directory(resolved.value(&SESSION_SOURCE)) {
        return Err(refuse_setting(
            resolved,
            &SESSION_SOURCE,
            "profile_directory",
            "Remove `profile_directory` from `session.source` so strict replay launches a fresh browser context behind the deny-all egress relay.",
            "Strict replay refuses `session.source` with `kind: \"profile_directory\"` because it runs on the default browser context without per-context egress relay confinement.",
        ));
    }
    if let Some(sources) = effective_value_named(resolved, SESSION_POOL_SOURCES_NAME).as_array() {
        if sources.iter().any(session_source_has_cdp_url) {
            return Err(refuse_setting_named(
                resolved,
                SESSION_POOL_SOURCES_NAME,
                "cdp_url",
                "Remove `cdp_url` entries from `session.pool.sources` before starting or resuming a `strict_replay` Run.",
                "Strict replay refuses `cdp_url` entries in `session.pool.sources` because an external browser cannot be confined to zero egress.",
            ));
        }
        if sources.iter().any(session_source_is_profile_directory) {
            return Err(refuse_setting_named(
                resolved,
                SESSION_POOL_SOURCES_NAME,
                "profile_directory",
                "Remove `profile_directory` entries from `session.pool.sources` before starting or resuming a `strict_replay` Run.",
                "Strict replay refuses `profile_directory` entries in `session.pool.sources` because they run on the default browser context without per-context egress relay confinement.",
            ));
        }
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
    reject_non_default_configured_named(
        resolved,
        PLUGIN_INDEX_URL_NAME,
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
    if !resolved.value(&POLITENESS_STORE).is_null() {
        return Err(refuse_setting(
            resolved,
            &POLITENESS_STORE,
            "politeness_store",
            "Unset `politeness.store` before starting or resuming a `strict_replay` Run.",
            "Strict replay refuses configured `politeness.store` because it opens network connections to a Valkey or Redis server.",
        ));
    }

    Ok(())
}

/// Checks Secret-reference-bearing settings for external Secret provider
/// references (anything other than local `env:`, `file:`, `keychain:`, or
/// `secretfile:`).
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
    if let Some(reference) = resolved.value(&IDENTIFIED_SIGNING_KEY).as_str()
        && is_external_secret_reference(reference)
    {
        return Err(refuse_setting(
            resolved,
            &IDENTIFIED_SIGNING_KEY,
            "secret_provider",
            "Use a local `env:` or `file:` key reference (or unset `identified.signing_key`) for `strict_replay`.",
            format!(
                "Strict replay refuses external Secret provider reference `{reference}` in `identified.signing_key`."
            ),
        ));
    }
    if let Some(entries) = resolved.value(&SECRETS_RESOLVE_EACH_USE).as_array() {
        for entry in entries {
            if let Some(reference) = entry.as_str()
                && is_external_secret_reference(reference)
            {
                return Err(refuse_setting(
                    resolved,
                    &SECRETS_RESOLVE_EACH_USE,
                    "secret_provider",
                    "Remove external Secret provider references from `secrets.resolve_each_use` before starting or resuming a `strict_replay` Run.",
                    format!(
                        "Strict replay refuses external Secret provider reference `{reference}` in `secrets.resolve_each_use`."
                    ),
                ));
            }
        }
    }
    if let Some(certificates) = resolved.value(&TLS_CLIENT_CERTIFICATES).as_object() {
        for (domain, entry) in certificates {
            if let Some(reference) = entry.get("key").and_then(Value::as_str)
                && is_external_secret_reference(reference)
            {
                return Err(refuse_setting(
                    resolved,
                    &TLS_CLIENT_CERTIFICATES,
                    "secret_provider",
                    &format!(
                        "Replace external Secret reference in `tls.client_certificates.{domain}.key` with a local `env:`/`file:` reference or remove it before starting or resuming a `strict_replay` Run."
                    ),
                    format!(
                        "Strict replay refuses external Secret provider reference `{reference}` in `tls.client_certificates.{domain}.key`."
                    ),
                ));
            }
        }
    }
    check_session_and_placeholder_secret_references(resolved)
}

/// Checks Session credentials, Session source keys, and Secret placeholders for
/// external Secret provider references.
fn check_session_and_placeholder_secret_references(resolved: &Resolved) -> Result<(), CallError> {
    if let Some(credentials) = resolved.value(&SESSION_HTTP_CREDENTIALS).as_array() {
        for entry in credentials {
            if let Some(reference) = entry.get("password").and_then(Value::as_str)
                && is_external_secret_reference(reference)
            {
                return Err(refuse_setting(
                    resolved,
                    &SESSION_HTTP_CREDENTIALS,
                    "secret_provider",
                    "Use a local `env:`/`file:` Secret reference in `session.http_credentials` or remove it before starting or resuming a `strict_replay` Run.",
                    format!(
                        "Strict replay refuses external Secret provider reference `{reference}` in `session.http_credentials`."
                    ),
                ));
            }
        }
    }
    if let Some(reference) = session_source_key_reference(resolved.value(&SESSION_SOURCE))
        && is_external_secret_reference(reference)
    {
        return Err(refuse_setting(
            resolved,
            &SESSION_SOURCE,
            "secret_provider",
            "Use a local `env:`/`file:` Secret reference for `session.source.key` before starting or resuming a `strict_replay` Run.",
            format!(
                "Strict replay refuses external Secret provider reference `{reference}` in `session.source.key`."
            ),
        ));
    }
    if let Some(sources) = effective_value_named(resolved, SESSION_POOL_SOURCES_NAME).as_array() {
        for source in sources {
            if let Some(reference) = session_source_key_reference(source)
                && is_external_secret_reference(reference)
            {
                return Err(refuse_setting_named(
                    resolved,
                    SESSION_POOL_SOURCES_NAME,
                    "secret_provider",
                    "Use local `env:`/`file:` Secret references for `session.pool.sources` keys before starting or resuming a `strict_replay` Run.",
                    format!(
                        "Strict replay refuses external Secret provider reference `{reference}` in `session.pool.sources`."
                    ),
                ));
            }
        }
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

pub(super) fn is_external_secret_reference(reference: &str) -> bool {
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

fn session_source_is_profile_directory(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|object| object.get("kind"))
        .and_then(Value::as_str)
        == Some("profile_directory")
}

fn session_source_key_reference(value: &Value) -> Option<&str> {
    value
        .as_object()
        .and_then(|object| object.get("key"))
        .and_then(Value::as_str)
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
