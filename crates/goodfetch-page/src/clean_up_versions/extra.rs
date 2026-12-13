//! User-configured extra Filter lists (`filter_lists.extra`, ADR 0047):
//! fetched from URLs (checked as Operator-configured endpoints when set in
//! Operator policy, user or local non-model project configuration, and as
//! page-reachable addresses when set in a Recipe, Run, or a project
//! configuration supplied by a model Client or an Exposed Daemon's Client) or
//! read from local files, cached in the Browser cache under their content
//! digest, and compiled once per digest beside the Run's base Clean-up rules.
//! Their scriptlets run only when set in Operator policy, user or project
//! configuration (ADRs 0028, 0047).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::browser_cache::HeldArtifact;
use goodfetch_engine::egress::{ConfiguredKind, EgressClass, Policy};
use goodfetch_engine::runs::RulesContext;
use goodfetch_engine::settings::{Resolved, get_or_default};
use goodfetch_protocol::browser_cache::{
    ARTIFACT_DOWNLOAD_FAILED, ARTIFACT_UNAVAILABLE_OFFLINE, ArtifactDownloadFailedDetails,
    ArtifactId, ArtifactKind, ArtifactUnavailableOfflineDetails, DownloadFailure, PinnedBy,
};
use goodfetch_protocol::egress::EGRESS_OFFLINE;
use goodfetch_protocol::settings::{
    CLEAN_UP_FETCH_TIMEOUT, FILTER_LISTS_EXTRA, SETTING_INVALID, SettingInvalidDetails,
    SettingLimit, SettingsLayer,
};
use serde_json::json;

use super::{FILE_LIMIT, Sources, within};
use crate::clean_up_versions::failures::Unobtained;

/// What a Run's `filter_lists.extra` asks for when non-empty.
#[derive(Clone, Debug)]
pub(super) struct ExtraAsked {
    pub(super) entries: Vec<String>,
    pub(super) layer: SettingsLayer,
    pub(super) for_model: bool,
    pub(super) exposed: bool,
    pub(super) accounts: bool,
    pub(super) timeout: Duration,
}

/// The extra Filter lists fetched or read for one Run, kept in the Browser
/// cache while the Run lives.
#[derive(Clone)]
pub(super) struct FetchedExtra {
    pub(super) digest: String,
    pub(super) entries: Vec<String>,
    pub(super) texts: Arc<Vec<String>>,
    pub(super) layer: SettingsLayer,
    pub(super) _artifact: Option<Arc<HeldArtifact>>,
}

/// Whether `filter_lists.extra` set at `layer` may contribute `+js(...)`
/// scriptlets (ADR 0047: Operator policy, user or project configuration only;
/// on a Daemon with accounts, Operator policy only; never Recipe, Run, Session
/// or agent surfaces).
pub(crate) const fn scriptlets_allowed(layer: SettingsLayer, accounts_enabled: bool) -> bool {
    if accounts_enabled {
        matches!(layer, SettingsLayer::OperatorPolicy)
    } else {
        matches!(
            layer,
            SettingsLayer::OperatorPolicy
                | SettingsLayer::UserConfiguration
                | SettingsLayer::ProjectConfiguration
        )
    }
}

/// Whether `filter_lists.extra` may read local filesystem paths (ADR 0047):
/// only Operator policy, user or project configuration on a local engine; on a
/// remote or accounts Daemon, Operator policy only; never from a Recipe, a
/// Run, or a Client acting for a model.
pub(crate) const fn local_file_allowed(
    layer: SettingsLayer,
    for_model: bool,
    exposed: bool,
    accounts_enabled: bool,
) -> bool {
    if for_model {
        return false;
    }
    if exposed || accounts_enabled {
        matches!(layer, SettingsLayer::OperatorPolicy)
    } else {
        matches!(
            layer,
            SettingsLayer::OperatorPolicy
                | SettingsLayer::UserConfiguration
                | SettingsLayer::ProjectConfiguration
        )
    }
}

