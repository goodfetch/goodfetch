//! The lease check (ADRs 0003 and 0087): the interface every outgoing
//! browser or network command the engine sends for a work item passes
//! first, so a handler past its lease sends nothing more through the
//! engine. It is Collie's: area 5 builds it into the page, where a page a
//! program opens leaves it empty, and Foxhound fills it with the work
//! item's lease when a handler gets its page. The run epoch and the commit
//! check under it are `run_state`'s.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::lend::{AttachCutReason, AttachEndReason};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::CallError;
use crate::deadline::Enclosing;
use crate::sync::{Mutex, StateOwner};
use crate::wire;

/// Internal JSON-RPC notification sent by the engine to a Browser host to
/// deliver initial remaining lease time, lease renewals, or lease termination
/// for a raw CDP attach (`page.lend()`, ADR 0003).
pub const ATTACH_LEASE_NOTIFICATION: &str = "$/attach_lease";

/// Internal JSON-RPC notification sent by a Browser host back to its engine
/// whenever a raw CDP attach ends or is cut, so the engine records the cut in
/// its Audit log and Run state (ADR 0003).
pub const ATTACH_CUT_NOTIFICATION: &str = "$/attach_cut";

/// Why a lease lets no more commands leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeaseEnded {
    /// It ran out before its attempt ended: `lease_lost`.
    #[error("the work item's lease ran out")]
    Lost,
    /// Its attempt ended and gave it back: `lease_released`.
    #[error("the work item's attempt ended")]
    Released,
}

impl LeaseEnded {
    /// Converts this lease termination into its raw CDP attach cut reason.
    #[must_use]
    pub const fn as_attach_reason(self) -> AttachEndReason {
        match self {
            Self::Lost => AttachEndReason::LeaseLost,
            Self::Released => AttachEndReason::LeaseReleased,
        }
    }
}

/// Live lease updates delivered to whoever serves a raw CDP attach (the local
/// lending relay or a Browser host, ADR 0003).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachLeaseSignal {
    /// The work item's lease is active with `remaining` time from the moment
    /// this update was emitted (both on grant and on each renewal).
    Active {
        /// Remaining lease time handed to the attach server for its monotonic
        /// fail-safe clock.
        remaining: Duration,
    },
    /// The attach must be cut immediately with `reason`.
    Ended(AttachEndReason),
}

/// Durable commit step for a Session pool loan (`LendPhase::Bound`, ADR 0003).
pub type LendCommitFuture =
    Pin<Box<dyn Future<Output = Result<(), crate::run_state::RunStateError>> + Send>>;

/// A Session reservation held for one raw CDP attach (`page.lend()`) bound to
/// a crawl work item's lease (ADR 0003).
///
/// Dropping this value releases the Session reservation once the attach ends;
/// the Session itself stays retired out of any Session pool.
pub struct AttachReservation {
    /// The work item whose lease bounds this attach.
    pub work_item_id: String,
    /// Watch channel delivering initial remaining lease time, every renewal's
    /// remaining lease time, and immediate termination on lease end.
    pub signal: watch::Receiver<AttachLeaseSignal>,
    commit: Mutex<Option<LendCommitFuture>>,
    _guard: Box<dyn Send + Sync>,
}

impl AttachReservation {
    /// Builds an [`AttachReservation`] holding `guard` until dropped.
    fn new(
        work_item_id: String,
        signal: watch::Receiver<AttachLeaseSignal>,
        guard: impl Send + Sync + 'static,
    ) -> Self {
        Self {
            work_item_id,
            signal,
            commit: Mutex::new(None),
            _guard: Box::new(guard),
        }
    }

    /// Builds an [`AttachReservation`] with a durable Session-loan commit step
    /// to run once the lending endpoint is bound (ADR 0003).
    pub fn with_commit(
        work_item_id: String,
        signal: watch::Receiver<AttachLeaseSignal>,
        commit: Option<LendCommitFuture>,
        guard: impl Send + Sync + 'static,
    ) -> Self {
        Self {
            work_item_id,
            signal,
            commit: Mutex::new(commit),
            _guard: Box::new(guard),
        }
    }

    /// Takes the pending durable Session-loan commit step, if any.
    pub fn take_commit(&self) -> Option<LendCommitFuture> {
        self.commit.lock().take()
    }
}

