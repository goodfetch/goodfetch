//! Shared Rust Engine discovery, deployment-variable resolution, project
//! `goodfetch.toml` and `timeout.connect` validation, and ADR 0098 Daemon
//! refusal and handover policy across the linked Rust SDK, CLI, and MCP server
//! (ADRs 0024, 0038, 0049, 0080, 0083, and 0098).
//!
//! Surface differences are parameterized explicitly rather than duplicated:
//! - Auto-start policy: the linked Rust SDK never auto-starts a Daemon
//!   ([`AutoStartPolicy::Forbidden`]), whereas CLI and MCP may auto-start the
//!   major's pick when requested ([`AutoStartPolicy::StartIfMissing`]).
//! - Refusal `fix` formatting: linked SDK programs format with
//!   [`RefusalSurface::Linked`] and installed executables (CLI and MCP) format
//!   with [`RefusalSurface::Executable`].
//! - Remote Daemon non-fallback: a configured remote Daemon (`GOODFETCH_URL` or
//!   explicit `RemoteDaemon`) never auto-starts, never waits for handover, and
//!   never falls back to a local engine.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
#[cfg(feature = "executable")]
use std::net::{IpAddr, SocketAddr};
#[cfg(any(feature = "executable", test))]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_collie_client::transport::{Endpoint, ExposedDaemon};
use goodfetch_collie_client::{ConnectTimeout, Error, ErrorCode};
use goodfetch_engine::Channel;
#[cfg(feature = "executable")]
use goodfetch_engine::Identity;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::files::DaemonFiles;
use goodfetch_engine::daemon::{RefusedClient, RefusedExecutable, refusal_fix};
use goodfetch_engine::home::Home;
#[cfg(feature = "executable")]
use goodfetch_engine::settings::{Resolved, get_or_default};
use goodfetch_engine::settings::{
    SettingsError, deployment_variable, find_project, nested, project_settings,
};
#[cfg(feature = "executable")]
use goodfetch_engine::settings_error::local_settings_error;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::checkpoint::{FORMAT_VERSION_UNSUPPORTED, FormatVersionUnsupportedDetails};
#[cfg(any(feature = "executable", test))]
use goodfetch_protocol::connection::{NOT_IN_PRODUCT, PROTOCOL_VERSION_UNSUPPORTED};
use goodfetch_protocol::connection::{
    NotInProductDetails, ProductVersion, ProtocolVersionUnsupportedDetails,
};
#[cfg(feature = "executable")]
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::daemon::{DaemonRuntimeFile, DaemonToken};
use goodfetch_protocol::formats::Compatibility;
#[cfg(any(feature = "executable", test))]
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::settings::{
    ProjectSettings, SettingInvalidDetails, SettingsLayer, TIMEOUT_CONNECT, TOKEN_VARIABLE,
    URL_VARIABLE,
};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

#[cfg(feature = "executable")]
use crate::executable::DaemonTarget;

/// How often a Client whose local Daemon handed over polls for the replacement
/// major's pick (ADR 0098).
pub(crate) const HANDOVER_POLL: Duration = Duration::from_millis(50);

/// How many times a read of a Daemon state file retries across Windows' brief
/// atomic-replace/unlink sharing window (`ERROR_ACCESS_DENIED` = 5,
/// `ERROR_SHARING_VIOLATION` = 32), and how long each retry waits.
pub(crate) const TRANSIENT_READ_RETRIES: usize = 20;
const TRANSIENT_READ_DELAY: Duration = Duration::from_millis(10);

/// Windows `ERROR_ACCESS_DENIED` (returned when opening a file in pending-delete
/// or undergoing atomic replacement).
#[cfg(any(windows, test))]
pub(crate) const ERROR_ACCESS_DENIED: i32 = 5;

/// Windows `ERROR_SHARING_VIOLATION` (returned when another handle briefly holds
/// an incompatible share mode on the file being replaced).
#[cfg(any(windows, test))]
pub(crate) const ERROR_SHARING_VIOLATION: i32 = 32;