/// Reads `filter_lists.extra` from resolved `settings`; returns `None` when
/// unset or empty.
pub(super) fn asked(settings: Option<&Resolved>) -> Option<ExtraAsked> {
    let resolved = settings?;
    let effective = resolved.effective(&FILTER_LISTS_EXTRA)?;
    let entries: Vec<String> = effective
        .value
        .as_array()?
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    if entries.is_empty() {
        return None;
    }
    let exposed = resolved.on_an_exposed_daemon();
    let accounts = goodfetch_engine::accounts::enabled(Some(resolved), exposed);
    Some(ExtraAsked {
        entries,
        layer: effective.layer,
        for_model: effective.for_model,
        exposed,
        accounts,
        timeout: get_or_default(settings, &CLEAN_UP_FETCH_TIMEOUT),
    })
}

/// The egress class of `filter_lists.extra` URLs: Operator-configured from a
/// configuration layer, except a project configuration supplied by a model
/// Client or an Exposed Daemon's Client, which is downgraded to page-reachable
/// (matching `plugin_gate::SettingsSource::class` and `egress::cdp_url`).
fn url_egress_class(layer: SettingsLayer, for_model: bool, exposed: bool) -> EgressClass {
    if layer == SettingsLayer::ProjectConfiguration && (for_model || exposed) {
        return EgressClass::PageReachable;
    }
    ConfiguredKind::CleanUpRulesSource.classed().class(layer)
}

/// Fetches or reads every entry of `asked` and keeps them in the Browser cache.
///
/// # Errors
///
/// `egress_refused` when a Recipe/Run URL is refused by egress,
/// `artifact_unavailable_offline` when `egress.offline` blocks a URL,
/// `artifact_download_failed` when a URL fetch fails or times out, or
/// `setting_invalid` when a local path or scheme is invalid or unreadable.
pub(super) async fn fetch(
    asked: &ExtraAsked,
    settings: Option<&Resolved>,
    sources: &Sources,
    context: &RulesContext<'_>,
    now: jiff::Timestamp,
) -> Result<FetchedExtra, CallError> {
    let operator = url_egress_class(asked.layer, asked.for_model, asked.exposed)
        == EgressClass::OperatorConfigured;
    let page_policy = if operator {
        None
    } else {
        Some(page_policy_of(settings, asked.layer)?)
    };
    let mut texts = Vec::with_capacity(asked.entries.len());
    let mut files = Vec::with_capacity(asked.entries.len());
    for (index, entry) in asked.entries.iter().enumerate() {
        let text = if entry.starts_with("https://") || entry.starts_with("http://") {
            fetch_url(entry, asked, sources, page_policy.as_ref(), context).await?
        } else if entry.contains("://") {
            return Err(invalid_entry(
                asked.layer,
                entry,
                "uses an unsupported URL scheme (expected `https://`, `http://`, or a file path)",
            ));
        } else {
            if !local_file_allowed(asked.layer, asked.for_model, asked.exposed, asked.accounts) {
                return Err(invalid_entry(
                    asked.layer,
                    entry,
                    "local file paths are only allowed in Operator policy, user or project configuration (and Operator policy only on a remote or accounts Daemon; never from a Recipe, Run, or model Client)",
                ));
            }
            read_file(entry, asked.layer, sources).await?
        };
        files.push((format!("extra-{index}.txt"), text.as_bytes().to_vec()));
        texts.push(text);
    }
    let (digest, artifact) = sources.keep_extra(files, now).await.map_err(|failure| {
        download_failed(
            asked,
            "local",
            DownloadFailure::Network,
            &failure.to_string(),
            context,
        )
    })?;
    Ok(FetchedExtra {
        digest,
        entries: asked.entries.clone(),
        texts: Arc::new(texts),
        layer: asked.layer,
        _artifact: Some(Arc::new(artifact)),
    })
}