impl Debug for AttachReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttachReservation")
            .field("work_item_id", &self.work_item_id)
            .field("signal", &*self.signal.borrow())
            .finish_non_exhaustive()
    }
}

/// What a command checks before it leaves the engine.
pub trait LeaseCheck: Debug + Send + Sync {
    /// Whether the lease still holds now, on the engine's monotonic clock.
    ///
    /// # Errors
    ///
    /// Why it ended, once it did.
    fn check(&self) -> Result<(), LeaseEnded>;

    /// The error a call raises once its page withheld the command `method`
    /// because the lease ended as `ended`: the Product's own Error code,
    /// since the page that withholds it is Collie's and names none of
    /// Foxhound's (ADR 0087).
    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError;

    /// Holds the lease while its page waits for a navigation gate's permit
    /// for `url`, a wait that counts against no timeout (ADR 0093): the
    /// lease is renewed and the Run's live status names the wait until the
    /// answer is dropped. A lease with nothing to renew answers
    /// [`PermitWait::none`].
    fn permit_wait(&self, url: &str) -> PermitWait {
        let _ = url;
        PermitWait::none()
    }

    /// Holds the lease while its page waits for a navigation gate's permit
    /// for `url` for a known `reason` and optional `setting_key`, naming
    /// both on the in-flight request in the Run's live status (ADRs 0093
    /// and 0102). Defaults to [`Self::permit_wait`].
    fn permit_wait_for(
        &self,
        url: &str,
        reason: &'static str,
        setting_key: Option<&'static str>,
    ) -> PermitWait {
        let _ = (reason, setting_key);
        self.permit_wait(url)
    }

    /// Holds the lease while its page waits in a Human pause, a wait that
    /// counts against no timeout (ADR 0092): the lease is renewed and the
    /// enclosing handler's clock pauses until the answer is dropped. A lease
    /// with nothing to renew answers [`PermitWait::none`].
    fn pause_wait(&self) -> PermitWait {
        PermitWait::none()
    }

    /// Names that a call under this lease is waiting for the Resource
    /// governor's admission for `kind`, without renewing the lease (ADR 0040):
    /// the Run's live progress shows `waiting_for_admission` until dropped,
    /// and if the lease expires during the wait, `handler_lost`'s details name
    /// the governor wait.
    fn admission_wait(&self, kind: WorkKind) -> PermitWait {
        let _ = kind;
        PermitWait::none()
    }

    /// The end of the call that encloses its page's calls, when one does,
    /// such as a crawl handler's under `timeout.handler` (ADR 0080): a page
    /// call still waiting at that end ends with `deadline_exceeded` naming
    /// that call. None by default.
    fn enclosing(&self) -> Option<Enclosing> {
        None
    }

    /// The attempt whose commands these are, which the bodies of the
    /// Effects declared through it count as theirs (ADR 0106's window).
    /// None by default: the Run's commands outside any attempt.
    fn effect_attempt(&self) -> Option<EffectAttempt> {
        None
    }

    /// Formats `attach_ended` for a raw CDP attach (`page.lend()`) whose lease
    /// ended as `ended`, naming the bound work item ID when applicable (ADR 0003).
    fn attach_ended(&self, ended: LeaseEnded) -> Option<CallError> {
        let _ = ended;
        None
    }

    /// Reserves `session_id` for a raw CDP attach (`page.lend()`, ADR 0003):
    /// stops new work items on `session_id`, waits for any other work items
    /// currently on `session_id` (counting against this lease), refuses a
    /// second attach with `session_reserved`, fails with `attach_ended` if the
    /// lease ends first, and returns an [`AttachReservation`] delivering
    /// remaining lease time on grant and renewal plus termination on lease end.
    ///
    /// Outside a crawl handler returns `Ok(None)`.
    fn reserve_session_for_attach(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<AttachReservation>, CallError>> + Send + '_>>
    {
        let _ = session_id;
        Box::pin(async { Ok(None) })
    }

    /// Binds a raw CDP attach (`page.lend()`, ADR 0003) on a non-pooled
    /// Session (such as a page opened via `run.new_page` from an HTTP-tier
    /// handler) to this work item's lease without reserving a Session pool
    /// slot. Fails with `attach_ended` if the lease already ended; outside
    /// a crawl handler returns `Ok(None)`.
    fn bind_attach_lease(&self) -> Result<Option<AttachReservation>, CallError> {
        Ok(None)
    }
}

/// A wait for a navigation gate's permit, under way until dropped.
#[must_use = "the wait ends when this is dropped"]
pub struct PermitWait(Option<Box<dyn Send + Sync>>);

impl PermitWait {
    /// A wait that holds `held` until it ends, which ends the hold once
    /// dropped.
    pub fn holding(held: impl Send + Sync + 'static) -> Self {
        Self(Some(Box::new(held)))
    }

