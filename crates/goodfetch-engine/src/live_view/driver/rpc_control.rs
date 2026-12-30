//! RPC control-lock entrypoints on [`LiveView`] for Attended Sessions (ADR 0151).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::live_view::LiveViewTier;
use goodfetch_protocol::page::attended::TakeControlOutcome;
use goodfetch_protocol::page::{PageId, SessionId};
use tokio::sync::{mpsc, oneshot, watch};

use super::super::Admission;
use super::super::control_lock::{ControlLockState, Holder};
use super::feed::Feed;
use super::{
    FEED_COMMAND_CAPACITY, FeedCommand, Kept, LiveView, Showing, Viewers, Watch, permission_denied,
};
use crate::call_error::CallError;

impl LiveView {
    async fn admission_now(&self) -> Admission {
        match &self.0.settings {
            Some(settings) => {
                let machine = settings.snapshot().await;
                Admission::of(machine.resolved().ok())
            }
            None => Admission::of(None),
        }
    }

    /// Takes the Control lock of `session` for an RPC Connection without
    /// requiring an open Live view channel (ADR 0151).
    ///
    /// # Errors
    ///
    /// Returns `closed` if the Session is no longer open.
    pub(crate) async fn take_control(
        &self,
        session: &SessionId,
        connection_id: u64,
        person: String,
        actor: Actor,
        surface: Surface,
    ) -> Result<TakeControlOutcome, CallError> {
        let holder = Holder::rpc(connection_id, person, actor);
        let admission = self.admission_now().await;
        for _ in 0..3 {
            let (reply_tx, reply_rx) = oneshot::channel();
            let command = FeedCommand::RpcTakeControl {
                holder: holder.clone(),
                surface,
                reply: reply_tx,
            };
            if let Some(existing) = self.ensure_feed_for_rpc_take(session, command, &admission)? {
                let (retry_tx, retry_rx) = oneshot::channel();
                if existing
                    .send(FeedCommand::RpcTakeControl {
                        holder: holder.clone(),
                        surface,
                        reply: retry_tx,
                    })
                    .await
                    .is_err()
                {
                    continue;
                }
                if let Ok(result) = retry_rx.await {
                    return result;
                }
            } else if let Ok(result) = reply_rx.await {
                return result;
            }
        }
        Err(CallError::new(
            &goodfetch_protocol::connection::CLOSED,
            format!("the Session `{}` is closed", session.0),
            &serde_json::json!({ "session_id": session }),
        ))
    }

    /// Hands back the Control lock of `session` held by an RPC Connection
    /// (ADR 0151).
    ///
    /// # Errors
    ///
    /// Returns `permission_denied` if this Connection does not hold control.
    pub(crate) async fn hand_back(
        &self,
        session: &SessionId,
        connection_id: u64,
        person: String,
        actor: Actor,
        surface: Surface,
    ) -> Result<(), CallError> {
        let commands = {
            let watches = self.0.watches();
            watches
                .open
                .get(session)
                .map(|watch| watch.commands.clone())
        };
        let Some(commands) = commands else {
            return Err(permission_denied("current control holder"));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if commands
            .send(FeedCommand::RpcHandBack {
                holder: Holder::rpc(connection_id, person, actor),
                surface,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(permission_denied("current control holder"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(permission_denied("current control holder")))
    }

    /// Releases any Control lock held by the disconnected RPC Connection
    /// `connection_id` across all watched Sessions (ADR 0151).
    pub(crate) async fn rpc_connection_closed(&self, connection_id: u64) {
        let senders: Vec<mpsc::Sender<FeedCommand>> = {
            let watches = self.0.watches();
            watches
                .open
                .values()
                .map(|watch| watch.commands.clone())
                .collect()
        };
        for commands in senders {
            let (done_tx, done_rx) = oneshot::channel();
            if commands
                .send(FeedCommand::RpcConnectionClosed {
                    connection_id,
                    done: done_tx,
                })
                .await
                .is_ok()
            {
                let _ = done_rx.await;
            }
        }
    }

    /// Returns `Ok(Some(existing_commands))` if a `Feed` is already running for
    /// `session`, or spawns a headless `Feed` (zero capture while no Live view
    /// viewer is attached) with `initial_command` already queued before the
    /// task's first poll and returns `Ok(None)`.
    fn ensure_feed_for_rpc_take(
        &self,
        session: &SessionId,
        initial_command: FeedCommand,
        admission: &Admission,
    ) -> Result<Option<mpsc::Sender<FeedCommand>>, CallError> {
        let mut watches = self.0.watches();
        if let Some(existing) = watches.open.get(session) {
            return Ok(Some(existing.commands.clone()));
        }
        let Some((found, control_observer, run_trace)) =
            self.0.sessions.iter().find_map(|sessions| {
                let entry = sessions.watch(session)?;
                let observer = sessions.control_observer(session);
                let trace = sessions.run_trace(session);
                Some((entry, observer, trace))
            })
        else {
            return Err(CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the Session `{}` is closed", session.0),
                &serde_json::json!({ "session_id": session }),
            ));
        };
        let mut sources: VecDeque<_> = found
            .sources
            .into_iter()
            .filter(|source| admission.tiers.take(source.tier()))
            .collect();
        let source = sources.pop_front();
        let has_source = source.is_some();
        let tier = source
            .as_ref()
            .map_or(LiveViewTier::Screencast, |s| s.tier());
        let mut tabs = found.tabs;
        let mut pause = found.pause;
        let open: Arc<[PageId]> = tabs.borrow_and_update().as_slice().into();
        let initial_pause = pause.borrow_and_update().clone();
        let (showing, shown) = watch::channel(Showing {
            tier,
            shown: open.last().cloned(),
            tabs: open,
            pause: initial_pause,
            frame: None,
            ended: None,
        });
        let (commands_tx, commands_rx) = mpsc::channel(FEED_COMMAND_CAPACITY);
        let _ = commands_tx.try_send(initial_command);
        let (viewers, watching) = watch::channel(Viewers::new());
        let watch = Watch {
            feed: watches.next_number(),
            has_source,
            viewers: Arc::new(viewers),
            showing: shown,
            pause_responder: found.pause_responder.clone(),
            commands: commands_tx,
        };
        let feed = Feed {
            kept: Kept {
                inner: Arc::clone(&self.0),
                session: session.clone(),
                feed: watch.feed,
            },
            run_id: found.run_id,
            run_trace,
            tabs,
            pause: Some(pause),
            gone: BTreeSet::new(),
            source,
            sources,
            capturing: None,
            fell_behind_restarts: 0,
            frames: 0,
            viewers: watching,
            showing,
            pause_responder: found.pause_responder,
            input_dispatcher: found.input_dispatcher,
            control_observer,
            timings: found.control_timings.unwrap_or(admission.control_timings),
            control_lock: ControlLockState::Free,
            holder_since: None,
            holder_surface: None,
            requester_surface: None,
            waiting_after_release: false,
            input_started: false,
            idle_warning_at: None,
            idle_release_at: None,
            request_timeout_at: None,
            commands: commands_rx,
            mailboxes: BTreeMap::new(),
            holder_input: None,
        };
        watches.insert(session.clone(), watch);
        drop(watches);
        self.0.owner.spawn(feed.run());
        Ok(None)
    }
}
