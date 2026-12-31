//! A connection to this machine's Daemon that may refuse it by Product or
//! protocol version (ADR 0098): delegates refusal classification, `fix`
//! enrichment, and bounded handover waiting to [`crate::discovery`].

use goodfetch_collie_client::{ConnectTimeout, Error};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_protocol::catalog::Product;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::version;
use crate::discovery::{self, DaemonRefusalKind, RefusalSurface};
use crate::engine_choice::DaemonReach;

pub(super) use crate::discovery::rest;

/// The Daemon of `home` that the idle one of process `handed_over`
/// hands over to, its major's pick, once it serves, bounded by `timeout`.
pub(super) async fn pick_of(
    home: &Home,
    handed_over: u32,
    started: Instant,
    timeout: ConnectTimeout,
    clock: Clock,
    handle: &Handle,
    tasks: &TaskTracker,
) -> Result<DaemonReach, Error> {
    discovery::wait_for_handover_pick(
        home,
        &version(),
        handed_over,
        started,
        timeout,
        clock,
        handle,
        tasks,
    )
    .await
    .map(DaemonReach::from_runtime_file)
}

/// Whether `error` is a Daemon's refusal of `hello` by Product or protocol
/// version, and if so whether it hands over to its major's pick; `None`
/// for any other failure.
pub(super) fn refusal(error: &Error) -> Option<bool> {
    discovery::classify_refusal_error(error).map(|kind| matches!(kind, DaemonRefusalKind::Handover))
}

/// Joins a refusal's own `fix` (`given`) with the linked SDK's crates.io
/// install and `daemon restart` guidance (ADR 0098).
pub(super) fn linked_fix(given: &str, product: Product) -> String {
    let version = version();
    discovery::enrich_refusal_fix(
        given,
        RefusalSurface::Linked {
            product,
            version: &version,
        },
    )
}
