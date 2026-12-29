//! Machine-local group redirect server for Attached engines on a Group
//! member's host and periodic heartbeat renewal of the *group redirect* row
//! in `usage-ledger.sqlite` (ADRs 0041, 0055 and 0060).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use data_encoding::HEXLOWER;
use goodfetch_protocol::group::{
    GROUP_REDIRECT_FORMAT_VERSION, GroupRedirectRow, RedirectAction, RedirectReply, RedirectRequest,
};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::Semaphore;

use super::{MAX_REDIRECT_CONNECTIONS, MAX_REDIRECT_REQUEST_BYTES, REDIRECT_TOKEN_FILE};
use crate::durable;
use crate::endpoint::same_token;
use crate::group::peering::Peering;
use crate::tasks::TaskOwner;

/// Active local redirect endpoint resources started for a Group member.
#[expect(
    clippy::disallowed_types,
    reason = "holds the loopback TcpListener for the machine-local group redirect server (ADR 0060)"
)]
pub(in crate::group::peering) struct LocalRedirect {
    listener: tokio::net::TcpListener,
    token: SecretString,
    row: GroupRedirectRow,
}

/// Binds the Group member's local redirect endpoint on `127.0.0.1:0`, writes
/// its `0600` bearer token file, and writes the initial *group redirect* row
/// into `usage-ledger.sqlite`.
pub(in crate::group::peering) async fn start_local_redirect(
    peering: &Peering,
) -> Option<LocalRedirect> {
    peering.start_local_redirect_server().await
}

impl Peering {
    #[expect(
        clippy::disallowed_types,
        reason = "binds 127.0.0.1:0 for the machine-local group redirect server (ADR 0060)"
    )]
    async fn start_local_redirect_server(&self) -> Option<LocalRedirect> {
        let Some(ledger) = self.services.ledger().cloned() else {
            tracing::warn!("group redirect server skipped: usage ledger unavailable");
            return None;
        };
        let Some(home) = self.services.home().cloned() else {
            tracing::warn!("group redirect server skipped: home directory unavailable");
            return None;
        };
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "failed to bind group redirect listener");
                return None;
            }
        };
        let endpoint = match listener.local_addr() {
            Ok(address) => address.to_string(),
            Err(error) => {
                tracing::warn!(%error, "failed to read group redirect listener address");
                return None;
            }
        };
        let mut raw = [0_u8; 32];
        if let Err(error) = getrandom::fill(&mut raw) {
            tracing::warn!(%error, "failed to generate group redirect bearer token");
            return None;
        }
        let token = SecretString::from(HEXLOWER.encode(&raw));
        let token_path: PathBuf = home
            .per_major(&self.identity.product_version)
            .join(REDIRECT_TOKEN_FILE);
        let write_path = token_path.clone();
        let write_token = token.clone();
        let write_result = self
            .run_blocking(move || {
                if let Some(parent) = write_path.parent() {
                    durable::create_folder(parent)?;
                }
                write_token_file(&write_path, write_token.expose_secret())
            })
            .await;
        if let Err(error) = write_result {
            tracing::warn!(%error, path = %token_path.display(), "failed to write group redirect token file");
            return None;
        }
        let now = self.clock.timestamp();
        let heartbeat_ttl_ms =
            u64::try_from(self.waits().peer_redirect_heartbeat_ttl.as_millis()).unwrap_or(u64::MAX);
        let row = GroupRedirectRow {
            format_version: GROUP_REDIRECT_FORMAT_VERSION,
            product: self.identity.product,
            product_major: self.identity.product_version.line().to_string(),
            member_name: self.name.clone(),
            endpoint,
            token_file: token_path.to_string_lossy().into_owned(),
            heartbeat_at: now.to_string(),
            heartbeat_ttl_ms,
        };
        let write_row = row.clone();
        let written = self
            .run_blocking(move || ledger.write_group_redirect(&write_row, now))
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "failed to write initial group redirect row");
            return None;
        }
        Some(LocalRedirect {
            listener,
            token,
            row,
        })
    }

    async fn run_redirect_heartbeat(self: Arc<Self>, mut row: GroupRedirectRow, owner: TaskOwner) {
        let min_interval = self.waits().peer_redirect_heartbeat_min;
        let interval = Duration::from_millis(row.heartbeat_ttl_ms / 3).max(min_interval);
        loop {
            tokio::select! {
                () = owner.token().cancelled() => return,
                () = self.clock.sleep(interval) => {}
            }
            let Some(ledger) = self.services.ledger().cloned() else {
                return;
            };
            let now = self.clock.timestamp();
            row.heartbeat_at = now.to_string();
            let next = row.clone();
            if let Err(error) = self
                .run_blocking(move || ledger.write_group_redirect(&next, now))
                .await
            {
                tracing::warn!(
                    member = %self.name,
                    %error,
                    "failed to renew group redirect heartbeat row"
                );
            }
        }
    }

    #[expect(
        clippy::disallowed_types,
        reason = "serves an accepted loopback TcpStream on the machine-local group redirect server (ADR 0060)"
    )]
    async fn handle_redirect_connection(
        self: Arc<Self>,
        expected_token: Arc<SecretString>,
        stream: tokio::net::TcpStream,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half.take(MAX_REDIRECT_REQUEST_BYTES + 1));
        let mut line = String::new();
        let read_timeout = self.waits().peer_redirect_timeout;
        let read = tokio::select! {
            res = reader.read_line(&mut line) => match res {
                Ok(n) => n,
                Err(_) => return,
            },
            () = self.clock.sleep(read_timeout) => return,
        };
        if read == 0 || line.len() as u64 > MAX_REDIRECT_REQUEST_BYTES {
            return;
        }
        let reply = match serde_json::from_str::<RedirectRequest>(&line) {
            Ok(request) => {
                if same_token(request.token.expose(), expected_token.expose_secret()) {
                    match request.action {
                        RedirectAction::Ledger { action } => {
                            match self.execute_redirect_ledger_action(*action).await {
                                Ok(reply) => RedirectReply::Ledger { reply },
                                Err(error) => RedirectReply::Refused {
                                    code: error.code().to_owned(),
                                    message: error.to_string(),
                                },
                            }
                        }
                        RedirectAction::Config => RedirectReply::Config {
                            config: self.local_redirect_config().await,
                        },
                    }
                } else {
                    RedirectReply::Refused {
                        code: "unauthorized".to_owned(),
                        message: "group redirect token mismatch".to_owned(),
                    }
                }
            }
            Err(error) => RedirectReply::Refused {
                code: "invalid_request".to_owned(),
                message: error.to_string(),
            },
        };
        write_redirect_reply(&self.name, &mut write_half, &reply).await;
    }
}