/// Whether a Rust surface may auto-start the major's Daemon pick when no local
/// Daemon runs (ADR 0098).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoStartPolicy {
    /// Linked Rust SDK: never auto-starts a Daemon.
    Forbidden,
    /// Executable surface (`Auto` without lasting lifetime): connects only to
    /// an already-running Daemon.
    #[cfg(any(feature = "executable", test))]
    ExistingOnly,
    /// Executable surface (`--daemon` or CLI `Lifetime::Lasting` under `Auto`):
    /// starts the major's pick (or connects to the socket-activated service)
    /// when none runs.
    #[cfg(any(feature = "executable", test))]
    StartIfMissing,
}

/// Parameterized Daemon discovery policy shared by SDK, CLI, and MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveryPolicy {
    /// Whether discovery may auto-start the major's Daemon when none runs.
    pub(crate) auto_start: AutoStartPolicy,
    /// Whether `GOODFETCH_URL` / `GOODFETCH_TOKEN` take precedence over local
    /// Daemon lookup (`false` for explicit SDK `Daemon` or `daemon` subcommands).
    pub(crate) check_remote_env: bool,
}

/// The Daemon located by [`discover_with_policy`].
#[derive(Debug)]
pub(crate) enum DiscoveredDaemon<L> {
    /// A configured remote Daemon (`GOODFETCH_URL`), which never auto-starts,
    /// hands over, or falls back locally.
    Remote(ValidatedRemote),
    /// A local Daemon on this machine.
    Local(L),
}

/// Extra PEM CA bundle named by `SSL_CERT_FILE` in `environment`, if set.
pub(crate) fn ca_file_of(environment: &BTreeMap<OsString, OsString>) -> Option<PathBuf> {
    deployment_variable(environment, "SSL_CERT_FILE").map(PathBuf::from)
}

/// A validated remote Daemon descriptor built once on top of
/// [`ExposedDaemon::parse_remote_url`], adaptable to the SDK's [`Endpoint`] and
/// the CLI/MCP [`DaemonTarget`].
#[derive(Clone)]
pub(crate) struct ValidatedRemote {
    pub(crate) url: String,
    pub(crate) source: &'static str,
    pub(crate) exposed: ExposedDaemon,
    pub(crate) token: DaemonToken,
}

impl std::fmt::Debug for ValidatedRemote {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidatedRemote")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Why resolving a remote Daemon descriptor from `GOODFETCH_URL` /
/// `GOODFETCH_TOKEN` or an explicit `RemoteDaemon` failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteValidationError {
    /// The URL is neither a valid `wss://` address nor a loopback `ws://`
    /// address with a port.
    InvalidUrl {
        source: &'static str,
        url: String,
        why: &'static str,
        shown: bool,
    },
    /// `GOODFETCH_URL` was set without a non-empty `GOODFETCH_TOKEN`.
    MissingToken,
    /// Plain `ws://` host could not be parsed as an IP address for raw TCP.
    #[cfg(feature = "executable")]
    InvalidPlainHost { url: String },
}

impl RemoteValidationError {
    /// Converts this validation error into the SDK's `setting_invalid`
    /// [`Error`].
    pub(crate) fn into_sdk_error(self) -> Error {
        match self {
            Self::InvalidUrl {
                source,
                url,
                why,
                shown,
            } => {
                let what = if shown {
                    format!("{url} {why}")
                } else {
                    why.to_owned()
                };
                Error::setting_invalid(
                    format!("{source} {what}"),
                    &SettingInvalidDetails {
                        key: source.to_owned(),
                        layer: None,
                        reason: what,
                        limit: None,
                        fix: Some(format!(
                            "Give {source} a TLS Daemon's address, wss://<host>[:<port>], or a loopback Daemon's address, ws://<address>:<port> (such as ws://127.0.0.1:7878)."
                        )),
                    },
                )
            }
            Self::MissingToken => Error::setting_invalid(
                format!(
                    "{URL_VARIABLE} names a Daemon, and {TOKEN_VARIABLE} holds no token for it"
                ),
                &SettingInvalidDetails {
                    key: TOKEN_VARIABLE.to_owned(),
                    layer: None,
                    reason: format!("{URL_VARIABLE} names a Daemon, and it holds no token"),
                    limit: None,
                    fix: Some(format!(
                        "Set {TOKEN_VARIABLE} to the token the Daemon {URL_VARIABLE} names takes, or unset {URL_VARIABLE} to use this machine's engine."
                    )),
                },
            ),
            #[cfg(feature = "executable")]
            Self::InvalidPlainHost { url } => Error::setting_invalid(
                format!(
                    "{URL_VARIABLE} {url} has no IP address or `localhost` with a port, such as `ws://127.0.0.1:7878`"
                ),
                &SettingInvalidDetails {
                    key: URL_VARIABLE.to_owned(),
                    layer: None,
                    reason: format!(
                        "`{url}` has no IP address or `localhost` with a port, such as `ws://127.0.0.1:7878`"
                    ),
                    limit: None,
                    fix: None,
                },
            ),
        }
    }

