//! The remote Daemon a command's call reaches (`crate::executable::engine_choice`)
//! in place of its major's: the one `GOODFETCH_URL` names with
//! `GOODFETCH_TOKEN`'s token (ADRs 0049 and 0083), never a flag, so a token
//! never sits in a process list. `GOODFETCH_URL` accepts `wss://<host>[:<port>]`
//! (default port 443) on any host, or plain `ws://` on loopback with an
//! explicit port so the token never crosses the network in the clear.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use goodfetch_engine::run::local_settings_error;
use goodfetch_engine::settings::{SettingsError, deployment_variable};
use goodfetch_engine::transport::{self, Connection};
use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonToken};
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::settings::{TOKEN_VARIABLE, URL_VARIABLE};

use crate::engine_choice::{ca_file_of, parse_remote_url};

use super::{Machine, Reach};

/// How the CLI or MCP server connects to a Daemon: either a plain local/loopback
/// [`DaemonEndpoint`], or a TLS-wrapped newline-delimited JSON-RPC connection
/// (`wss://` or a local TLS foreground Daemon, ADR 0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::executable) enum DaemonTarget {
    Plain(DaemonEndpoint),
    Tls {
        host: String,
        port: u16,
        /// Display label (`wss://...`) shown in diagnostics.
        label: String,
        /// Extra PEM root bundle (`SSL_CERT_FILE` or `daemon.tls.cert_file`).
        ca_file: Option<PathBuf>,
        /// For local loopback `daemon health` probes where the self-signed
        /// certificate names `localhost` rather than `127.0.0.1`.
        loopback_localhost_fallback: bool,
    },
}

impl DaemonTarget {
    /// The underlying plain endpoint when this target is not TLS-wrapped.
    pub(super) fn plain_endpoint(&self) -> Option<&DaemonEndpoint> {
        match self {
            Self::Plain(endpoint) => Some(endpoint),
            Self::Tls { .. } => None,
        }
    }
}

impl fmt::Display for DaemonTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(endpoint) => write!(f, "{endpoint}"),
            Self::Tls { label, .. } => write!(f, "{label}"),
        }
    }
}

/// Opens a newline-delimited JSON-RPC [`Connection`] to `target`.
pub(in crate::executable) async fn connect_target(target: &DaemonTarget) -> io::Result<Connection> {
    match target {
        DaemonTarget::Plain(endpoint) => transport::connect_daemon(endpoint).await,
        DaemonTarget::Tls {
            host,
            port,
            ca_file,
            loopback_localhost_fallback,
            ..
        } => {
            let first = transport::connect_daemon_tls(host, *port, host, ca_file.as_deref()).await;
            if first.is_ok() || !*loopback_localhost_fallback || host == "localhost" {
                return first;
            }
            transport::connect_daemon_tls(host, *port, "localhost", ca_file.as_deref()).await
        }
    }
}

impl Machine<'_> {
    /// The remote Daemon `GOODFETCH_URL` names, with `GOODFETCH_TOKEN`'s
    /// token; `None` when the variable is unset.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a `GOODFETCH_URL` that names neither a `wss://`
    /// Daemon nor a loopback `ws://` Daemon, or a `GOODFETCH_TOKEN` that holds
    /// no token.
    pub(super) fn remote(&self) -> Result<Option<Reach>, ErrorObject> {
        let Some(url) = deployment_variable(self.environment, URL_VARIABLE) else {
            return Ok(None);
        };
        let url_str = url.to_string_lossy();
        let ca_file = ca_file_of(self.environment);
        let target = remote_target(&url_str, ca_file)
            .map_err(|reason| self.invalid(URL_VARIABLE, reason))?;
        let token = deployment_variable(self.environment, TOKEN_VARIABLE).ok_or_else(|| {
            self.invalid(
                TOKEN_VARIABLE,
                format!("`{URL_VARIABLE}` names a Daemon, and `{TOKEN_VARIABLE}` holds no token for it: set it to the token that Daemon takes"),
            )
        })?;
        Ok(Some(Reach {
            target,
            token: DaemonToken::new(token.to_string_lossy()),
            service: false,
            remote: true,
        }))
    }

    /// `setting_invalid` for the deployment variable `variable`, `reason`
    /// saying why.
    fn invalid(&self, variable: &str, reason: String) -> ErrorObject {
        let error = SettingsError::Invalid {
            key: variable.to_owned(),
            layer: None,
            reason,
        };
        local_settings_error(&error, self.identity).to_error_object()
    }
}

/// Parses `url`, a `GOODFETCH_URL`, using the shared remote-URL parser
/// (`crate::engine_choice::parse_remote_url`): `wss://<host>[:<port>]` (default
/// port 443) or loopback `ws://<address>:<port>`. The CLI reaches the Daemon
/// with newline-delimited JSON-RPC, which an Exposed Daemon serves beside
/// WebSocket on the same plain or TLS listener (ADR 0049).
fn remote_target(url: &str, ca_file: Option<PathBuf>) -> Result<DaemonTarget, String> {
    let exposed = parse_remote_url(url, ca_file).map_err(|error| {
        if error.shown {
            format!("`{url}` {}", error.why)
        } else {
            error.why.to_owned()
        }
    })?;
    if exposed.tls {
        return Ok(DaemonTarget::Tls {
            host: exposed.host,
            port: exposed.port,
            label: url.to_owned(),
            ca_file: exposed.ca_file,
            loopback_localhost_fallback: false,
        });
    }
    let ip: IpAddr = exposed.host.parse().map_err(|_| {
        format!(
            "`{url}` has no IP address or `localhost` with a port, such as `ws://127.0.0.1:7878`"
        )
    })?;
    Ok(DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
        ip,
        exposed.port,
    ))))
}
