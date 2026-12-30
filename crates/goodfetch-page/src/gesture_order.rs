//! A Page's Gesture order (ADRs 0085 and 0146), which the Page's owner
//! holds as a value of its loop: who waits for the turn, in arrival order,
//! and where the page's pointer is, with what its keyboard and mouse hold
//! (`page.keyboard`, `page.mouse`). The pointer goes with the turn: a
//! Gesture holds both from its first command to its last, and lends the
//! pointer between two of its checks to what else clicks on the page, the
//! Consent prompt runner, so the runner clears the prompt that covers the
//! Gesture's target. With no turn held, the owner lends the pointer itself.
//! A turn and a loan end as they are dropped, however their holder ends, so
//! neither is a lock, and the owner's loop never waits on the browser.

use std::collections::VecDeque;

use tokio::sync::{mpsc, oneshot, watch};

/// How many asks for a page's pointer wait at most: one past them waits for
/// room.
const ASKS: usize = 32;

/// Where a page's pointer is asked for; its clones ask one order.
#[derive(Clone)]
pub(crate) struct PointerAsks(mpsc::Sender<oneshot::Sender<LentPointer>>);

/// A page's pointer, lent until dropped.
pub(crate) struct LentPointer {
    /// Dropped with the loan, which the lender awaits.
    _back: oneshot::Sender<()>,
}

/// A page's pointer, at whom it lends to what asks for it: the Gesture
/// whose turn it is, or the order.
struct Pointer {
    asks: mpsc::Receiver<oneshot::Sender<LentPointer>>,
    /// `true` once `asks` has observed `None` (no `PointerAsks` left), avoiding
    /// a busy-loop in `GestureOrder::changed`.
    asks_closed: bool,
    /// Closed once the loan under way ended; none while none is.
    lent: Option<oneshot::Receiver<()>>,
    /// What the page's keyboard and mouse hold, which goes with the turn.
    devices: Devices,
}

/// What a page's keyboard and mouse hold from one Gesture to the next, as
/// a person's do (ADR 0085): the keys down, where the mouse is, and its
/// buttons down, which every later input carries.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Devices {
    /// The keys down, by name, in the order they went down.
    pub(crate) keys: Vec<String>,
    /// Where the mouse is, in CSS pixels from the viewport's top-left
    /// corner.
    pub(crate) mouse: (f64, f64),
    /// The mouse buttons down, as CDP's `buttons` bits: left 1, right 2,
    /// middle 4.
    pub(crate) buttons: i64,
}

/// Priority of a Gesture waiting for its turn in [`GestureOrder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnPriority {
    /// A gesture that arrived at `arrival_epoch`. While a locator handler is
    /// active (`epoch` odd), only gestures whose `arrival_epoch == epoch` are
    /// granted turns; pre-queued gestures stay queued until `epoch` turns even.
    Normal { arrival_epoch: u64 },
    /// An interrupted gesture re-acquiring its turn after its locator handler
    /// finished (still under `active_epoch`), prioritized ahead of `Normal`
    /// waiters in the same active epoch so it can run `wait_until_hidden`.
    HandlerResume { active_epoch: u64 },
}

struct WaitingTurn {
    answer: oneshot::Sender<GestureTurn>,
    priority: TurnPriority,
}

/// A Page's Gesture order.
pub(crate) struct GestureOrder {
    at: At,
    /// The Gestures that wait for the turn, the oldest first.
    waiting: VecDeque<WaitingTurn>,
    /// Page locator-handler epoch (even = idle, odd = active handler).
    handler_epoch: watch::Receiver<u64>,
    /// `true` once `handler_epoch` has observed channel closure (or was never
    /// attached via [`Self::with_handler_epoch`]).
    handler_epoch_closed: bool,
}

/// Where the turn is.
enum At {
    /// No Gesture's: the order holds the pointer.
    Free(Pointer),
    /// A Gesture's, which gives the pointer back as its turn ends.
    Held(oneshot::Receiver<Pointer>),
}

/// A Gesture's turn on its page, until dropped: the pointer is its own.
pub(crate) struct GestureTurn {
    /// Its pointer, and where it goes back to; taken as it drops.
    pointer: Option<(Pointer, oneshot::Sender<Pointer>)>,
}

impl PointerAsks {
    /// Waits for the page's pointer, in arrival order; none once the page's
    /// owner has gone.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the place in the order.
    pub(crate) async fn lent(&self) -> Option<LentPointer> {
        let (answer, answered) = oneshot::channel();
        self.0.send(answer).await.ok()?;
        answered.await.ok()
    }
}

impl Pointer {
    /// Lends it to the caller of `ask`, if that still waits.
    fn lend(&mut self, ask: oneshot::Sender<LentPointer>) {
        let (back, lent) = oneshot::channel();
        if ask.send(LentPointer { _back: back }).is_ok() {
            self.lent = Some(lent);
        }
    }

