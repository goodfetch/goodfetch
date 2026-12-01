//! A connection to this machine's Daemon that may refuse it by Product or
//! protocol version (ADR 0098): it waits for the pick a Daemon hands over
//! to, within the same `timeout.connect`, links its own engine in the
//! Daemon's place at [`EngineChoice::Auto`](crate::EngineChoice::Auto), and fails with the refusal
//! otherwise, its `fix` naming the install of its Product's executable
//! first. A remote Daemon's refusal fails it unchanged.

use std::time::Duration;

use goodfetch_collie_client::{ConnectTimeout, Error, ErrorCode};
use goodfetch_engine::Channel;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{RefusedClient, RefusedExecutable, refusal_fix};
use goodfetch_engine::home::Home;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    DeadlineExceededDetails, NotInProductDetails, ProtocolVersionUnsupportedDetails, WaitedFor,
};
use goodfetch_protocol::settings::TIMEOUT_CONNECT;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::version;
use crate::engine_choice::{self, DaemonReach};

/// How often a connection whose Daemon handed over looks for its major's
/// pick.
const HANDOVER_POLL: Duration = Duration::from_millis(50);

/// What is left of `timeout` since `started` on `clock`.
///
/// # Errors
///
/// `deadline_exceeded` naming `timeout.connect` when nothing is left.
pub(super) fn rest(
    timeout: ConnectTimeout,
    clock: Clock,
    started: Instant,
) -> Result<ConnectTimeout, Error> {
    timeout.rest(clock.now().duration_since(started))
}

/// The Daemon of `home` that the idle one of process `handed_over`
/// hands over to, its major's pick, once it serves. Taking the
/// Daemon's start lock, as the CLI does, would hold a blocking thread
/// with no deadline, since the lock has no timed wait; so, as the
/// TypeScript Client does, the runtime file is read again every 50 ms,
/// each read on a blocking thread of the connection's runtime.
///
/// # Errors
///
/// `deadline_exceeded` naming `timeout.connect` when none serves within
/// it, its `fix` the Daemon's log, and `daemon_unreachable` when the
/// Daemon's files cannot be read.
pub(super) async fn pick_of(
    home: &Home,
    handed_over: u32,
    started: Instant,
    timeout: ConnectTimeout,
    clock: Clock,
    handle: &Handle,
) -> Result<DaemonReach, Error> {
    let tasks = TaskTracker::new();
    loop {
        let read = tasks.spawn_blocking_on(
            {
                let home = home.clone();
                move || engine_choice::running(&home, &version())
            },
            handle,
        );
        // The read ends without an answer only when the runtime shut
        // down.
        let pick = read
            .await
            .unwrap_or_else(|_| Err(Error::closed()))?
            .filter(|pick| pick.pid() != Some(handed_over));
        if let Some(pick) = pick {
            return Ok(pick);
        }
        if let Err(exceeded) = rest(timeout, clock, started) {
            let fix = format!(
                "Raise `connect`'s timeout, or find why the Daemon did not start in its log in {}.",
                home.logs().display()
            );
            let awaited = "the Daemon an idle one handed over to served";
            return Err(timeout.exceeded_awaiting(awaited, fix).unwrap_or(exceeded));
        }
        // The timer is the connection's runtime's, so the wait runs on
        // any executor (ADR 0081).
        let poll = {
            let _entered = handle.enter();
            tokio::time::sleep(HANDOVER_POLL)
        };
        poll.await;
    }
}

/// `error`, unless it is the `deadline_exceeded` of what was left of
/// `connect`, the program's `timeout.connect`: then `connect`'s own, as
/// the program set it.
pub(super) fn past_deadline(connect: ConnectTimeout, error: Error) -> Error {
    let of_connect = error.code() == ErrorCode::DEADLINE_EXCEEDED
        && error
            .details::<DeadlineExceededDetails>()
            .is_some_and(|details| {
                details.waited_for == WaitedFor::HELLO && details.limit.key == TIMEOUT_CONNECT.name
            });
    match connect.exceeded() {
        Some(exceeded) if of_connect => exceeded,
        _ => error,
    }
}

/// Whether `error` is a Daemon's refusal of `hello` by Product or protocol
/// version, and if so whether it hands over to its major's pick; `None`
/// for any other failure.
pub(super) fn refusal(error: &Error) -> Option<bool> {
    let code = error.code();
    if code == ErrorCode::PROTOCOL_VERSION_UNSUPPORTED {
        Some(
            error
                .details::<ProtocolVersionUnsupportedDetails>()
                .is_some_and(|details| details.handover),
        )
    } else if code == ErrorCode::NOT_IN_PRODUCT {
        Some(
            error
                .details::<NotInProductDetails>()
                .is_some_and(|details| details.handover),
        )
    } else {
        None
    }
}

/// What a refusal's `fix` adds for a program linking `product`'s engine,
/// as the engine words it: the install of its executable from crates.io,
/// then its `daemon restart`.
pub(super) fn linked_fix(product: Product) -> String {
    refusal_fix(&RefusedClient {
        product,
        version: &version(),
        executable: RefusedExecutable::Linked,
        channel: Channel::CratesIo,
        would_be_pick: product == Product::Foxhound,
    })
}
