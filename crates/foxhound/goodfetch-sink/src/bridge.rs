//! Bridge Sinks: Airbyte destination images and Singer targets running in a
//! rootless container at `direct` network level (ADRs 0026, 0033 and 0127;
//! spec #597, issue 1134).
//!
//! Each Bridge Sink:
//! 1. Requires a digest-pinned image reference (`<image>@sha256:<64 hex>`)
//!    named in Operator policy (`plugins.<name>` with `allow: true`, digest pin
//!    or `approved.bridge_sinks` naming the exact image).
//! 2. Releases every credential in its configuration file under
//!    `needs_secret_value` (`plugins.<name>.approved.secret_values`), auditing
//!    each release as `plugin_secret_value_released` and adding the value to
//!    the Run's redaction masks.
//! 3. Launches only under a verified non-root container runtime behind
//!    `plugin_host`'s start interface, refusing a rootful runtime with
//!    `confinement_unavailable`.
//! 4. Mounts the configuration file read-only into a read-only rootfs container
//!    with `--cap-drop=ALL`, `--security-opt=no-new-privileges`, default
//!    seccomp, and outgoing network only.
//! 5. Records container elapsed time as `plugin_units` (`qty:<sink>:container_ms`)
//!    and marks itself in `RunReport::plugins` (`form: bridge_sink`).

pub mod launcher;
pub mod protocol;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::ledger::Counted;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::secrets::{Purpose, RunSecrets, SecretError, secret_error};
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::egress::EGRESS_OFFLINE;
use goodfetch_protocol::foxhound::sink::{SINKS, SinkSettings, SinkType, WriteMode};
use goodfetch_protocol::plugin::approvals::{
    Origin, PLUGIN_NOT_ALLOWED, PLUGIN_PERMISSION_DENIED, PLUGIN_SECRET_VALUE_RELEASED, Permission,
    PluginNotAllowedDetails, PluginPermissionDeniedDetails, PluginRefusal, admit, fix,
};
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};
use goodfetch_protocol::usage::PLUGIN_UNITS;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::contract::{
    Batch, Failure, FailureKind, GuaranteeClass, Primitives, Probe, RunCopy, Written,
};
use crate::plugin_sink::SinkAccounts;

use launcher::{
    ContainerInvocation, ContainerRuntime, HostOs, ReadOnlyMount, RuntimeCandidate, RuntimeFailure,
    default_candidates, detect_runtime, start_container, translate_run_exit,
};
use protocol::{
    AirbyteCheckOutcome, AirbyteWriteOutcome, BridgeProtocol, airbyte_catalog,
    encode_airbyte_batch, encode_singer_batch, encode_singer_probe, parse_airbyte_check,
    parse_airbyte_write, singer_state_confirmed,
};

#[expect(
    clippy::disallowed_types,
    reason = "monotonic folder suffix counter never participates in lock ordering (ADR 0060)"
)]
static FOLDER_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Container path where the read-only Bridge Sink configuration file is mounted.
pub const CONTAINER_CONFIG_PATH: &str = "/goodfetch/config.json";
/// Container path where the read-only Airbyte catalog file is mounted.
pub const CONTAINER_CATALOG_PATH: &str = "/goodfetch/catalog.json";

/// A validated digest-pinned container image reference (`<name>@sha256:<64 hex>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    full: String,
    digest: String,
}

impl ImageRef {
    /// Parses `raw`, requiring a non-empty repository/image name, no leading
    /// `-` or whitespace, and an exact `@sha256:<64 lowercase hex>` digest.
    ///
    /// # Errors
    ///
    /// Explains why `raw` is not a valid digest-pinned container image.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("image reference must not be empty".to_owned());
        }
        if trimmed != raw || trimmed.starts_with('-') || trimmed.chars().any(char::is_whitespace) {
            return Err("image reference must not contain whitespace or start with `-`".to_owned());
        }
        let Some((repo, digest)) = trimmed.split_once('@') else {
            return Err(
                "a Bridge Sink `image` must be pinned by digest (`<image>@sha256:<64 hex>`)"
                    .to_owned(),
            );
        };
        if repo.is_empty() {
            return Err("image reference is missing the image name before `@sha256:`".to_owned());
        }
        let Some(hex) = digest.strip_prefix("sha256:") else {
            return Err("image digest must use `sha256:<64 lowercase hex>`".to_owned());
        };
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(
                "image digest must be `sha256:` followed by 64 lowercase hex digits".to_owned(),
            );
        }
        Ok(Self {
            full: trimmed.to_owned(),
            digest: digest.to_owned(),
        })
    }

    /// Full `<image>@sha256:<hex>` reference.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.full
    }

    /// The `sha256:<hex>` digest portion.
    #[must_use]
    pub fn digest(&self) -> &str {
        &self.digest
    }
}

