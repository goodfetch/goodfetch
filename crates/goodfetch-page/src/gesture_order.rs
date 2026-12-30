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
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, watch};

use crate::sync::{AtomicUsize, Ordering};

/// How many asks for a page's pointer wait at most: one past them waits for
/// room.
const ASKS: usize = 32;

/// Where a page's pointer is asked for; its clones ask one order.
#[derive(Clone)]
pub(crate) struct PointerAsks(mpsc::Sender<oneshot::Sender<LentPointer>>);

/// Tracks whether a page's [`GestureOrder`] is currently held by either a
/// [`GestureTurn`] or a [`LentPointer`] (ADR 0151, #1960). Shared with the
/// page's CDP driver so any `Input.*` command sent outside the order fails
/// closed with zero frames written.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrderHold(Arc<AtomicUsize>);

impl OrderHold {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn enter(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }

    fn leave(&self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }

    /// Whether a [`GestureTurn`] or [`LentPointer`] currently holds this page's
    /// [`GestureOrder`].
    pub(crate) fn is_held(&self) -> bool {
        self.0.load(Ordering::Acquire) > 0
    }
}

/// Monotonic epoch incremented whenever a person takes control of an Attended
/// Session while Automation calls are running (ADR 0151, #1960).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StopEpoch {
    /// Incremented on each take that signals running automation to stop.
    pub(crate) epoch: u64,
    /// Principal of the person who took control, if known.
    pub(crate) person: Option<String>,
}

/// Safe-point stop signal carried into an in-flight Gesture on an Attended
/// Session (ADR 0151, #1960). Absent (`None`) on unattended Sessions for zero
/// per-action overhead.
#[derive(Clone, Debug, Default)]
pub(crate) struct GestureStop {
    inner: Option<GestureStopInner>,
}

#[derive(Clone, Debug)]
struct GestureStopInner {
    rx: watch::Receiver<StopEpoch>,
    entered_epoch: u64,
    redact_person: bool,
}

/// Evidence that a person took control after an Automation Gesture entered,
/// carrying the person's principal when visible to the caller (ADR 0151, #1960).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoppedByPerson(pub(crate) Option<String>);

impl GestureStop {
    /// No stop signal (unattended Session or non-stopping context).
    pub(crate) const fn none() -> Self {
        Self { inner: None }
    }

    /// Creates a stop handle bound to `entered_epoch` on `rx`.
    pub(crate) fn watch(
        rx: watch::Receiver<StopEpoch>,
        entered_epoch: u64,
        redact_person: bool,
    ) -> Self {
        Self {
            inner: Some(GestureStopInner {
                rx,
                entered_epoch,
                redact_person,
            }),
        }
    }

    /// Whether this handle belongs to an Attended Session and can stop at
    /// safe points.
    pub(crate) const fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// If a person took control after this Gesture entered, returns
    /// [`StoppedByPerson`] carrying their principal (or `None` when redacted
    /// for a model or unknown).
    pub(crate) fn stopped_person(&self) -> Option<StoppedByPerson> {
        let inner = self.inner.as_ref()?;
        let snap = inner.rx.borrow();
        (snap.epoch > inner.entered_epoch).then(|| {
            StoppedByPerson(
                (!inner.redact_person)
                    .then(|| snap.person.clone())
                    .flatten(),
            )
        })
    }

    /// Waits until a person takes control after this Gesture entered,
    /// returning their principal (or pends forever on unattended Sessions or
    /// when the Session closes without a person take).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn stopped(&self) -> Option<String> {
        let Some(inner) = &self.inner else {
            return std::future::pending().await;
        };
        let mut rx = inner.rx.clone();
        let entered = inner.entered_epoch;
        let _ = rx.wait_for(|snap| snap.epoch > entered).await;
        let person = {
            let snap = rx.borrow();
            (snap.epoch > entered).then(|| {
                (!inner.redact_person)
                    .then(|| snap.person.clone())
                    .flatten()
            })
        };
        match person {
            Some(person) => person,
            None => std::future::pending().await,
        }
    }
}

/// A page's pointer, lent until dropped.
pub(crate) struct LentPointer {
    hold: OrderHold,
    /// Dropped with the loan, which the lender awaits.
    _back: oneshot::Sender<()>,
}

impl Drop for LentPointer {
    fn drop(&mut self) {
        self.hold.leave();
    }
}

/// A page's pointer, at whom it lends to what asks for it: the Gesture
/// whose turn it is, or the order.
struct Pointer {
    asks: mpsc::Receiver<oneshot::Sender<LentPointer>>,
    /// Closed once the loan under way ended; none while none is.
    lent: Option<oneshot::Receiver<()>>,
    /// What the page's keyboard and mouse hold, which goes with the turn.
    devices: Devices,
    /// Shared hold tracker for this page's [`GestureOrder`].
    hold: OrderHold,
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

/// A Page's Gesture order.
pub(crate) struct GestureOrder {
    at: At,
    /// The Gestures that wait for the turn, the oldest first.
    waiting: VecDeque<oneshot::Sender<GestureTurn>>,
    /// Shared hold tracker bound to the page's CDP driver.
    hold: OrderHold,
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
    hold: OrderHold,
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
        self.hold.enter();
        let loaned = LentPointer {
            hold: self.hold.clone(),
            _back: back,
        };
        if ask.send(loaned).is_ok() {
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
        let hold = OrderHold::new();
        let order = Self {
            at: At::Free(Pointer {
                asks: asked,
                lent: None,
                devices: Devices::default(),
                hold: hold.clone(),
            }),
            waiting: VecDeque::new(),
            hold,
        };
        (order, PointerAsks(asks))
    }

    /// Returns the shared hold tracker for this page's [`GestureOrder`].
    pub(crate) fn hold(&self) -> OrderHold {
        self.hold.clone()
    }

    /// Takes the Gesture `answer` answers to into the order, whose turn it
    /// gets there once it is the oldest and nothing else holds the pointer.
    pub(crate) fn ask(&mut self, answer: oneshot::Sender<GestureTurn>) {
        // What gave up its place is no longer waited for.
        self.waiting.retain(|waiting| !waiting.is_closed());
        self.waiting.push_back(answer);
        self.grant();
    }

    /// Waits for the order to change other than by [`Self::ask`], and takes
    /// the change in: a turn or a loan ends, or the pointer is asked for
    /// while no Gesture has it.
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
            At::Free(pointer) => match pointer.asks.recv().await {
                Some(ask) => pointer.lend(ask),
                // Nothing asks for the pointer any more.
                None => std::future::pending().await,
            },
        }
        self.grant();
    }

    /// Grants the oldest Gesture that waits its turn, once nothing holds
    /// the pointer. One whose caller has gone drops it, which gives the
    /// turn back.
    fn grant(&mut self) {
        let At::Free(Pointer { lent: None, .. }) = &self.at else {
            return;
        };
        let Some(answer) = self.waiting.pop_front() else {
            return;
        };
        let (back, held) = oneshot::channel();
        if let At::Free(pointer) = std::mem::replace(&mut self.at, At::Held(held)) {
            self.hold.enter();
            let _ = answer.send(GestureTurn {
                hold: self.hold.clone(),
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
            self.hold.leave();
            // The page's owner may have gone: nothing waits for it then.
            let _ = back.send(pointer);
        }
    }
}
