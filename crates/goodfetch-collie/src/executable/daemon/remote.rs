//! The remote Daemon a command's call reaches (`crate::executable::engine_choice`)
//! in place of its major's: delegates `GOODFETCH_URL`, `GOODFETCH_TOKEN`, and
//! `SSL_CERT_FILE` resolution to [`crate::discovery::ValidatedRemote`] (ADRs
//! 0049 and 0083).

use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::jsonrpc::ErrorObject;

use super::{DaemonTarget, Machine, Reach};
use crate::discovery::{RemoteValidationError, ValidatedRemote};

/// Adapts a validated remote Daemon descriptor to the CLI/MCP [`DaemonTarget`]
/// for newline-delimited JSON-RPC over plain TCP or TLS (ADR 0049).
pub(super) fn daemon_target_of(
    remote: &ValidatedRemote,
) -> Result<DaemonTarget, RemoteValidationError> {
    if remote.exposed.tls {
        return Ok(DaemonTarget::Tls {
            host: remote.exposed.host.clone(),
            port: remote.exposed.port,
            label: remote.url.clone(),
            ca_file: remote.exposed.ca_file.clone(),
            loopback_localhost_fallback: false,
        });
    }
    let addr = remote.plain_tcp_addr()?;
    Ok(DaemonTarget::Plain(DaemonEndpoint::Tcp(addr)))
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
        let Some(remote) = ValidatedRemote::from_environment(self.environment)
            .map_err(|err| err.into_cli_error(self.identity))?
        else {
            return Ok(None);
        };
        let target = daemon_target_of(&remote).map_err(|err| err.into_cli_error(self.identity))?;
        Ok(Some(Reach {
            target,
            token: remote.token,
            service: false,
            remote: true,
        }))
    }
}