    /// Converts this validation error into the CLI/MCP `setting_invalid`
    /// [`ErrorObject`].
    #[cfg(feature = "executable")]
    pub(crate) fn into_cli_error(self, identity: &Identity) -> ErrorObject {
        let (variable, reason) = match self {
            Self::InvalidUrl {
                source,
                url,
                why,
                shown,
            } => {
                let reason = if shown {
                    format!("`{url}` {why}")
                } else {
                    why.to_owned()
                };
                (source, reason)
            }
            Self::MissingToken => (
                TOKEN_VARIABLE,
                format!(
                    "`{URL_VARIABLE}` names a Daemon, and `{TOKEN_VARIABLE}` holds no token for it: set it to the token that Daemon takes"
                ),
            ),
            Self::InvalidPlainHost { url } => (
                URL_VARIABLE,
                format!(
                    "`{url}` has no IP address or `localhost` with a port, such as `ws://127.0.0.1:7878`"
                ),
            ),
        };
        let error = SettingsError::Invalid {
            key: variable.to_owned(),
            layer: None,
            reason,
        };
        local_settings_error(&error, identity).to_error_object()
    }
}

impl ValidatedRemote {
    /// Parses and validates an explicit remote Daemon URL and token.
    pub(crate) fn from_explicit(
        url: String,
        token: DaemonToken,
        source: &'static str,
        ca_file: Option<PathBuf>,
    ) -> Result<Self, RemoteValidationError> {
        let exposed = ExposedDaemon::parse_remote_url(&url, ca_file).map_err(|error| {
            RemoteValidationError::InvalidUrl {
                source,
                url: url.clone(),
                why: error.why,
                shown: error.shown,
            }
        })?;
        Ok(Self {
            url,
            source,
            exposed,
            token,
        })
    }

    /// Resolves `GOODFETCH_URL`, `GOODFETCH_TOKEN`, and `SSL_CERT_FILE` from
    /// `environment`, returning `Ok(None)` when `GOODFETCH_URL` is unset.
    /// The URL is validated before checking `GOODFETCH_TOKEN` so malformed URLs
    /// fail first across every Rust surface.
    pub(crate) fn from_environment(
        environment: &BTreeMap<OsString, OsString>,
    ) -> Result<Option<Self>, RemoteValidationError> {
        let Some(raw_url) = deployment_variable(environment, URL_VARIABLE) else {
            return Ok(None);
        };
        let url = raw_url.to_string_lossy().into_owned();
        let ca_file = ca_file_of(environment);
        let exposed = ExposedDaemon::parse_remote_url(&url, ca_file).map_err(|error| {
            RemoteValidationError::InvalidUrl {
                source: URL_VARIABLE,
                url: url.clone(),
                why: error.why,
                shown: error.shown,
            }
        })?;
        let Some(token) = deployment_variable(environment, TOKEN_VARIABLE) else {
            return Err(RemoteValidationError::MissingToken);
        };
        Ok(Some(Self {
            url,
            source: URL_VARIABLE,
            exposed,
            token: DaemonToken::new(token.to_string_lossy()),
        }))
    }

    /// Adapts this validated remote descriptor to the SDK's transport
    /// [`Endpoint`].
    pub(crate) fn endpoint(&self) -> Endpoint {
        Endpoint::Exposed(self.exposed.clone())
    }

