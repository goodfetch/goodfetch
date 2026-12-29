//! Blocking twin of [`crate::CdpEndpoint`] (ADRs 0081 and 0089).

use std::collections::BTreeMap;

use goodfetch_protocol::page::lend::{CdpEndpointCloseParams, CdpEndpointId};

use super::Call;

/// A scoped WebSocket CDP endpoint opened by [`super::Page::lend`], whose
/// calls block the calling thread (ADR 0089).
///
/// Cloning it is cheap and every clone reaches the same endpoint;
/// [`Self::close`] is idempotent and [`std::fmt::Debug`] redacts headers.
///
/// Experimental: outside semver until it is promoted (ADR 0030).
#[derive(Clone, Debug)]
pub struct CdpEndpoint {
    inner: crate::CdpEndpoint,
}

impl CdpEndpoint {
    /// The blocking face of `inner`.
    pub(crate) fn new(inner: crate::CdpEndpoint) -> Self {
        Self { inner }
    }

    /// Its ID, which names the lending endpoint to the engine.
    #[must_use]
    pub fn id(&self) -> &CdpEndpointId {
        self.inner.id()
    }

    /// The WebSocket CDP address the library connects to (never carries the
    /// attach token).
    #[must_use]
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// The HTTP headers carrying the per-attach token for the WebSocket
    /// handshake.
    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        self.inner.headers()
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
        Call::new(self.inner.close(), self.inner.runtime())
    }
}

/// C-SEND-SYNC: a blocking `CdpEndpoint` moves between threads and is shared
/// between them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<CdpEndpoint>();
};