    /// Waits until no loan is under way.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the loan as it is.
    async fn returned(&mut self) {
        if let Some(lent) = &mut self.lent {
            // Nothing is sent: the loan's drop closes it.
            let _ = lent.await;
            self.lent = None;
        }
    }
}

impl GestureOrder {
    /// The order of a page no Gesture acts on yet, and where its pointer is
    /// asked for, which what clicks on the page holds before its owner
    /// starts.
    pub(crate) fn new() -> (Self, PointerAsks) {
        let (asks, asked) = mpsc::channel(ASKS);
        let (_, handler_epoch) = watch::channel(0u64);
        let order = Self {
            at: At::Free(Pointer {
                asks: asked,
                asks_closed: false,
                lent: None,
                devices: Devices::default(),
            }),
            waiting: VecDeque::new(),
            handler_epoch,
            handler_epoch_closed: true,
        };
        (order, PointerAsks(asks))
    }

    /// Attaches the page's locator-handler epoch watch to this order so turns
    /// are gated while a locator handler is active (ADR 0085).
    pub(crate) fn with_handler_epoch(mut self, handler_epoch: watch::Receiver<u64>) -> Self {
        self.handler_epoch = handler_epoch;
        self.handler_epoch_closed = false;
        self
    }

    /// Takes the Gesture `answer` answers to into the order with `priority`,
    /// granting its turn once eligible and nothing else holds the pointer.
    pub(crate) fn ask(&mut self, answer: oneshot::Sender<GestureTurn>, priority: TurnPriority) {
        // What gave up its place is no longer waited for.
        self.waiting.retain(|waiting| !waiting.answer.is_closed());
        self.waiting.push_back(WaitingTurn { answer, priority });
        self.grant();
    }

    /// Waits for the order to change other than by [`Self::ask`], and takes
    /// the change in: a turn or a loan ends, the locator-handler epoch changes,
    /// or the pointer is asked for while no Gesture has it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no change: the next call takes it in.
    pub(crate) async fn changed(&mut self) {
        match &mut self.at {
            At::Held(held) => {
                let pointer = held
                    .await
                    .expect("invariant: a turn gives its pointer back as it drops");
                self.at = At::Free(pointer);
            }
            At::Free(pointer) if pointer.lent.is_some() => pointer.returned().await,
            At::Free(pointer) => {
                if self.handler_epoch_closed && pointer.asks_closed {
                    std::future::pending::<()>().await;
                }
                tokio::select! {
                    res = self.handler_epoch.changed(), if !self.handler_epoch_closed => {
                        if res.is_err() {
                            self.handler_epoch_closed = true;
                        }
                    }
                    ask = pointer.asks.recv(), if !pointer.asks_closed => match ask {
                        Some(ask) => pointer.lend(ask),
                        None => pointer.asks_closed = true,
                    },
                }
            }
        }
        self.grant();
    }

    /// Grants the next eligible Gesture its turn once nothing holds the
    /// pointer: strict FIFO when no locator handler is active (`epoch` even),
    /// or first matching `HandlerResume` then first matching `Normal` at the
    /// active odd `epoch` while a locator handler is active.
    fn grant(&mut self) {
        let At::Free(Pointer { lent: None, .. }) = &self.at else {
            return;
        };
        self.waiting.retain(|waiter| !waiter.answer.is_closed());
        let epoch = *self.handler_epoch.borrow_and_update();
        let index = if epoch & 1 == 0 {
            (!self.waiting.is_empty()).then_some(0)
        } else {
            self.waiting
                .iter()
                .position(|waiter| {
                    matches!(
                        waiter.priority,
                        TurnPriority::HandlerResume { active_epoch } if active_epoch == epoch
                    )
                })
                .or_else(|| {
                    self.waiting.iter().position(|waiter| {
                        matches!(
                            waiter.priority,
                            TurnPriority::Normal { arrival_epoch } if arrival_epoch == epoch
                        )
                    })
                })
        };
        let Some(index) = index else {
            return;
        };
        let Some(waiter) = self.waiting.remove(index) else {
            return;
        };
        let (back, held) = oneshot::channel();
        if let At::Free(pointer) = std::mem::replace(&mut self.at, At::Held(held)) {
            let _ = waiter.answer.send(GestureTurn {
                pointer: Some((pointer, back)),
            });
        }
    }
}

impl GestureTurn {
    /// Lends the pointer to the oldest of what asks for it now, between two
    /// of the Gesture's checks, and waits until it is back.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the loan as it is: the next Gesture, or
    /// this one's next lending, waits for its end.
    pub(crate) async fn lend_pointer(&mut self) {
        let Some((pointer, _)) = &mut self.pointer else {
            return;
        };
        pointer.returned().await;
        while pointer.lent.is_none()
            && let Ok(ask) = pointer.asks.try_recv()
        {
            pointer.lend(ask);
        }
        pointer.returned().await;
    }

