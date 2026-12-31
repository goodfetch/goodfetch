//! Runtime ownership, timer entry, transport opening, and blocking dispatch
//! helpers backing [`crate::ClientConnection`].

use std::future::{Future, IntoFuture};
use std::panic;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

use crate::connect_timeout;
use crate::error::Error;
use crate::rpc::Sender;
use crate::trace_context;
use crate::transport::{self, Endpoint, Network};

/// Bounds `future` to `expiry` on `handle`'s timer so it runs on any
/// executor (ADR 0081).
pub(super) fn timeout_on<F: IntoFuture>(
    handle: &Handle,
    expiry: tokio::time::Instant,
    future: F,
) -> tokio::time::Timeout<F::IntoFuture> {
    let _entered = handle.enter();
    tokio::time::timeout_at(expiry, future.into_future())
}

/// Computes a sleep deadline `after` from now under `handle`'s reactor so it
/// runs on any executor (ADR 0081).
pub(super) fn enter_sleep_deadline(
    handle: &Handle,
    after: Duration,
) -> Option<tokio::time::Instant> {
    let now = goodfetch_rpc_client::deadline::now_on(handle);
    goodfetch_rpc_client::deadline::resolve_expires_at(now, after)
}

/// The runtime a Connection's tasks run on. Cloning it shares the runtime:
/// one the Connection owns shuts down once every clone, and every
/// Connection opened on it, is dropped, so an opening that failed can open
/// another Connection on the same runtime.
#[derive(Clone, Debug)]
pub struct ConnectionRuntime(Kind);

#[derive(Clone, Debug)]
enum Kind {
    /// One the Connection owns and shuts down with its last handle.
    Owned(Arc<Owned>),
    /// One the program drives, which outlives the Connection.
    Driven(Handle),
}

impl ConnectionRuntime {
    /// A runtime the Connection owns, which `goodfetch-runtime` builds. It
    /// runs its tasks on its own worker threads, so it must be a
    /// multi-thread one: nothing drives a current-thread runtime the
    /// Connection owns. Dropping the Connection's last handle, and this
    /// value's last clone, shuts it down in the background.
    pub fn owned(runtime: Runtime) -> Self {
        Self(Kind::Owned(Arc::new(Owned(Some(runtime)))))
    }

    /// The runtime behind `handle`, which the program drives and which
    /// outlives the Connection: an executable's own, or the test helper's
    /// paused current-thread runtime, whose `block_on` drives the
    /// Connection's tasks with the test's.
    pub fn driven(handle: Handle) -> Self {
        Self(Kind::Driven(handle))
    }

    /// Its handle, and the runtime itself when the Connection owns it.
    pub(super) fn split(self) -> (Handle, Option<Arc<Owned>>) {
        match self.0 {
            Kind::Owned(owned) => (owned.handle(), Some(owned)),
            Kind::Driven(handle) => (handle, None),
        }
    }
}

/// The runtime a Connection owns, if any, shut down in the background
/// when it is dropped: dropping a runtime on an async worker would panic.
#[derive(Debug)]
pub(super) struct Owned(Option<Runtime>);

impl Owned {
    /// The runtime's handle.
    fn handle(&self) -> Handle {
        self.0
            .as_ref()
            .expect("invariant: an owned runtime is taken only when it is dropped")
            .handle()
            .clone()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// The narrow handle `blocking` needs to drive a future on a Connection's
/// runtime without holding the full Connection core.
#[derive(Clone, Debug)]
pub(crate) struct BlockingRuntime {
    pub(super) handle: Handle,
    pub(super) handed: TaskTracker,
    pub(super) sender: Sender,
}

impl BlockingRuntime {
    pub(crate) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        if !self.sender.in_opener() {
            let mut context = Context::from_waker(Waker::noop());
            return match pin!(future).poll(&mut context) {
                Poll::Ready(answer) => answer,
                Poll::Pending => Err(Error::connection_forked()),
            };
        }
        let (done, ended) = std::sync::mpsc::sync_channel(1);
        let callers = self.sender.trace_context();
        self.handed.spawn_on(
            trace_context::as_callers(callers, async move {
                let _gone = done.send(future.await);
            }),
            &self.handle,
        );
        ended.recv().unwrap_or_else(|_| Err(Error::closed()))
    }
}

/// Opens the transport on `handle` under `tasks`, bounding it by `expiry`.
pub(super) async fn open_transport(
    tasks: &TaskTracker,
    handle: &Handle,
    network: &Network,
    endpoint: &Endpoint,
    expiry: Option<tokio::time::Instant>,
    deadline: Option<&connect_timeout::ConnectDeadline>,
) -> Result<transport::Opened, Error> {
    let (opened_network, opened_endpoint) = (network.clone(), endpoint.clone());
    let deadline_owned = deadline.cloned();
    let opening = tasks.spawn_on(
        async move {
            let fut = transport::open(&opened_network, &opened_endpoint);
            match (expiry, deadline_owned) {
                (Some(expiry), Some(deadline)) => {
                    let Ok(opened) = tokio::time::timeout_at(expiry, fut).await else {
                        return Err(connect_timeout::exceeded(
                            deadline.configured,
                            deadline.limit,
                        ));
                    };
                    opened.map_err(Error::unreachable)
                }
                _ => fut.await.map_err(Error::unreachable),
            }
        },
        handle,
    );
    joined(opening.await)?
}

/// What a task on the Connection's runtime returned. A panic in it carries
/// on in the caller; a task cancelled because its runtime shut down means
/// the Connection is closed.
pub(super) fn joined<T>(result: Result<T, JoinError>) -> Result<T, Error> {
    result.map_err(|error| {
        if error.is_panic() {
            panic::resume_unwind(error.into_panic());
        }
        Error::closed()
    })
}