/// Admits a Bridge Sink against Operator policy (`plugins.<name>`):
/// - `plugins.<name>.allow` must be `true` (not omitted, not `false`);
/// - the image must be named by digest in Operator policy (`plugins.<name>.digest`
///   matching `image.digest()` when set, and `plugins.<name>.approved.bridge_sinks`
///   covering `image.as_str()`);
/// - every Secret reference in `secret_references` must be approved under
///   `plugins.<name>.approved.secret_values` (`needs_secret_value`).
///
/// # Errors
///
/// `plugin_not_allowed` or `plugin_permission_denied`.
pub fn admit_bridge_sink(
    sink_name: &str,
    image: &ImageRef,
    secret_references: &[String],
    resolved: &Resolved,
) -> Result<(), CallError> {
    let entry = resolved
        .value(&PLUGINS)
        .get(sink_name)
        .and_then(|value| PluginEntry::read(value).ok())
        .unwrap_or_default();

    if let Err(refusal) = admit(
        Origin::ThirdParty,
        entry.allow,
        entry.digest.as_deref(),
        Some(image.digest()),
    ) {
        let (pinned, found, entry_key) = match &refusal {
            PluginRefusal::Digest { pinned } => (
                Some(pinned.clone()),
                Some(image.digest().to_owned()),
                "digest",
            ),
            PluginRefusal::Denied | PluginRefusal::NotAllowed => (None, None, "allow"),
        };
        return Err(CallError::new(
            &PLUGIN_NOT_ALLOWED,
            format!("Bridge Sink `{sink_name}` is not allowed: {refusal}."),
            &PluginNotAllowedDetails {
                plugin: sink_name.to_owned(),
                reason: refusal.reason(),
                pinned,
                found,
                fix: fix(sink_name, entry_key),
            },
        ));
    }

    let bridge_permission = Permission::BridgeSink {
        image: image.as_str().to_owned(),
    };
    if !entry.approved.covers(&bridge_permission) {
        return Err(CallError::new(
            &PLUGIN_PERMISSION_DENIED,
            format!(
                "Bridge Sink `{sink_name}` requires Operator policy approval for image `{}`.",
                image.as_str()
            ),
            &PluginPermissionDeniedDetails {
                plugin: sink_name.to_owned(),
                permission: bridge_permission,
                fix: fix(sink_name, "approved.bridge_sinks"),
            },
        ));
    }

    for reference in secret_references {
        let secret_permission = Permission::SecretValue {
            reference: reference.clone(),
        };
        if !entry.approved.covers(&secret_permission) {
            return Err(CallError::new(
                &PLUGIN_PERMISSION_DENIED,
                format!(
                    "Bridge Sink `{sink_name}` requires `needs_secret_value` approval for `{reference}`."
                ),
                &PluginPermissionDeniedDetails {
                    plugin: sink_name.to_owned(),
                    permission: secret_permission,
                    fix: fix(sink_name, "approved.secret_values"),
                },
            ));
        }
    }

    Ok(())
}

