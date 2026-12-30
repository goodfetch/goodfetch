//! How a Daemon closes one of its Connections under the calls in flight on
//! it (ADR 0113).

use std::sync::{Arc, OnceLock};

use tokio_util::sync::CancellationToken;

use crate::call_error::CallError;

/// Lightweight read-only handle to a Connection's closing error, allowing
/// in-flight cancellation guards (such as `page.pause`) to distinguish a
/// Connection close (`daemon.stop` or Client disconnect) from the program's own
/// `$/cancel` without holding a strong reference to `ConnectionContext`.
#[derive(Clone, Default)]
pub struct ConnectionClosing(Arc<OnceLock<CallError>>);

impl ConnectionClosing {
    /// Constructs a handle already closed with `error`.
    #[must_use]
    pub fn closed(error: CallError) -> Self {
        Self(Arc::new(OnceLock::from(error)))
    }

    /// Returns the `call_cancelled` error that closed the Connection, if the
    /// Connection is closing or disconnected.
    #[must_use]
    pub fn error(&self) -> Option<CallError> {
        self.0.get().cloned()
    }
}

/// How a Daemon closes one of its Connections under the calls in flight
/// on it (ADR 0113): each call the close cancels raises the error it was
/// closed with, `call_cancelled` naming the Connection.
#[derive(Clone, Default)]
pub(crate) struct Closing {
    closed: CancellationToken,
    error: Arc<OnceLock<CallError>>,
}

impl Closing {
    /// Closes the Connection with `error`; a later close changes nothing.
    pub(crate) fn close(&self, error: CallError) {
        let _ = self.error.set(error);
        self.closed.cancel();
    }

    /// Ends once the Connection is closed.
    pub(crate) async fn closed(&self) {
        self.closed.cancelled().await;
    }

    /// What a call the close cancelled raises, once it is closed.
    pub(crate) fn error(&self) -> Option<CallError> {
        self.error.get().cloned()
    }

    /// Returns a lightweight read-only handle to this Connection's closing
    /// error.
    pub(crate) fn handle(&self) -> ConnectionClosing {
        ConnectionClosing(Arc::clone(&self.error))
    }
}