fn write_token_file(path: &std::path::Path, token: &str) -> std::io::Result<()> {
    durable::replace(path, token.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Serves the Group member's local redirect endpoint for Attached engines on
/// its machine and renews the *group redirect* row heartbeat until `owner` stops.
pub(in crate::group::peering) async fn serve_local_redirect(
    peering: Arc<Peering>,
    redirect: LocalRedirect,
    owner: TaskOwner,
) {
    let LocalRedirect {
        listener,
        token,
        row,
    } = redirect;
    let heartbeat_peering = Arc::clone(&peering);
    let heartbeat_owner = owner.part("group redirect heartbeat");
    owner.spawn(renew_redirect_heartbeat(
        heartbeat_peering,
        row,
        heartbeat_owner,
    ));

    let token = Arc::new(token);
    let open = Arc::new(Semaphore::new(MAX_REDIRECT_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            () = owner.token().cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            continue;
        };
        let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
            tracing::debug!("a local group redirect connection past the limit is closed");
            drop(stream);
            continue;
        };
        let stopping = owner.token().clone();
        let peering = Arc::clone(&peering);
        let token = Arc::clone(&token);
        owner.spawn(async move {
            let _permit = permit;
            tokio::select! {
                () = peering.handle_redirect_connection(token, stream) => {}
                () = stopping.cancelled() => {}
            }
        });
    }
    owner.stop().await;
}

async fn renew_redirect_heartbeat(peering: Arc<Peering>, row: GroupRedirectRow, owner: TaskOwner) {
    peering.run_redirect_heartbeat(row, owner).await;
}

pub(super) async fn write_redirect_reply(
    member: &str,
    write_half: &mut (impl tokio::io::AsyncWrite + Unpin),
    reply: &RedirectReply,
) {
    let mut out = match serde_json::to_vec(reply) {
        Ok(out) => out,
        Err(error) => {
            tracing::warn!(member, %error, "failed to serialize group redirect reply");
            return;
        }
    };
    out.push(b'\n');
    if let Err(error) = write_half.write_all(&out).await {
        tracing::warn!(member, %error, "failed to write group redirect reply");
        return;
    }
    if let Err(error) = write_half.flush().await {
        tracing::warn!(member, %error, "failed to flush group redirect reply");
    }
}