/// Validates and extracts `sinks.<name>.image` for a Bridge Sink entry.
///
/// # Errors
///
/// `setting_invalid` naming `sinks.<name>.image` when absent or not pinned by
/// `@sha256:<64 hex>`.
pub fn parse_bridge_image(
    sink_name: &str,
    settings: &SinkSettings,
    layer: SettingsLayer,
) -> Result<ImageRef, CallError> {
    let key = format!("{}.{sink_name}.image", SINKS.name);
    let Some(raw) = settings.image.as_deref() else {
        let reason = "a Bridge Sink requires `image` pinned by digest (`<image>@sha256:<64 hex>`)"
            .to_owned();
        let fix = format!(
            "set `{key}` to a digest-pinned image reference and approve it in Operator policy"
        );
        return Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` is invalid: {reason}; {fix}.",
                goodfetch_engine::named::setting_in(&key, layer)
            ),
            &SettingInvalidDetails {
                key,
                layer: Some(layer),
                reason,
                limit: None,
                fix: Some(fix),
            },
        ));
    };
    ImageRef::parse(raw).map_err(|reason| {
        let fix = format!("pin `{key}` to `<image>@sha256:<64 lowercase hex>`");
        CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` is invalid: {reason}; {fix}.",
                goodfetch_engine::named::setting_in(&key, layer)
            ),
            &SettingInvalidDetails {
                key,
                layer: Some(layer),
                reason,
                limit: None,
                fix: Some(fix),
            },
        )
    })
}

/// Releases the Secret reference named by `destination_ref` under
/// `needs_secret_value`, audits `plugin_secret_value_released`, and returns
/// the configuration JSON text to mount read-only into the container.
///
/// # Errors
///
/// [`CallError`] if the Secret cannot be resolved or its release cannot be
/// audited.
pub async fn release_bridge_config(
    sink_name: &str,
    destination_ref: &str,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
    layer: SettingsLayer,
) -> Result<String, CallError> {
    let reference = SecretReference::parse(destination_ref).map_err(|reason| {
        let key = format!("{}.{sink_name}.destination", SINKS.name);
        CallError::new(
            &SETTING_INVALID,
            format!("`{key}` is not a valid Secret reference: {reason}"),
            &SettingInvalidDetails {
                key,
                layer: Some(layer),
                reason: reason.to_string(),
                limit: None,
                fix: Some(
                    "set `destination` to a Secret reference such as `env:BRIDGE_CONFIG`"
                        .to_owned(),
                ),
            },
        )
    })?;
    let placeholder = format!("{}.{sink_name}.destination", SINKS.name);
    let purpose = Purpose {
        placeholder: &placeholder,
        domain: None,
        domains: &[],
        layer: Some(layer),
        run_id,
    };
    let resolved = secrets
        .resolve(&reference, &purpose)
        .await
        .map_err(|error| secret_error(&error))?;
    let origin = goodfetch_engine::audit::Origin {
        actor: Actor::Engine,
        surface: None,
        layer: Some(layer),
        run_id: run_id.cloned(),
    };
    let details = json!({
        "plugin": sink_name,
        "reference": reference.as_str(),
        "bridge_sink": true,
    });
    secrets
        .audit(&origin, &PLUGIN_SECRET_VALUE_RELEASED, details)
        .await
        .map_err(|source| {
            secret_error(&SecretError::Unrecorded {
                placeholder,
                reference,
                source,
            })
        })?;
    let text = resolved.expose_secret().to_owned();
    // Wrap non-JSON strings as `{"destination": ...}` so both raw JSON config
    // documents and plain DSN secrets yield valid JSON for the container's
    // `/goodfetch/config.json`.
    if serde_json::from_str::<Value>(&text).is_ok() {
        Ok(text)
    } else {
        Ok(json!({ "destination": text }).to_string())
    }
}

/// Errors returned by [`BridgeSink`] before mapping to [`Failure`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BridgeSinkError {
    /// A container runtime failure translated via ADR 0127.
    #[error("{0}")]
    Runtime(#[from] RuntimeFailure),
    /// A protocol-level failure reported by the Airbyte destination or Singer
    /// target container.
    #[error("{0}")]
    Protocol(String),
    /// The container invocation exceeded `timeout.sink_write`.
    #[error("Bridge Sink write timed out after {0:?}")]
    TimedOut(Duration),
    /// Local I/O error preparing the read-only config/catalog mount.
    #[error("Bridge Sink configuration mount error: {0}")]
    Io(String),
    /// No active Tokio runtime when called through synchronous [`Primitives`].
    #[error("Bridge Sink requires an active Tokio runtime")]
    NoRuntime,
}