    /// A wait with nothing to hold.
    pub fn none() -> Self {
        Self(None)
    }
}

impl Debug for PermitWait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("PermitWait")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Payload of [`ATTACH_LEASE_NOTIFICATION`] sent from an engine to a Browser
/// host (ADR 0003).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachLeaseNotice {
    /// Initial lease grant sent before `page.lend` runs on the Browser host.
    Grant {
        /// Target page ID.
        page_id: String,
        /// Crawl work item ID whose lease bounds the attach.
        work_item_id: String,
        /// Remaining lease duration in milliseconds.
        remaining_ms: u64,
        /// Engine-assigned monotonic identifier pairing this grant with a
        /// matching [`Self::RevokeGrant`] if `page.lend` fails or is cancelled
        /// before the Browser host consumes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<u64>,
    },
    /// Revokes an unconsumed pending grant for `page_id` after a remote
    /// `page.lend` is cancelled or fails before `take_grant`.
    RevokeGrant {
        /// Target page ID.
        page_id: String,
        /// Optional grant identifier; when set, removes the pending grant only
        /// if its `grant_id` matches so a newer grant is never clobbered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<u64>,
    },
    /// Lease renewal for an active lending endpoint.
    Renew {
        /// Active lending endpoint ID.
        cdp_endpoint_id: String,
        /// Remaining lease duration in milliseconds.
        remaining_ms: u64,
    },
    /// Immediate lease termination for an active lending endpoint.
    Cut {
        /// Active lending endpoint ID.
        cdp_endpoint_id: String,
        /// Lease termination reason (`lease_lost`, `lease_released`, `unconfirmed`).
        end_reason: AttachEndReason,
    },
}

/// Payload of [`ATTACH_CUT_NOTIFICATION`] reported by a Browser host back to
/// its engine when an attach ends or is cut (ADR 0003).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachCutNotice {
    /// The lending endpoint ID.
    pub cdp_endpoint_id: String,
    /// The lent page ID.
    pub page_id: String,
    /// The lent page's Session ID.
    pub session_id: String,
    /// The work item ID whose lease bounded the attach, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// Why the attach ended (`lease_lost`, `lease_released`, `unconfirmed`,
    /// `closed`, `browser_close`, `client_disconnected`, `page_closed`).
    pub reason: AttachCutReason,
}

struct PendingGrant {
    work_item_id: String,
    remaining: Duration,
    grant_id: Option<u64>,
}

#[derive(Default)]
struct AttachLeaseHostState {
    mirror: Option<mpsc::Sender<wire::Line>>,
    /// Pending initial lease grants keyed by `page_id`, consumed when
    /// `page.lend` starts on the Browser host.
    pending_grants: BTreeMap<String, PendingGrant>,
    /// Active lease-bound attaches on this Browser host keyed by
    /// `cdp_endpoint_id`.
    active: BTreeMap<String, watch::Sender<AttachLeaseSignal>>,
}

/// Browser-host-side bridge for lease-bound raw CDP attaches (ADR 0003):
/// receives `$/attach_lease` grants, renewals and cuts from the engine, cuts
/// every active lease-bound attach with `unconfirmed` if the link drops, and
/// mirrors `$/attach_cut` back to the engine.
#[derive(Clone, Default)]
pub struct AttachLeaseHost {
    state: Arc<Mutex<AttachLeaseHostState>>,
}

impl AttachLeaseHost {
    /// Creates an [`AttachLeaseHost`] whose mutex belongs to `owner` (ADR 0148).
    #[must_use]
    pub(crate) fn owned(owner: StateOwner) -> Self {
        Self {
            state: Arc::new(Mutex::owned(AttachLeaseHostState::default(), owner)),
        }
    }

    /// Attaches the Browser host's outbound notification channel to the engine.
    pub(crate) fn attach_mirror(&self, outgoing: mpsc::Sender<wire::Line>) {
        self.state.lock().mirror = Some(outgoing);
    }