async fn fetch_url(
    url: &str,
    asked: &ExtraAsked,
    sources: &Sources,
    page_policy: Option<&Policy>,
    context: &RulesContext<'_>,
) -> Result<String, CallError> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_default();
    let fetched = within(
        context.clock,
        asked.timeout,
        sources.get_extra_source(url, page_policy, FILE_LIMIT),
    )
    .await;
    let answer = match fetched {
        Ok(Ok(answer)) => answer,
        Ok(Err(refused)) => return Err(refused),
        Err(Unobtained::Offline { layer }) => {
            return Err(offline_refusal(url, layer, context));
        }
        Err(Unobtained::ClientCertificate(error)) => {
            return Err(error);
        }
        Err(failure) => {
            return Err(download_failed(
                asked,
                &host,
                DownloadFailure::Network,
                &format!(
                    "`{}` could not fetch `{url}`: {failure}",
                    FILTER_LISTS_EXTRA.name
                ),
                context,
            ));
        }
    };
    if answer.status != 200 {
        return Err(download_failed(
            asked,
            &host,
            DownloadFailure::HttpStatus {
                status: answer.status,
            },
            &format!(
                "`{}` URL `{url}` answered HTTP {}",
                FILTER_LISTS_EXTRA.name, answer.status
            ),
            context,
        ));
    }
    String::from_utf8(answer.body)
        .map_err(|_| invalid_entry(asked.layer, url, "is not valid UTF-8 Filter-list text"))
}

async fn read_file(
    path: &str,
    layer: SettingsLayer,
    sources: &Sources,
) -> Result<String, CallError> {
    let owned = PathBuf::from(path);
    let max_bytes = u64::try_from(FILE_LIMIT).unwrap_or(u64::MAX);
    let read = sources
        .blocking(move || {
            goodfetch_engine::saved_identities::read_file_capped_blocking(&owned, max_bytes)
        })
        .await;
    let bytes = read.map_err(|error| invalid_entry(layer, path, &error))?;
    String::from_utf8(bytes)
        .map_err(|_| invalid_entry(layer, path, "is not valid UTF-8 Filter-list text"))
}