/// Private temporary directory holding a Bridge Sink's read-only mounted
/// configuration file, removed on drop.
#[derive(Debug)]
struct PrivateConfigDir {
    dir: PathBuf,
    config_file: PathBuf,
}

impl PrivateConfigDir {
    fn create(sink_name: &str, config_json: &str) -> Result<Self, String> {
        let seq = FOLDER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let safe_name: String = sink_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = std::env::temp_dir().join(format!(
            "goodfetch-bridge-{safe_name}-{}-{seq}",
            std::process::id()
        ));
        #[expect(
            clippy::disallowed_methods,
            reason = "Bridge Sink creates a private 0700 directory for its read-only container config mount"
        )]
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let config_file = dir.join("config.json");
        write_private_file(&config_file, config_json)?;
        Ok(Self { dir, config_file })
    }

    fn write_catalog(&self, catalog_json: &str) -> Result<PathBuf, String> {
        let path = self.dir.join("catalog.json");
        write_private_file(&path, catalog_json)?;
        Ok(path)
    }

    fn config_path(&self) -> &Path {
        &self.config_file
    }

    fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for PrivateConfigDir {
    fn drop(&mut self) {
        #[expect(
            clippy::disallowed_methods,
            reason = "cleaning up Bridge Sink private config directory on drop"
        )]
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write_private_file(path: &Path, content: &str) -> Result<(), String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "writing Bridge Sink read-only mounted config/catalog file inside its private 0700 directory"
    )]
    std::fs::write(path, content).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Mode 0o444 inside a 0o700 directory allows the rootless container's
        // mapped UID to read the bind-mounted file while keeping host access
        // restricted to the owning user.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444));
    }
    Ok(())
}

/// Configuration for constructing a [`BridgeSink`].
#[derive(Clone)]
pub struct BridgeSinkConfig {
    /// Sink name under `sinks.<name>`.
    pub name: String,
    /// Airbyte or Singer protocol.
    pub protocol: BridgeProtocol,
    /// Validated digest-pinned image reference.
    pub image: ImageRef,
    /// Verified non-root container runtime.
    pub runtime: ContainerRuntime,
    /// Write mode configured on the Sink.
    pub mode: WriteMode,
    /// Optional key fields for keyed write modes.
    pub key: Option<Vec<String>>,
    /// Released configuration JSON text to mount read-only.
    pub config_json: String,
    /// Redaction masks (includes every released Secret value).
    pub masks: Masks,
    /// Clock for timeout & container-time measurement.
    pub clock: Clock,
    /// Per-write timeout (`timeout.sink_write`).
    pub write_timeout: Duration,
    /// Whether `egress.offline` is enabled.
    pub offline: bool,
    /// Optional Run accounting for charging container time as `plugin_units`.
    pub accounts: Option<SinkAccounts>,
    /// Optional entrypoint override (for probes/tests).
    pub entrypoint: Option<String>,
}

/// A Bridge Sink running an approved Airbyte destination or Singer target
/// image in a rootless container (ADRs 0026 and 0033).
pub struct BridgeSink {
    name: String,
    protocol: BridgeProtocol,
    image: ImageRef,
    runtime: ContainerRuntime,
    mode: WriteMode,
    key: Option<Vec<String>>,
    config_dir: Arc<PrivateConfigDir>,
    masks: Masks,
    clock: Clock,
    write_timeout: Duration,
    offline: bool,
    accounts: Option<SinkAccounts>,
    entrypoint: Option<String>,
}

impl BridgeSink {
    /// Creates a [`BridgeSink`] from a verified runtime, admitted image, and
    /// released configuration JSON.
    ///
    /// # Errors
    ///
    /// When the private read-only configuration mount cannot be created.
    pub fn new(config: BridgeSinkConfig) -> Result<Self, String> {
        let config_dir = PrivateConfigDir::create(&config.name, &config.config_json)?;
        Ok(Self {
            name: config.name,
            protocol: config.protocol,
            image: config.image,
            runtime: config.runtime,
            mode: config.mode,
            key: config.key,
            config_dir: Arc::new(config_dir),
            masks: config.masks,
            clock: config.clock,
            write_timeout: config.write_timeout,
            offline: config.offline,
            accounts: config.accounts,
            entrypoint: config.entrypoint,
        })
    }