    /// Adapts this validated remote descriptor to the CLI/MCP [`DaemonTarget`]
    /// for newline-delimited JSON-RPC over plain TCP or TLS (ADR 0049).
    #[cfg(feature = "executable")]
    pub(crate) fn daemon_target(&self) -> Result<DaemonTarget, RemoteValidationError> {
        if self.exposed.tls {
            return Ok(DaemonTarget::Tls {
                host: self.exposed.host.clone(),
                port: self.exposed.port,
                label: self.url.clone(),
                ca_file: self.exposed.ca_file.clone(),
                loopback_localhost_fallback: false,
            });
        }
        let ip: IpAddr =
            self.exposed
                .host
                .parse()
                .map_err(|_| RemoteValidationError::InvalidPlainHost {
                    url: self.url.clone(),
                })?;
        Ok(DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
            ip,
            self.exposed.port,
        ))))
    }
}

/// Runs the shared Daemon discovery decision under `policy`: checks
/// `GOODFETCH_URL` / `GOODFETCH_TOKEN` first when enabled, else checks for a
/// running local Daemon, and invokes `start_local` ONLY under
/// [`AutoStartPolicy::StartIfMissing`].
pub(crate) fn discover_with_policy<L, E>(
    policy: DiscoveryPolicy,
    environment: &BTreeMap<OsString, OsString>,
    map_remote_err: impl FnOnce(RemoteValidationError) -> E,
    find_local: impl FnOnce() -> Result<Option<L>, E>,
    start_local: impl FnOnce() -> Result<L, E>,
) -> Result<Option<DiscoveredDaemon<L>>, E> {
    if policy.check_remote_env
        && let Some(remote) =
            ValidatedRemote::from_environment(environment).map_err(map_remote_err)?
    {
        return Ok(Some(DiscoveredDaemon::Remote(remote)));
    }
    if let Some(local) = find_local()? {
        return Ok(Some(DiscoveredDaemon::Local(local)));
    }
    match policy.auto_start {
        AutoStartPolicy::Forbidden => {
            let _ = start_local;
            Ok(None)
        }
        #[cfg(any(feature = "executable", test))]
        AutoStartPolicy::ExistingOnly => Ok(None),
        #[cfg(any(feature = "executable", test))]
        AutoStartPolicy::StartIfMissing => {
            start_local().map(|local| Some(DiscoveredDaemon::Local(local)))
        }
    }
}

/// Whether `error` is one of Windows' transient file-sharing or pending-delete
/// read errors (`ERROR_ACCESS_DENIED` or `ERROR_SHARING_VIOLATION`).
#[cfg(any(windows, test))]
pub(crate) fn is_transient_windows_read_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

fn is_transient_read_error(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        is_transient_windows_read_error(error)
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Retries `read` up to [`TRANSIENT_READ_RETRIES`] times (sleeping
/// [`TRANSIENT_READ_DELAY`] between tries) when Windows reports a transient
/// atomic-replace/unlink sharing error (`os error 5` or `32`).
#[expect(
    clippy::disallowed_methods,
    reason = "retries synchronous Daemon runtime-file reads with a short sleep outside any async worker (ADR 0060)"
)]
pub(crate) fn read_with_transient_retry<T>(
    mut read: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    read_with_retry_policy(
        &mut read,
        is_transient_read_error,
        TRANSIENT_READ_RETRIES,
        |_| std::thread::sleep(TRANSIENT_READ_DELAY),
    )
}