    /// Detaches the Browser host's outbound channel on link drop and cuts
    /// every active lease-bound attach with [`AttachEndReason::Unconfirmed`].
    pub(crate) fn detach_mirror(&self) {
        let mut state = self.state.lock();
        state.mirror = None;
        state.pending_grants.clear();
        for (_, sender) in std::mem::take(&mut state.active) {
            let _ = sender.send(AttachLeaseSignal::Ended(AttachEndReason::Unconfirmed));
        }
    }

    /// Applies one `$/attach_lease` notification sent by the engine.
    pub(crate) fn receive_notice(&self, raw: &str) {
        let Ok(notice) = serde_json::from_str::<AttachLeaseNotice>(raw) else {
            tracing::debug!(raw, "ignoring unreadable $/attach_lease notification");
            return;
        };
        let mut state = self.state.lock();
        match notice {
            AttachLeaseNotice::Grant {
                page_id,
                work_item_id,
                remaining_ms,
                grant_id,
            } => {
                state.pending_grants.insert(
                    page_id,
                    PendingGrant {
                        work_item_id,
                        remaining: Duration::from_millis(remaining_ms),
                        grant_id,
                    },
                );
            }
            AttachLeaseNotice::RevokeGrant { page_id, grant_id } => {
                let matches = state
                    .pending_grants
                    .get(&page_id)
                    .is_some_and(|pending| grant_id.is_none() || pending.grant_id == grant_id);
                if matches {
                    state.pending_grants.remove(&page_id);
                }
            }
            AttachLeaseNotice::Renew {
                cdp_endpoint_id,
                remaining_ms,
            } => {
                if let Some(sender) = state.active.get(&cdp_endpoint_id) {
                    let _ = sender.send(AttachLeaseSignal::Active {
                        remaining: Duration::from_millis(remaining_ms),
                    });
                }
            }
            AttachLeaseNotice::Cut {
                cdp_endpoint_id,
                end_reason,
            } => {
                if let Some(sender) = state.active.remove(&cdp_endpoint_id) {
                    let _ = sender.send(AttachLeaseSignal::Ended(end_reason));
                }
            }
        }
    }

    /// Takes any pending lease grant seeded for `page_id` and registers
    /// `cdp_endpoint_id` to receive renewals, cuts, and link-drop `unconfirmed`.
    #[must_use]
    pub fn take_grant(&self, page_id: &str, cdp_endpoint_id: &str) -> Option<AttachReservation> {
        let mut state = self.state.lock();
        let pending = state.pending_grants.remove(page_id)?;
        let (tx, rx) = watch::channel(AttachLeaseSignal::Active {
            remaining: pending.remaining,
        });
        state.active.insert(cdp_endpoint_id.to_owned(), tx);
        let cleanup = self.clone();
        let endpoint = cdp_endpoint_id.to_owned();
        Some(AttachReservation::new(
            pending.work_item_id,
            rx,
            HostAttachCleanup {
                host: cleanup,
                endpoint,
            },
        ))
    }

    /// Reports a raw CDP attach cut back to the engine over `$/attach_cut`
    /// when running as a Browser host.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the send completes removes the endpoint from
    /// active tracking but may omit the `$/attach_cut` notification.
    pub async fn report_cut(&self, notice: &AttachCutNotice) {
        let mirror = {
            let mut state = self.state.lock();
            state.active.remove(&notice.cdp_endpoint_id);
            state.mirror.clone()
        };
        if let Some(outgoing) = mirror {
            let line = wire::Line::from(wire::notification_line(
                ATTACH_CUT_NOTIFICATION,
                &json!(notice),
            ));
            let _ = outgoing.send(line).await;
        }
    }
}

struct HostAttachCleanup {
    host: AttachLeaseHost,
    endpoint: String,
}