    /// Detects the host's rootless container runtime using the default
    /// candidates (`podman`, then `docker`).
    ///
    /// # Errors
    ///
    /// Typed [`CallError`] (`confinement_unavailable` for a rootful runtime,
    /// `sink_unavailable` otherwise).
    pub async fn detect_default_runtime(
        sink_name: &str,
        masks: &Masks,
    ) -> Result<ContainerRuntime, CallError> {
        Self::detect_runtime_with(sink_name, &default_candidates(), HostOs::current(), masks).await
    }

    /// Detects a rootless container runtime from explicit `candidates` and
    /// `host_os` (used by tests and probes).
    ///
    /// # Errors
    ///
    /// Typed [`CallError`] mapped through ADR 0127's translation point.
    pub async fn detect_runtime_with(
        sink_name: &str,
        candidates: &[RuntimeCandidate],
        host_os: HostOs,
        masks: &Masks,
    ) -> Result<ContainerRuntime, CallError> {
        detect_runtime(candidates, host_os, masks)
            .await
            .map_err(|failure| failure.into_call_error(sink_name))
    }

    /// Maps `SinkType::Airbyte | SinkType::Singer` to [`BridgeProtocol`].
    #[must_use]
    pub const fn protocol_for(sink_type: SinkType) -> Option<BridgeProtocol> {
        match sink_type {
            SinkType::Airbyte => Some(BridgeProtocol::Airbyte),
            SinkType::Singer => Some(BridgeProtocol::Singer),
            _ => None,
        }
    }

    /// Runs one container invocation, feeds `stdin_bytes`, collects stdout and
    /// stderr under `timeout`, translates non-zero exits via ADR 0127, and
    /// records container elapsed time as `plugin_units`.
    async fn run_container(
        &self,
        mounts: Vec<ReadOnlyMount>,
        container_args: Vec<String>,
        stdin_bytes: Option<String>,
        timeout: Duration,
    ) -> Result<String, BridgeSinkError> {
        let invocation = ContainerInvocation {
            image: self.image.as_str().to_owned(),
            mounts,
            entrypoint: self.entrypoint.clone(),
            container_args,
            offline: self.offline,
        };
        let started_at = self.clock.now();
        let (mut process, mut pipes) = start_container(
            &self.runtime,
            &invocation,
            self.config_dir.dir(),
            &self.masks,
        )?;

        let work = async {
            if let Some(input) = stdin_bytes {
                pipes
                    .stdin
                    .write_all(input.as_bytes())
                    .await
                    .map_err(|error| BridgeSinkError::Io(error.to_string()))?;
            }
            drop(pipes.stdin);

            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            let (out_res, err_res) = tokio::join!(
                pipes.stdout.read_to_end(&mut stdout_buf),
                pipes.stderr.read_to_end(&mut stderr_buf),
            );
            out_res.map_err(|error| BridgeSinkError::Io(error.to_string()))?;
            err_res.map_err(|error| BridgeSinkError::Io(error.to_string()))?;

            let ended = process
                .ended()
                .await
                .map_err(|error| BridgeSinkError::Io(error.to_string()))?;
            let stdout = String::from_utf8_lossy(&stdout_buf).into_owned();
            let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();
            Ok::<_, BridgeSinkError>((ended, stdout, stderr))
        };

        let result = tokio::select! {
            res = work => res,
            () = self.clock.sleep(timeout) => {
                process.kill_group().await;
                Err(BridgeSinkError::TimedOut(timeout))
            }
        };

        let elapsed = self.clock.now().saturating_duration_since(started_at);
        self.record_container_time(elapsed).await;

        let (ended, stdout, stderr) = result?;
        match ended {
            goodfetch_engine::plugin_host::process::Ended::Exited(Some(0)) => Ok(stdout),
            goodfetch_engine::plugin_host::process::Ended::Exited(code) => {
                let failure = launcher::translate_run_exit_code(
                    self.runtime.kind,
                    self.image.as_str(),
                    code,
                    &stderr,
                    &self.masks,
                );
                let _ = failure.into_call_error(&self.name);
                Err(BridgeSinkError::Runtime(failure))
            }
            other => {
                let status = exit_status_from_ended(other);
                let failure = translate_run_exit(
                    self.runtime.kind,
                    self.image.as_str(),
                    status,
                    &stderr,
                    &self.masks,
                );
                let _ = failure.into_call_error(&self.name);
                Err(BridgeSinkError::Runtime(failure))
            }
        }
    }