pub(crate) fn read_with_retry_policy<T>(
    mut read: impl FnMut() -> io::Result<T>,
    is_transient: impl Fn(&io::Error) -> bool,
    max_retries: usize,
    mut on_retry: impl FnMut(usize),
) -> io::Result<T> {
    let mut retries = 0;
    loop {
        match read() {
            Ok(value) => return Ok(value),
            Err(error) if is_transient(&error) && retries < max_retries => {
                retries += 1;
                on_retry(retries);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Reads the running local Daemon's runtime file for `version`'s major in
/// `home`, retrying across transient Windows sharing windows.
pub(crate) fn running_local_daemon(
    home: &Home,
    version: &ProductVersion,
) -> io::Result<Option<DaemonRuntimeFile>> {
    let files = DaemonFiles::of(home, version);
    read_with_transient_retry(|| files.running())
}

/// Formats an unreadable local Daemon runtime file as `daemon_unreachable`.
pub(crate) fn unreadable_runtime_file_error(
    home: &Home,
    version: &ProductVersion,
    error: &io::Error,
) -> Error {
    let file = DaemonFiles::of(home, version).runtime_file();
    Error::daemon_unreachable(
        format!(
            "The Daemon's runtime file {} cannot be read: {error}",
            file.display()
        ),
        format!(
            "Stop the Daemon with `daemon stop`, or remove {} when none runs, then connect again.",
            file.display()
        ),
    )
}

/// A validated `goodfetch.toml` project file read during connection setup
/// (ADR 0083).
#[derive(Debug)]
pub(crate) struct ProjectFile {
    /// Its absolute path.
    pub(crate) file: PathBuf,
    sent: ProjectSettings,
}

impl ProjectFile {
    /// Its path and settings, as `run.start` and `config.explain` carry them.
    pub(crate) fn carried(&self) -> ProjectSettings {
        self.sent.clone()
    }

    /// The `timeout.connect` value it sets, if any.
    pub(crate) fn connect_timeout(&self) -> Option<&Value> {
        nested(&self.sent.settings, TIMEOUT_CONNECT.name)
    }
}

/// The fix of a project file's refusal: what its program can do instead.
const PROJECT_FIX: &str =
    "name another project file with `project`, or read none with `no_project()`";

/// Reads the nearest `goodfetch.toml` upward from `cwd`, failing with
/// `setting_invalid` when `cwd` cannot be read or the file is unreadable or
/// malformed, and `format_version_unsupported` for an unsupported format
/// version (ADR 0083). Returns `Ok(None)` when no `goodfetch.toml` exists.
pub(crate) fn read_project_from_dir(
    cwd: io::Result<PathBuf>,
) -> Result<Option<ProjectFile>, Error> {
    let folder = cwd.map_err(|error| no_working_directory(&error))?;
    let Some(file) = find_project(&folder) else {
        return Ok(None);
    };
    read_project_file(file).map(Some)
}

/// Reads an explicitly named project file, failing if the working directory
/// cannot be read (for relative paths), the file is missing, unreadable,
/// malformed, or of an unsupported format version.
pub(crate) fn read_project_named(file: PathBuf) -> Result<ProjectFile, Error> {
    let absolute = std::path::absolute(&file).map_err(|error| no_working_directory(&error))?;
    read_project_file(absolute)
}

fn read_project_file(file: PathBuf) -> Result<ProjectFile, Error> {
    let path = file.display().to_string();
    match project_settings(&file) {
        Ok(Some(settings)) => Ok(ProjectFile {
            file,
            sent: ProjectSettings { path, settings },
        }),
        Ok(None) => Err(project_missing(&path)),
        Err(error) => Err(project_refused(error, &path)),
    }
}

/// Validates and applies `project`'s `timeout.connect` onto `base` via
/// [`ConnectTimeout::with_project`].
pub(crate) fn resolve_connect_timeout_with_project(
    base: ConnectTimeout,
    project: Option<&ProjectFile>,
) -> Result<ConnectTimeout, Error> {
    base.with_project(project.and_then(ProjectFile::connect_timeout))
}

/// Resolves and strictly validates `timeout.connect` for MCP startup from
/// `goodfetch.toml` upward from `cwd`, falling back to machine `settings` or
/// the 30-second protocol default when no `goodfetch.toml` sets it (ADRs 0080
/// and 0083).
#[cfg(feature = "executable")]
pub(crate) fn resolve_mcp_connect_timeout(
    settings: Option<&Resolved>,
    cwd: io::Result<PathBuf>,
) -> Result<ConnectTimeout, Error> {
    let project = read_project_from_dir(cwd)?;
    let validated =
        resolve_connect_timeout_with_project(ConnectTimeout::default(), project.as_ref())?;
    if project
        .as_ref()
        .and_then(ProjectFile::connect_timeout)
        .is_some()
    {
        return Ok(validated);
    }
    let fallback: Duration = get_or_default(settings, &TIMEOUT_CONNECT);
    if validated.remaining() == Some(fallback) {
        Ok(validated)
    } else {
        Ok(ConnectTimeout::after(fallback))
    }
}

fn no_working_directory(error: &io::Error) -> Error {
    let reason = format!("the working directory cannot be read ({error})");
    let fix = "Name the project file by its absolute path with `project`, or read none with `no_project()`.".to_owned();
    Error::setting_invalid(
        format!("No project file can be found: {reason}."),
        &SettingInvalidDetails {
            key: "project".to_owned(),
            layer: Some(SettingsLayer::ProjectConfiguration),
            reason,
            limit: None,
            fix: Some(fix),
        },
    )
}

fn project_missing(path: &str) -> Error {
    let reason = "the file is not there";
    Error::setting_invalid(
        format!("The project file {path} cannot be read: {reason}."),
        &SettingInvalidDetails {
            key: path.to_owned(),
            layer: Some(SettingsLayer::ProjectConfiguration),
            reason: reason.to_owned(),
            limit: None,
            fix: Some(format!("Create it, or {PROJECT_FIX}.")),
        },
    )
}

fn project_refused(error: SettingsError, path: &str) -> Error {
    let message = error.to_string();
    match error {
        SettingsError::Invalid { reason, layer, .. } => Error::setting_invalid(
            format!("The project file {path} cannot be read: {reason}."),
            &SettingInvalidDetails {
                key: path.to_owned(),
                layer,
                reason,
                limit: None,
                fix: Some(format!("Fix the project file at {path}, or {PROJECT_FIX}.")),
            },
        ),
        SettingsError::Format {
            format,
            found,
            supported,
            compatibility,
            ..
        } => {
            let fix = match compatibility {
                Compatibility::OlderMajor => "Run `upgrade-files`, then try again.".to_owned(),
                Compatibility::Compatible
                | Compatibility::NewerMinor
                | Compatibility::NewerMajor => {
                    format!("Upgrade Goodfetch to a version that reads {format} {found}.")
                }
            };
            Error::of_sdk(
                &FORMAT_VERSION_UNSUPPORTED,
                &format!("The project file {path} cannot be read: {message}"),
                &fix,
                &FormatVersionUnsupportedDetails {
                    format: format.to_owned(),
                    found,
                    supported,
                    fix: fix.clone(),
                },
            )
        }
        other => unreachable!(
            "invariant: project_settings refuses a file only as invalid or of another format, not {other:?}"
        ),
    }
}

/// Classification of a local Daemon's refusal of `hello` by Product or protocol
/// version (ADR 0098).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DaemonRefusalKind {
    /// The idle Daemon refused and is handing over to its major's pick
    /// (`handover: true`).
    Handover,
    /// The Daemon refused and cannot hand over (`handover: false`).
    NonHandover,
}

/// Classifies an SDK [`Error`] as an ADR 0098 Product/version refusal
/// (handover vs non-handover), or `None` for any other error.
pub(crate) fn classify_refusal_error(error: &Error) -> Option<DaemonRefusalKind> {
    let code = error.code();
    let handover = if code == ErrorCode::PROTOCOL_VERSION_UNSUPPORTED {
        error
            .details::<ProtocolVersionUnsupportedDetails>()
            .is_some_and(|details| details.handover)
    } else if code == ErrorCode::NOT_IN_PRODUCT {
        error
            .details::<NotInProductDetails>()
            .is_some_and(|details| details.handover)
    } else {
        return None;
    };
    Some(if handover {
        DaemonRefusalKind::Handover
    } else {
        DaemonRefusalKind::NonHandover
    })
}

/// Classifies a wire [`ErrorObject`] as an ADR 0098 Product/version refusal
/// (handover vs non-handover), or `None` for any other error.
#[cfg(any(feature = "executable", test))]
pub(crate) fn classify_refusal_object(error: &ErrorObject) -> Option<DaemonRefusalKind> {
    let code = error.data.code.as_str();
    if code != NOT_IN_PRODUCT.name && code != PROTOCOL_VERSION_UNSUPPORTED.name {
        return None;
    }
    let handover = error
        .data
        .details
        .get("handover")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(if handover {
        DaemonRefusalKind::Handover
    } else {
        DaemonRefusalKind::NonHandover
    })
}

/// Surface identity controlling ADR 0098 refusal `fix` enrichment.
pub(crate) enum RefusalSurface<'a> {
    /// Linked Rust SDK: instructs installing the executable from crates.io,
    /// then running `daemon restart`.
    Linked {
        product: Product,
        version: &'a ProductVersion,
    },
    /// Installed executable (CLI or MCP): instructs running this executable's
    /// `daemon restart`.
    #[cfg(any(feature = "executable", test))]
    Executable {
        product: Product,
        version: &'a ProductVersion,
        executable: &'a Path,
        channel: Channel,
        would_be_pick: bool,
    },
}

/// Joins a Daemon refusal's own `fix` (`given`) with this surface's ADR 0098
/// `daemon restart` guidance.
pub(crate) fn enrich_refusal_fix(given: &str, surface: RefusalSurface<'_>) -> String {
    let ours = match surface {
        RefusalSurface::Linked { product, version } => refusal_fix(&RefusedClient {
            product,
            version,
            executable: RefusedExecutable::Linked,
            channel: Channel::CratesIo,
            would_be_pick: product == Product::Foxhound,
        }),
        #[cfg(any(feature = "executable", test))]
        RefusalSurface::Executable {
            product,
            version,
            executable,
            channel,
            would_be_pick,
        } => refusal_fix(&RefusedClient {
            product,
            version,
            executable: RefusedExecutable::Path(executable),
            channel,
            would_be_pick,
        }),
    };
    format!("{given} {ours}").trim().to_owned()
}

/// Enriches `error.data.details["fix"]` in place for `surface`.
#[cfg(any(feature = "executable", test))]
pub(crate) fn enrich_refusal_object(error: &mut ErrorObject, surface: RefusalSurface<'_>) {
    let given = error
        .data
        .details
        .get("fix")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fix = enrich_refusal_fix(given, surface);
    error
        .data
        .details
        .insert("fix".to_owned(), Value::from(fix));
}

/// What is left of `timeout` since `started` on `clock`.
///
/// # Errors
///
/// `deadline_exceeded` naming `timeout.connect` when nothing is left.
pub(crate) fn rest(
    timeout: ConnectTimeout,
    clock: Clock,
    started: Instant,
) -> Result<ConnectTimeout, Error> {
    timeout.rest(clock.now().duration_since(started))
}

/// Waits within `timeout` (measured from `started` on `clock`) for a local
/// replacement Daemon of `version`'s major to publish its runtime file in
/// `home` after an idle Daemon (`handed_over`) refused with `handover: true`
/// (ADR 0098).
///
/// # Errors
///
/// `deadline_exceeded` naming `timeout.connect` when none serves in time, and
/// `daemon_unreachable` when the runtime file cannot be read.
pub(crate) async fn wait_for_handover_pick(
    home: &Home,
    version: &ProductVersion,
    handed_over: Option<u32>,
    started: Instant,
    timeout: ConnectTimeout,
    clock: Clock,
    handle: &Handle,
) -> Result<DaemonRuntimeFile, Error> {
    let tasks = TaskTracker::new();
    loop {
        let read = tasks.spawn_blocking_on(
            {
                let home = home.clone();
                let version = version.clone();
                move || {
                    running_local_daemon(&home, &version)
                        .map_err(|error| unreadable_runtime_file_error(&home, &version, &error))
                }
            },
            handle,
        );
        let pick = read
            .await
            .unwrap_or_else(|_| Err(Error::closed()))?
            .filter(|pick| handed_over.is_none_or(|old| pick.pid != old));
        if let Some(pick) = pick {
            return Ok(pick);
        }
        let remaining = match rest(timeout, clock, started) {
            Ok(left) => left,
            Err(exceeded) => {
                let fix = format!(
                    "Raise `connect`'s timeout, or find why the Daemon did not start in its log in {}.",
                    home.logs().display()
                );
                let awaited = "the Daemon an idle one handed over to served";
                return Err(timeout.exceeded_awaiting(awaited, fix).unwrap_or(exceeded));
            }
        };
        let sleep_for = remaining
            .remaining()
            .map_or(HANDOVER_POLL, |left| HANDOVER_POLL.min(left));
        // The timer is the connection's runtime's, so the wait runs on any
        // executor (ADR 0081).
        let poll = {
            let _entered = handle.enter();
            tokio::time::sleep(sleep_for)
        };
        poll.await;
    }
}

#[cfg(test)]
mod tests;
