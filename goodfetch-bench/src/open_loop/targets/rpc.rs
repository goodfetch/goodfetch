//! Line-delimited JSON-RPC for the open-loop targets. The caller owns the
//! reader and writer tasks. Backpressure on outgoing lines must leave the
//! reader free to deliver replies to earlier calls.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use super::MAX_IN_FLIGHT;
use crate::open_loop::generator::inspect_json_rpc_reply;
use crate::schema::MicroError;

/// Lock-free actor-backed JSON-RPC line client correlating concurrent calls by
/// request ID with zero mutexes held across `.await`.
#[derive(Clone)]
pub(super) struct JsonRpcClient {
    cmd_tx: mpsc::Sender<RpcCommand>,
    brick: String,
}

enum RpcCommand {
    Call {
        id: u64,
        line: String,
        reply: oneshot::Sender<String>,
    },
    Notify {
        line: String,
    },
}

impl JsonRpcClient {
    pub(super) fn spawn<R, W>(
        reader: R,
        mut writer: W,
        brick: &str,
        tasks: &mut JoinSet<()>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<RpcCommand>(MAX_IN_FLIGHT);
        let (write_tx, mut write_rx) = mpsc::channel::<String>(MAX_IN_FLIGHT);

        tasks.spawn(async move {
            while let Some(mut line) = write_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
            // Tells the reader below that no pending call can be answered,
            // before a shutdown that may wait on the same failed transport.
            drop(write_rx);
            let _ = writer.shutdown().await;
        });

        tasks.spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let mut pending: BTreeMap<u64, oneshot::Sender<String>> = BTreeMap::new();
            loop {
                // Room for the line comes before its command, so a full writer
                // holds commands back and never the replies.
                let next_command = async {
                    let room = write_tx.reserve().await.ok()?;
                    Some((room, cmd_rx.recv().await?))
                };
                tokio::select! {
                    () = write_tx.closed() => break,
                    command = next_command => match command {
                        Some((room, RpcCommand::Call { id, line, reply })) => {
                            pending.insert(id, reply);
                            room.send(line);
                        }
                        Some((room, RpcCommand::Notify { line })) => room.send(line),
                        None => break,
                    },
                    next = lines.next_line() => match next {
                        Ok(Some(line)) => {
                            if let Ok(parsed) = serde_json::from_str::<Value>(&line) {
                                let maybe_id = parsed.get("id").and_then(|v| {
                                    v.as_u64()
                                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                                });
                                if let Some(id) = maybe_id
                                    && let Some(tx) = pending.remove(&id)
                                {
                                    let _ = tx.send(line);
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    },
                }
            }
            drop(write_tx);
        });

        Self {
            cmd_tx,
            brick: brick.to_owned(),
        }
    }

    /// Correlates a reply with the unique ID in the caller's request line.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not retract a queued request. Its reply is discarded.
    pub(super) async fn call_raw(&self, id: u64, line: String) -> Result<String, MicroError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RpcCommand::Call {
                id,
                line,
                reply: tx,
            })
            .await
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: format!("JSON-RPC driver closed before request {id}"),
            })?;
        rx.await.map_err(|_| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC peer closed before reply {id}"),
        })
    }

    /// Checks the reply to a handshake or control request.
    ///
    /// # Cancel safety
    ///
    /// As for [`Self::call_raw`], a queued request can still run.
    pub(super) async fn call_verified_raw(
        &self,
        id: u64,
        line: String,
    ) -> Result<Value, MicroError> {
        let raw = self.call_raw(id, line).await?;
        inspect_json_rpc_reply(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC handshake/control call {id} failed: {err}"),
        })
    }

    /// Encodes a method call and checks the reply.
    ///
    /// # Cancel safety
    ///
    /// As for [`Self::call_raw`], a queued request can still run.
    pub(super) async fn call_method(
        &self,
        id: u64,
        method: &str,
        params: &Value,
    ) -> Result<Value, MicroError> {
        let line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        let raw = self.call_raw(id, line).await?;
        inspect_json_rpc_reply(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC `{method}` failed: {err}"),
        })
    }

    /// Queues a notification without waiting for a reply.
    ///
    /// # Cancel safety
    ///
    /// Cancelling a pending send leaves the notification unsent.
    pub(super) async fn notify(&self, line: String) -> Result<(), MicroError> {
        self.cmd_tx
            .send(RpcCommand::Notify { line })
            .await
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: "JSON-RPC driver closed before notification".to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    // MCP 2025-03-26 uses an empty result for ping. A client can send
    // notifications/roots/list_changed repeatedly without awaiting a reply.
    const PING: &str = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
    const PONG: &str = r#"{"jsonrpc":"2.0","id":7,"result":{}}"#;
    const ROOTS_CHANGED: &str = r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#;

    #[test]
    fn rpc_call_fails_once_its_line_cannot_be_written_though_the_reader_stays_open() {
        goodfetch_test_support::runtime().block_on(async {
            let (reader, _open) = tokio::io::duplex(64);
            let (writer, closed) = tokio::io::duplex(1);
            drop(closed);
            let mut tasks = JoinSet::new();
            let client = JsonRpcClient::spawn(reader, writer, "test", &mut tasks);

            tokio::time::timeout(Duration::from_secs(1), async {
                let reply = client.call_raw(7, PING.to_owned()).await;
                assert!(
                    matches!(reply, Err(MicroError::WorkerFailed { .. })),
                    "{reply:?}"
                );
                tasks.join_all().await;
            })
            .await
            .expect("a failed write ends the call and driver without a reader EOF");
        });
    }

    #[test]
    fn rpc_replies_are_read_while_the_writer_and_its_queues_are_full() {
        goodfetch_test_support::runtime().block_on(async {
            let (reader, mut answers) = tokio::io::duplex(64);
            let (writer, requests) = tokio::io::duplex(1);
            let mut requests = BufReader::new(requests).lines();
            let mut tasks = JoinSet::new();
            let client = JsonRpcClient::spawn(reader, writer, "test", &mut tasks);

            tokio::time::timeout(Duration::from_secs(1), async {
                let mut call = std::pin::pin!(client.call_raw(7, PING.to_owned()));
                tokio::select! {
                    biased;
                    early = &mut call => panic!("nothing has answered yet: {early:?}"),
                    () = async {
                        // Consume the entire request, then stop reading. One notification
                        // stalls in the one-byte pipe, leaving both queues to fill.
                        assert_eq!(requests.next_line().await.unwrap().as_deref(), Some(PING));
                        for _ in 0..1 + MAX_IN_FLIGHT + MAX_IN_FLIGHT {
                            client.notify(ROOTS_CHANGED.to_owned()).await.unwrap();
                        }
                    } => {}
                }

                // The next notification must stay pending through the ping reply.
                let mut blocked = std::pin::pin!(client.notify(ROOTS_CHANGED.to_owned()));
                tokio::select! {
                    biased;
                    early = &mut blocked => panic!("full queues must block the sender: {early:?}"),
                    reply = async {
                        answers.write_all(format!("{PONG}\n").as_bytes()).await.unwrap();
                        call.await
                    } => assert_eq!(reply.unwrap(), PONG),
                }
                drop(answers);
                assert!(matches!(
                    blocked.await,
                    Err(MicroError::WorkerFailed { .. })
                ));
                drop(requests);
                tasks.join_all().await;
            })
            .await
            .expect("saturated queues must not block replies or peer shutdown");
        });
    }
}