    /// Charges Bridge Sink container elapsed time to `plugin_units`
    /// (`qty:<sink>:container_ms`, ADR 0033; issue 1134).
    async fn record_container_time(&self, elapsed: Duration) {
        let Some(accounts) = &self.accounts else {
            return;
        };
        let millis = u64::try_from(elapsed.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let delta = i64::try_from(millis).unwrap_or(i64::MAX);
        let _ = accounts
            .charging
            .record_plugin_spend_counts(vec![Counted {
                usage_kind: PLUGIN_UNITS.to_owned(),
                currency: None,
                delta,
                part: Some(format!("qty:{}:container_ms", self.name)),
            }])
            .await;
    }

    async fn probe_async(&self, run: &RunCopy) -> Result<Probe, BridgeSinkError> {
        let config_mount = ReadOnlyMount {
            source: self.config_dir.config_path().to_path_buf(),
            destination: CONTAINER_CONFIG_PATH.to_owned(),
        };
        match self.protocol {
            BridgeProtocol::Airbyte => {
                let stdout = self
                    .run_container(
                        vec![config_mount],
                        vec![
                            "check".to_owned(),
                            "--config".to_owned(),
                            CONTAINER_CONFIG_PATH.to_owned(),
                        ],
                        None,
                        self.write_timeout,
                    )
                    .await?;
                match parse_airbyte_check(&stdout) {
                    AirbyteCheckOutcome::Succeeded => Ok(Probe {
                        class: GuaranteeClass::Keyed,
                        delivered: BTreeMap::new(),
                    }),
                    AirbyteCheckOutcome::Failed(message) => Err(BridgeSinkError::Protocol(message)),
                    AirbyteCheckOutcome::MissingStatus => Err(BridgeSinkError::Protocol(
                        "Airbyte destination `check` returned no CONNECTION_STATUS".to_owned(),
                    )),
                }
            }
            BridgeProtocol::Singer => {
                let probe_input = encode_singer_probe(&run.run_id, run.run_epoch);
                let stdout = self
                    .run_container(
                        vec![config_mount],
                        vec!["--config".to_owned(), CONTAINER_CONFIG_PATH.to_owned()],
                        Some(probe_input),
                        self.write_timeout,
                    )
                    .await?;
                let class = if singer_state_confirmed(&stdout, None) {
                    GuaranteeClass::Keyed
                } else {
                    GuaranteeClass::AtLeastOnce
                };
                Ok(Probe {
                    class,
                    delivered: BTreeMap::new(),
                })
            }
        }
    }

    async fn write_async(
        &self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, BridgeSinkError> {
        let config_mount = ReadOnlyMount {
            source: self.config_dir.config_path().to_path_buf(),
            destination: CONTAINER_CONFIG_PATH.to_owned(),
        };
        match self.protocol {
            BridgeProtocol::Airbyte => {
                let catalog = airbyte_catalog(&batch.dataset, self.mode, self.key.as_deref());
                let catalog_path = self
                    .config_dir
                    .write_catalog(&catalog.to_string())
                    .map_err(BridgeSinkError::Io)?;
                let catalog_mount = ReadOnlyMount {
                    source: catalog_path,
                    destination: CONTAINER_CATALOG_PATH.to_owned(),
                };
                let input = encode_airbyte_batch(batch);
                let stdout = self
                    .run_container(
                        vec![config_mount, catalog_mount],
                        vec![
                            "write".to_owned(),
                            "--config".to_owned(),
                            CONTAINER_CONFIG_PATH.to_owned(),
                            "--catalog".to_owned(),
                            CONTAINER_CATALOG_PATH.to_owned(),
                        ],
                        Some(input),
                        timeout,
                    )
                    .await?;
                match parse_airbyte_write(&stdout) {
                    AirbyteWriteOutcome::StateConfirmed => Ok(Written::Delivered),
                    AirbyteWriteOutcome::ErrorTrace(message) => {
                        Err(BridgeSinkError::Protocol(message))
                    }
                    AirbyteWriteOutcome::MissingState => Err(BridgeSinkError::Protocol(
                        "Airbyte destination `write` exited without confirming STATE".to_owned(),
                    )),
                }
            }
            BridgeProtocol::Singer => {
                let input = encode_singer_batch(batch, self.key.as_deref());
                let stdout = self
                    .run_container(
                        vec![config_mount],
                        vec!["--config".to_owned(), CONTAINER_CONFIG_PATH.to_owned()],
                        Some(input),
                        timeout,
                    )
                    .await?;
                let last_delivery_id = batch
                    .records
                    .last()
                    .map(|record| record.delivery_id.as_str());
                if singer_state_confirmed(&stdout, last_delivery_id)
                    || singer_state_confirmed(&stdout, None)
                {
                    Ok(Written::Delivered)
                } else {
                    Err(BridgeSinkError::Protocol(
                        "Singer target exited without confirming STATE".to_owned(),
                    ))
                }
            }
        }
    }
}

impl Primitives for BridgeSink {
    type Error = BridgeSinkError;

    fn probe(&mut self, run: &RunCopy) -> Result<Probe, Self::Error> {
        let handle =
            tokio::runtime::Handle::try_current().map_err(|_| BridgeSinkError::NoRuntime)?;
        handle.block_on(self.probe_async(run))
    }

    fn write(&mut self, batch: &Batch) -> Result<Written, Self::Error> {
        self.write_with_timeout(batch, self.write_timeout)
    }

    fn write_with_timeout(
        &mut self,
        batch: &Batch,
        timeout: Duration,
    ) -> Result<Written, Self::Error> {
        let handle =
            tokio::runtime::Handle::try_current().map_err(|_| BridgeSinkError::NoRuntime)?;
        handle.block_on(self.write_async(batch, timeout))
    }

    fn finish(&mut self, _run: &RunCopy) -> Result<Written, Self::Error> {
        Ok(Written::Delivered)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        match error {
            BridgeSinkError::Runtime(failure @ RuntimeFailure::RootfulRuntime { .. }) => {
                Failure::new(FailureKind::Permanent, failure.to_string())
            }
            BridgeSinkError::Runtime(failure) => {
                Failure::new(FailureKind::Transient, failure.to_string())
            }
            BridgeSinkError::TimedOut(timeout) => Failure::new(
                FailureKind::Transient,
                format!("timed out after {timeout:?}"),
            ),
            BridgeSinkError::Protocol(message) | BridgeSinkError::Io(message) => {
                Failure::new(FailureKind::Transient, message)
            }
            BridgeSinkError::NoRuntime => Failure::new(
                FailureKind::Permanent,
                "Bridge Sink requires an active Tokio runtime",
            ),
        }
    }
}

/// Helper to read `egress.offline` from resolved settings.
#[must_use]
pub fn is_offline(resolved: &Resolved) -> bool {
    resolved.value(&EGRESS_OFFLINE).as_bool().unwrap_or(false)
}

#[cfg(unix)]
fn exit_status_from_ended(
    ended: goodfetch_engine::plugin_host::process::Ended,
) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt as _;
    let code = match ended {
        goodfetch_engine::plugin_host::process::Ended::Exited(Some(code)) => code,
        _ => 1,
    };
    std::process::ExitStatus::from_raw((code & 0xff) << 8)
}

#[cfg(windows)]
fn exit_status_from_ended(
    ended: goodfetch_engine::plugin_host::process::Ended,
) -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt as _;
    let code = match ended {
        goodfetch_engine::plugin_host::process::Ended::Exited(Some(code)) => {
            u32::try_from(code).unwrap_or(1)
        }
        _ => 1,
    };
    std::process::ExitStatus::from_raw(code)
}