fn page_policy_of(settings: Option<&Resolved>, layer: SettingsLayer) -> Result<Policy, CallError> {
    match settings {
        Some(settings) => Policy::of(settings),
        None => Policy::new(&["*"], &[] as &[&str]),
    }
    .map_err(|invalid| {
        CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` holds `{}`, which is no host",
                invalid.setting, invalid.entry
            ),
            &SettingInvalidDetails {
                key: invalid.setting.to_owned(),
                layer: Some(layer),
                reason: format!("`{}` is no host", invalid.entry),
                limit: None,
                fix: None,
            },
        )
    })
}

fn invalid_entry(layer: SettingsLayer, entry: &str, reason: &str) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        format!("`{}` entry `{entry}` {reason}", FILTER_LISTS_EXTRA.name),
        &SettingInvalidDetails {
            key: FILTER_LISTS_EXTRA.name.to_owned(),
            layer: Some(layer),
            reason: reason.to_owned(),
            limit: None,
            fix: None,
        },
    )
}

fn offline_refusal(url: &str, layer: SettingsLayer, context: &RulesContext<'_>) -> CallError {
    CallError::new(
        &ARTIFACT_UNAVAILABLE_OFFLINE,
        format!(
            "`{}` URL `{url}` cannot be fetched while `{}` is on",
            FILTER_LISTS_EXTRA.name, EGRESS_OFFLINE.name
        ),
        &ArtifactUnavailableOfflineDetails {
            artifact: ArtifactId {
                kind: ArtifactKind::CleanUpRules,
                name: "extra".to_owned(),
                build: url.to_owned(),
            },
            pinned_by: PinnedBy {
                product: context.product,
                product_version: context.product_version.clone(),
            }
            .pinners(),
            cache: context.home.root().display().to_string(),
            limit: SettingLimit {
                key: EGRESS_OFFLINE.name.to_owned(),
                value: json!(true),
                layer,
                origin: None,
            },
            fix: "Lift `egress.offline`, or pass a local file path in `filter_lists.extra`."
                .to_owned(),
        },
    )
}

fn download_failed(
    asked: &ExtraAsked,
    host: &str,
    failure: DownloadFailure,
    message: &str,
    context: &RulesContext<'_>,
) -> CallError {
    CallError::new(
        &ARTIFACT_DOWNLOAD_FAILED,
        message.to_owned(),
        &ArtifactDownloadFailedDetails {
            artifact: ArtifactId {
                kind: ArtifactKind::CleanUpRules,
                name: "extra".to_owned(),
                build: asked.entries.join(","),
            },
            pinned_by: PinnedBy {
                product: context.product,
                product_version: context.product_version.clone(),
            }
            .pinners(),
            host: host.to_owned(),
            failure,
            fix: "Point `filter_lists.extra` at a reachable HTTP(S) URL or a local file path, or leave it empty.".to_owned(),
        },
    )
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::CallError;
    use goodfetch_engine::audit::AuditLog;
    use goodfetch_engine::browser_cache::VerifyMode;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::pinned_download::Fetching;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::runs::RulesContext;
    use goodfetch_engine::secrets::{Carried, DriverSlot, Keychain, Secrets};
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunKind;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};

    use super::{asked, fetch, local_file_allowed, scriptlets_allowed};
    use crate::clean_up_versions::{Kept, Sources};

    pub(in crate::clean_up_versions) fn test_driver_slot(
        home: &Home,
        owner: &TaskOwner,
    ) -> DriverSlot {
        let audit = Arc::new(AuditLog::of(home, None, Arc::new(owner.child())));
        #[expect(
            clippy::disallowed_methods,
            reason = "the test's Secrets draw their retry jitter from a seeded Entropy (ADR 0059)"
        )]
        let entropy = Entropy::seeded(0);
        let driver = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy,
            },
            audit,
            Arc::new(owner.child()),
            Clock::system(),
        );
        let keys = DriverSlot::default();
        keys.fill(&driver);
        keys
    }

    async fn fetch_project_extra_with_operator_client_cert(
        layer: SettingsLayer,
        for_model: bool,
        exposed: bool,
    ) -> CallError {
        let env = TestEnv::new();
        #[expect(
            clippy::disallowed_types,
            reason = "the test binds a loopback listener so the TCP handshake opens before TLS client-certificate resolution"
        )]
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let home = Home::new(env.home().to_path_buf());
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let keys = test_driver_slot(&home, &owner);
        let url = format!("https://extra.test:{port}/rules.txt");
        let Value::Object(user) = json!({
            "egress": { "private_ranges": ["127.0.0.1/32"] },
            "network": { "resolve": { "extra.test": ["127.0.0.1"] } },
            "tls": {
                "client_certificates": {
                    "extra.test": {
                        "certificate": env.folder().join("unused.pem").display().to_string(),
                        "key": "vault:secret/endpoint#key",
                    }
                }
            }
        }) else {
            unreachable!("a JSON object");
        };
        let Value::Object(project_obj) = json!({ "filter_lists": { "extra": [url] } }) else {
            unreachable!("a JSON object");
        };
        let mut project = Values::read(
            SettingsLayer::ProjectConfiguration,
            &project_obj,
            Product::Collie,
        )
        .unwrap();
        if for_model {
            project = project.from_model();
        }
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &user,
                Product::Collie,
            )
            .unwrap(),
            project_configuration: project,
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
        let mut extra = asked(Some(&resolved)).unwrap();
        extra.layer = layer;
        extra.exposed = exposed;
        let fetching = Fetching::of(&resolved, Clock::system(), &owner, Some(&keys)).await;
        let sources = Sources {
            fetching,
            kept: Kept::in_home(&home, owner.child(), VerifyMode::Changed),
            state: env.folder().join("clean-up-rules.json"),
            channel: String::new(),
            lists: BTreeMap::new(),
            limits: Limits::default(),
        };
        let version = ProductVersion::parse("1.4.0").unwrap();
        let ctx = RulesContext {
            settings: None,
            kind: RunKind::Collie,
            home: &home,
            clock: Clock::system(),
            product: Product::Collie,
            product_version: &version,
            owner: &owner,
            secrets: &keys,
        };
        let result = tokio::select! {
            result = fetch(&extra, Some(&resolved), &sources, &ctx, jiff::Timestamp::UNIX_EPOCH) => result,
            () = async {
                while let Ok((stream, _)) = listener.accept().await {
                    drop(stream);
                }
            } => unreachable!("listener loop exits only when dropped"),
        };
        result
            .err()
            .expect("extra fetch must fail against EOF/vault listener")
    }

    #[tokio::test]
    async fn project_extra_from_model_or_exposed_daemon_downgrades_to_page_reachable() {
        let from_model = fetch_project_extra_with_operator_client_cert(
            SettingsLayer::ProjectConfiguration,
            true,
            false,
        )
        .await;
        assert_eq!(
            from_model.code(),
            "artifact_download_failed",
            "model-supplied project filter_lists.extra must strip Operator client certs (not refuse vault key): {from_model:?}"
        );

        let from_exposed = fetch_project_extra_with_operator_client_cert(
            SettingsLayer::ProjectConfiguration,
            false,
            true,
        )
        .await;
        assert_eq!(
            from_exposed.code(),
            "artifact_download_failed",
            "exposed-daemon project filter_lists.extra must strip Operator client certs (not refuse vault key): {from_exposed:?}"
        );

        let from_local_project = fetch_project_extra_with_operator_client_cert(
            SettingsLayer::ProjectConfiguration,
            false,
            false,
        )
        .await;
        assert_eq!(
            (
                from_local_project.code(),
                from_local_project
                    .details()
                    .and_then(|details| details.get("key"))
                    .and_then(Value::as_str),
            ),
            ("setting_invalid", Some("tls.client_certificates")),
            "local non-model project filter_lists.extra stays Operator-configured: {from_local_project:?}"
        );

        let from_operator = fetch_project_extra_with_operator_client_cert(
            SettingsLayer::OperatorPolicy,
            false,
            true,
        )
        .await;
        assert_eq!(
            (
                from_operator.code(),
                from_operator
                    .details()
                    .and_then(|details| details.get("key"))
                    .and_then(Value::as_str),
            ),
            ("setting_invalid", Some("tls.client_certificates")),
            "Operator policy filter_lists.extra on an exposed daemon stays Operator-configured: {from_operator:?}"
        );
    }

    #[test]
    fn scriptlets_require_operator_policy_when_accounts_are_enabled() {
        assert!(scriptlets_allowed(SettingsLayer::OperatorPolicy, false));
        assert!(scriptlets_allowed(SettingsLayer::UserConfiguration, false));
        assert!(scriptlets_allowed(
            SettingsLayer::ProjectConfiguration,
            false
        ));
        assert!(!scriptlets_allowed(SettingsLayer::Recipe, false));
        assert!(!scriptlets_allowed(SettingsLayer::Run, false));

        assert!(scriptlets_allowed(SettingsLayer::OperatorPolicy, true));
        assert!(!scriptlets_allowed(SettingsLayer::UserConfiguration, true));
        assert!(!scriptlets_allowed(
            SettingsLayer::ProjectConfiguration,
            true
        ));
        assert!(!scriptlets_allowed(SettingsLayer::Recipe, true));
        assert!(!scriptlets_allowed(SettingsLayer::Run, true));
    }

    #[test]
    fn local_files_are_refused_for_recipes_runs_models_and_remote_or_accounts_daemons() {
        assert!(local_file_allowed(
            SettingsLayer::OperatorPolicy,
            false,
            false,
            false
        ));
        assert!(local_file_allowed(
            SettingsLayer::UserConfiguration,
            false,
            false,
            false
        ));
        assert!(local_file_allowed(
            SettingsLayer::ProjectConfiguration,
            false,
            false,
            false
        ));
        assert!(!local_file_allowed(
            SettingsLayer::Recipe,
            false,
            false,
            false
        ));
        assert!(!local_file_allowed(SettingsLayer::Run, false, false, false));

        // Model clients never read local files at any layer that came from them.
        assert!(!local_file_allowed(
            SettingsLayer::ProjectConfiguration,
            true,
            false,
            false
        ));
        assert!(!local_file_allowed(SettingsLayer::Run, true, false, false));

        // Exposed or accounts Daemons permit local files only in Operator policy.
        assert!(local_file_allowed(
            SettingsLayer::OperatorPolicy,
            false,
            true,
            false
        ));
        assert!(!local_file_allowed(
            SettingsLayer::UserConfiguration,
            false,
            true,
            false
        ));
        assert!(!local_file_allowed(
            SettingsLayer::ProjectConfiguration,
            false,
            true,
            false
        ));
        assert!(local_file_allowed(
            SettingsLayer::OperatorPolicy,
            false,
            false,
            true
        ));
        assert!(!local_file_allowed(
            SettingsLayer::UserConfiguration,
            false,
            false,
            true
        ));
    }
}