impl Drop for HostAttachCleanup {
    fn drop(&mut self) {
        if let Some(mut state) = self.host.state.lock_on_drop() {
            state.active.remove(&self.endpoint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_lease_host_delivers_grant_renewal_cut_and_link_drop_unconfirmed() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let host = AttachLeaseHost::default();
                let (tx, mut rx) = mpsc::channel(8);
                host.attach_mirror(tx);

                // Initial grant notification from engine -> Browser host.
                host.receive_notice(
                    &serde_json::to_string(&AttachLeaseNotice::Grant {
                        page_id: "p-1".to_owned(),
                        work_item_id: "req-42".to_owned(),
                        remaining_ms: 5000,
                        grant_id: Some(1),
                    })
                    .unwrap(),
                );
                let reservation = host
                    .take_grant("p-1", "p-1.lend-1")
                    .expect("pending grant must bind to endpoint");
                assert_eq!(reservation.work_item_id, "req-42");
                assert_eq!(
                    *reservation.signal.borrow(),
                    AttachLeaseSignal::Active {
                        remaining: Duration::from_millis(5000),
                    }
                );

                // Renewal delivers updated remaining lease time.
                host.receive_notice(
                    &serde_json::to_string(&AttachLeaseNotice::Renew {
                        cdp_endpoint_id: "p-1.lend-1".to_owned(),
                        remaining_ms: 9500,
                    })
                    .unwrap(),
                );
                assert_eq!(
                    *reservation.signal.borrow(),
                    AttachLeaseSignal::Active {
                        remaining: Duration::from_millis(9500),
                    }
                );

                // Link drop cuts every active attach with `unconfirmed`.
                host.detach_mirror();
                assert_eq!(
                    *reservation.signal.borrow(),
                    AttachLeaseSignal::Ended(AttachEndReason::Unconfirmed)
                );

                // Cut report goes back over `$/attach_cut` when mirror is attached.
                let (tx2, mut rx2) = mpsc::channel(8);
                host.attach_mirror(tx2);
                host.report_cut(&AttachCutNotice {
                    cdp_endpoint_id: "p-1.lend-1".to_owned(),
                    page_id: "p-1".to_owned(),
                    session_id: "s-1".to_owned(),
                    work_item_id: Some("req-42".to_owned()),
                    reason: AttachCutReason::LeaseLost,
                })
                .await;
                let raw = rx2.try_recv().expect("$/attach_cut must be sent");
                let parsed: serde_json::Value = serde_json::from_slice(&raw.bytes).unwrap();
                assert_eq!(parsed["method"], json!(ATTACH_CUT_NOTIFICATION));
                assert_eq!(parsed["params"]["reason"], json!("lease_lost"));
                assert!(rx.try_recv().is_err());
            });
    }

    #[test]
    fn host_attach_cleanup_drop_does_not_panic_on_interrupted_owner() {
        let told = Arc::new(crate::sync::AtomicBool::new(false));
        let told_flag = Arc::clone(&told);
        let owner = StateOwner::new(move || {
            told_flag.store(true, crate::sync::Ordering::SeqCst);
        });
        let host = AttachLeaseHost::owned(owner);
        host.receive_notice(
            &serde_json::to_string(&AttachLeaseNotice::Grant {
                page_id: "p-drop".to_owned(),
                work_item_id: "req-99".to_owned(),
                remaining_ms: 1000,
                grant_id: None,
            })
            .unwrap(),
        );
        let reservation = host.take_grant("p-drop", "p-drop.lend-1").unwrap();
        // Drop `reservation` while unwinding after `_guard` poisoned the mutex:
        // `lock_on_drop` avoids a double-panic abort and notifies the StateOwner.
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reservation = reservation;
            let _guard = host.state.lock();
            panic!("simulate panic while holding mutex");
        }));
        assert!(interrupted.is_err());
        assert!(told.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn attach_lease_host_revoke_grant_clears_matching_pending_grant_only() {
        let host = AttachLeaseHost::default();
        host.receive_notice(
            &serde_json::to_string(&AttachLeaseNotice::Grant {
                page_id: "p-1".to_owned(),
                work_item_id: "req-1".to_owned(),
                remaining_ms: 3000,
                grant_id: Some(10),
            })
            .unwrap(),
        );
        // Mismatched grant_id must not clear a newer pending grant.
        host.receive_notice(
            &serde_json::to_string(&AttachLeaseNotice::RevokeGrant {
                page_id: "p-1".to_owned(),
                grant_id: Some(9),
            })
            .unwrap(),
        );
        assert!(host.state.lock().pending_grants.contains_key("p-1"));

        // Matching grant_id clears the pending grant so a later `page.lend` does
        // not inherit a cancelled/failed attempt's lease grant.
        host.receive_notice(
            &serde_json::to_string(&AttachLeaseNotice::RevokeGrant {
                page_id: "p-1".to_owned(),
                grant_id: Some(10),
            })
            .unwrap(),
        );
        assert!(host.take_grant("p-1", "p-1.lend-1").is_none());
    }
}
