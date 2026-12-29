//! Scoped WebSocket CDP endpoint opened by [`Page::lend`](crate::Page::lend)
//! (ADRs 0067, 0078, 0089 and 0099).
//!
//! Presents a browser holding only the lent page's Session, authenticated by
//! `Host`, `Origin`, and a per-attach header token (never in [`Self::url`]).
//! [`CdpEndpoint`] is cheaply cloneable, `Send + Sync + 'static`, omits
//! [`Self::headers`] from its [`fmt::Debug`] output so the attach token never
//! leaks, and participates in the Run/Session/Page closing tree.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use goodfetch_protocol::page::lend::{
    CDP_ENDPOINT_CLOSE, CdpEndpointCloseParams, CdpEndpointId, CdpEndpointOpened,
};

use crate::call::Call;
use crate::connection::BlockingRuntime;
use crate::host::Host;
use crate::markers::warn_operation;

/// A scoped WebSocket CDP endpoint opened by [`Page::lend`](crate::Page::lend)
/// (ADR 0089).
///
/// Cloning it is cheap and every clone reaches the same endpoint; calling
/// [`Self::close`] on any clone ends the attach for all clones and is
/// idempotent. Dropping the last unclosed clone fires `cdp_endpoint.close`
/// best-effort, as [`Session`](crate::Session) and [`Page`](crate::Page) do.
///
/// Experimental: outside semver until it is promoted (ADR 0030).
#[derive(Clone)]
pub struct CdpEndpoint {
    host: Host<CdpEndpointId>,
    opened: Arc<CdpEndpointOpened>,
}

impl CdpEndpoint {
    /// Wraps the engine's `page.lend` answer under the page's child host.
    pub(crate) fn new(host: Host<CdpEndpointId>, opened: CdpEndpointOpened) -> Self {
        Self {
            host,
            opened: Arc::new(opened),
        }
    }

    /// The narrow runtime handle blocking twins use to wait on futures.
    pub(crate) fn runtime(&self) -> BlockingRuntime {
        self.host.runtime()
    }

    /// Its ID, which names the lending endpoint to the engine.
    #[must_use]
    pub fn id(&self) -> &CdpEndpointId {
        self.host.id()
    }

    /// The WebSocket CDP address the library connects to (loopback by default;
    /// never carries the attach token).
    #[must_use]
    pub fn url(&self) -> &str {
        &self.opened.url
    }

    /// The HTTP headers carrying the per-attach token that the library must
    /// send on its WebSocket handshake.
    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.opened.headers
    }

    /// Ends a Lent page's attach, revokes its token, closes pages the library created, re-applies the Session's state, and returns the Session to `Open`; closing an already-closed endpoint succeeds (ADR 0089).
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Once sent, `closed` when the Connection is closed, the engine's error,
    /// `deadline_exceeded` once its timeout runs out, and `internal` when its
    /// reply does not fit its type.
    pub fn close(&self) -> Call<(), CdpEndpointCloseParams> {
        warn_operation(CDP_ENDPOINT_CLOSE.name);
        self.host.close(
            CDP_ENDPOINT_CLOSE.name,
            CdpEndpointCloseParams {
                cdp_endpoint_id: self.host.id().clone(),
            },
        )
    }
}

impl fmt::Debug for CdpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpEndpoint")
            .field("id", self.host.id())
            .field("url", &self.opened.url)
            .field("headers", &"[redacted]")
            .finish()
    }
}

/// C-SEND-SYNC: a `CdpEndpoint` moves between threads and is shared between
/// them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<CdpEndpoint>();
};