    /// What the page's keyboard and mouse hold, the turn's until it drops.
    pub(crate) fn devices(&mut self) -> &mut Devices {
        let (pointer, _) = self
            .pointer
            .as_mut()
            .expect("invariant: a turn holds its pointer until it drops");
        &mut pointer.devices
    }
}

impl Drop for GestureTurn {
    fn drop(&mut self) {
        if let Some((pointer, back)) = self.pointer.take() {
            // The page's owner may have gone: nothing waits for it then.
            let _ = back.send(pointer);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goodfetch_test_support::runtime;
    use tokio::sync::{oneshot, watch};

    use super::{GestureOrder, TurnPriority};

    /// While an odd locator-handler epoch is active, pre-queued waiters from an
    /// earlier epoch stay deferred while `Normal` waiters arriving in the active
    /// epoch and `HandlerResume` waiters (prioritized ahead of `Normal`) run
    /// immediately; once the epoch returns to even, deferred waiters unblock
    /// cleanly even when `PointerAsks` was dropped.
    #[test]
    fn epoch_gating_defers_prequeued_prioritizes_resume_and_unblocks_on_even_without_pointer_asks()
    {
        runtime().block_on(async {
            let (epoch_tx, epoch_rx) = watch::channel(0u64);
            let (order, asks) = GestureOrder::new();
            // Mirror unit tests that pass `GestureOrder::new().0` and drop `PointerAsks`.
            drop(asks);
            let mut order = order.with_handler_epoch(epoch_rx);

            // G1 and G2 both arrive at idle epoch 0; G1 gets the turn, G2 queues.
            let (g1_tx, g1_rx) = oneshot::channel();
            let (g2_tx, mut g2_rx) = oneshot::channel();
            order.ask(g1_tx, TurnPriority::Normal { arrival_epoch: 0 });
            order.ask(g2_tx, TurnPriority::Normal { arrival_epoch: 0 });
            let g1_turn = g1_rx.await.expect("G1 granted immediately at epoch 0");
            assert!(g2_rx.try_recv().is_err(), "G2 must wait behind G1");

            // G1 triggers a locator handler (epoch 0 -> 1) and drops its turn.
            epoch_tx.send_replace(1);
            drop(g1_turn);
            order.changed().await;
            assert!(
                g2_rx.try_recv().is_err(),
                "pre-queued G2 (arrival_epoch 0) must stay deferred during odd epoch 1"
            );

            // Handler issues H1 at active epoch 1: granted immediately ahead of G2.
            let (h1_tx, h1_rx) = oneshot::channel();
            order.ask(h1_tx, TurnPriority::Normal { arrival_epoch: 1 });
            let h1_turn = h1_rx
                .await
                .expect("handler-issued H1 granted during active epoch 1");

            // While H1 holds the turn, H2 (Normal @ 1) queues BEFORE G1's
            // HandlerResume (@ 1). On H1 drop, HandlerResume MUST win ahead of H2.
            let (h2_tx, mut h2_rx) = oneshot::channel();
            let (resume_tx, mut resume_rx) = oneshot::channel();
            order.ask(h2_tx, TurnPriority::Normal { arrival_epoch: 1 });
            order.ask(resume_tx, TurnPriority::HandlerResume { active_epoch: 1 });

            drop(h1_turn);
            order.changed().await;
            let resume_turn = resume_rx
                .try_recv()
                .expect("HandlerResume must preempt Normal waiters in the same active epoch");
            assert!(
                h2_rx.try_recv().is_err(),
                "H2 must wait behind HandlerResume"
            );
            assert!(g2_rx.try_recv().is_err(), "G2 must remain deferred");

            // Dropping HandlerResume lets H2 run; dropping H2 leaves G2 deferred until epoch 2.
            drop(resume_turn);
            order.changed().await;
            let h2_turn = h2_rx.try_recv().expect("H2 runs after HandlerResume");
            drop(h2_turn);
            order.changed().await;
            assert!(
                g2_rx.try_recv().is_err(),
                "G2 must still be deferred while epoch 1 is active"
            );

            // Exiting the handler (epoch 1 -> 2) wakes `order.changed()` and unblocks G2,
            // with `PointerAsks` already dropped (no busy-loop or hang).
            epoch_tx.send_replace(2);
            tokio::time::timeout(Duration::from_secs(1), order.changed())
                .await
                .expect("order.changed() must wake promptly on even epoch transition");
            let g2_turn = g2_rx
                .try_recv()
                .expect("G2 must unblock once epoch turns even");
            drop(g2_turn);
        });
    }
}
