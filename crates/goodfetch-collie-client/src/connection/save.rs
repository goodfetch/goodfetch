//! Streaming file and folder saves driven by a [`Core`] connection (ADR 0116).

use std::future::IntoFuture;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::page::{BodyHandle, CHUNK, Chunk};
use serde::Serialize;
use serde::de::{DeserializeOwned, Error as _};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::{Core, to_value, typed_params};
use crate::call::{self, Reply};
use crate::error::Error;
use crate::file_saving::{self, FileSaving, FolderSaving};
use crate::rpc::{CallFailure, CallId, Deadline, Heard, Outgoing, OutgoingParams, Sender};
use crate::trace_context;

/// How many `$/chunk` notifications a save takes ahead of those it has
/// written: the credits it grants when its call is sent, then one more for
/// each chunk written.
const CHUNKS_AHEAD: u32 = 16;

impl Core {
    pub(crate) fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.save_with_kind(method, params, path, call, SaveKind::File)
    }

    pub(crate) fn save_folder<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.save_with_kind(method, params, path, call, SaveKind::Folder)
    }

    fn save_with_kind<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
        kind: SaveKind,
    ) -> SaveFile<T> {
        SaveFile {
            core: self.clone(),
            method: method.to_owned(),
            params: typed_params(method, params),
            path: path.to_owned(),
            call: call.to_owned(),
            kind,
            timeout: None,
            reply: PhantomData,
        }
    }

    async fn run_save_call(
        &self,
        sender: &Sender,
        method: Arc<str>,
        params: OutgoingParams,
        deadline: Option<Deadline>,
        saving: &mut Saving,
    ) -> Result<Result<Value, CallFailure>, Error> {
        let (notified, mut heard) = mpsc::channel(CHUNKS_AHEAD as usize + 1);
        let (reply, mut replied) = oneshot::channel();
        saving.id = sender.stream(Outgoing {
            method,
            params,
            timeout: deadline,
            reply,
            notified: Some(notified),
            on_sent: None,
            dispatched: None,
            streams_itself: true,
            resend: true,
        });
        let result = loop {
            tokio::select! {
                biased;
                Some(heard) = heard.recv() => self.hear(heard, saving).await?,
                result = &mut replied => break result.map_err(|_| Error::closed()),
            }
        }?;
        if result.is_ok() {
            while let Ok(heard) = heard.try_recv() {
                self.hear(heard, saving).await?;
            }
        }
        Ok(result)
    }

    async fn saved(
        &self,
        method: String,
        params: Value,
        timeout: Option<Duration>,
        mut saving: Saving,
    ) -> Result<Value, Error> {
        let method_arc: Arc<str> = Arc::from(method);
        let deadline = timeout.map(call::kept_by_client);
        let (call_params, redirect_saved) = if self.0.redirect.is_enabled() {
            let shared = Arc::new(params);
            (
                OutgoingParams::Shared(Arc::clone(&shared)),
                Some((Arc::clone(&method_arc), shared)),
            )
        } else {
            (OutgoingParams::Owned(params), None)
        };
        let mut _redirect_guard = None;
        let result = match self
            .run_save_call(
                &self.0.sender,
                method_arc,
                call_params,
                deadline,
                &mut saving,
            )
            .await?
        {
            Ok(value) => value,
            Err(failure)
                if saving.sink.is_none()
                    && failure.error.code() == ErrorCode::RUN_MOVED
                    && let Some(advertise_url) = failure
                        .error
                        .detail_text("advertise_url")
                        .map(str::to_owned)
                    && let Some((redir_method, shared)) = redirect_saved =>
            {
                let (guard, redirect_deadline) = self
                    .0
                    .redirect
                    .open_channel_for_save(
                        &advertise_url,
                        failure.client_expires_at,
                        timeout,
                        &redir_method,
                        failure.error,
                    )
                    .await?;
                saving.sender = guard.sender().clone();
                let value = self
                    .run_save_call(
                        guard.sender(),
                        redir_method,
                        OutgoingParams::Shared(shared),
                        redirect_deadline,
                        &mut saving,
                    )
                    .await?
                    .map_err(|redirect_failure| redirect_failure.error)?;
                _redirect_guard = Some(guard);
                value
            }
            Err(failure) => return Err(failure.error),
        };
        if result.get("written").and_then(Value::as_bool) != Some(true) {
            self.finish(saving).await?;
        }
        Ok(result)
    }

    async fn hear(&self, heard: Heard, saving: &mut Saving) -> Result<(), Error> {
        match heard {
            Heard::Sent(id) => {
                saving.sender.credit(id, CHUNKS_AHEAD);
                Ok(())
            }
            Heard::Notified { method, params } if method == CHUNK => {
                let bytes = decode_chunk(params)?;
                let (given, path, call, kind, sink) = (
                    saving.given.clone(),
                    saving.path.clone(),
                    saving.call.clone(),
                    saving.kind,
                    saving.sink.take(),
                );
                let sink = self
                    .run_blocking(move || {
                        let mut sink = match sink {
                            Some(sink) => sink,
                            None => SavingSink::create_at(kind, &given, path, &call)?,
                        };
                        sink.write(&bytes)?;
                        Ok(sink)
                    })
                    .await?;
                saving.sink = Some(sink);
                if let Some(id) = saving.id.get() {
                    saving.sender.credit(id, 1);
                }
                Ok(())
            }
            Heard::Notified { .. } => Ok(()),
        }
    }

    async fn finish(&self, mut saving: Saving) -> Result<(), Error> {
        let (given, path, call, kind, sink) = (
            saving.given.clone(),
            saving.path.clone(),
            saving.call.clone(),
            saving.kind,
            saving.sink.take(),
        );
        self.run_blocking(move || {
            let sink = match sink {
                Some(sink) => sink,
                None => SavingSink::create_at(kind, &given, path, &call)?,
            };
            sink.finish()
        })
        .await
    }

    pub(crate) async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.run_blocking(move || {
            let path = PathBuf::from(handle.path);
            let unreadable = |source| Error::body_unreadable(&path, source);
            #[expect(
                clippy::disallowed_methods,
                reason = "a blocking task on the Connection's tracker reads the file"
            )]
            let bytes = std::fs::read(&path).map_err(unreadable)?;
            if u64::try_from(bytes.len()).ok() != Some(handle.size) {
                return Err(unreadable(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the file holds {} bytes where the body has {}",
                        bytes.len(),
                        handle.size
                    ),
                )));
            }
            Ok(bytes)
        })
        .await
    }
}

#[derive(Clone, Copy, Debug)]
enum SaveKind {
    File,
    Folder,
}

#[derive(Debug)]
enum SavingSink {
    File(FileSaving),
    Folder(FolderSaving),
}

impl SavingSink {
    fn create_at(kind: SaveKind, given: &Path, path: PathBuf, call: &str) -> Result<Self, Error> {
        match kind {
            SaveKind::File => FileSaving::create_at(given, path, call).map(Self::File),
            SaveKind::Folder => FolderSaving::create_at(given, &path, call).map(Self::Folder),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::File(file) => file.write(bytes),
            Self::Folder(folder) => folder.write(bytes),
        }
    }

    fn finish(self) -> Result<(), Error> {
        match self {
            Self::File(file) => file.finish(),
            Self::Folder(folder) => folder.finish(),
        }
    }
}

/// The save of a file or folder to the program's path, whose reply reads as
/// `T`. Nothing is sent until it is awaited.
///
/// Awaiting it fails with `path_not_writable` or
/// `file_write_failed` when the Connection cannot write the path,
/// and with whatever the call fails with; none leaves a partial beside the
/// path or changes it before replacement.
///
/// # Cancel safety
///
/// Dropping the future removes the partial it was writing and stops the
/// engine's call with `$/cancel`; the path holds what it held before.
#[must_use = "a save is sent only when it is awaited"]
pub struct SaveFile<T> {
    core: Core,
    method: String,
    params: Result<Value, Error>,
    path: PathBuf,
    call: String,
    kind: SaveKind,
    timeout: Option<Duration>,
    reply: PhantomData<fn() -> T>,
}

impl<T> SaveFile<T> {
    /// Fails the save with `deadline_exceeded` if its reply has not come
    /// within `timeout`, the file it was writing removed.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Waits for the reply as long as the Connection lasts.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }
}

impl<T: DeserializeOwned + Send + 'static> SaveFile<T> {
    /// Sends the save on the Connection's runtime and blocks the calling
    /// thread until the file is saved.
    pub(crate) fn send_blocking(self) -> Result<T, Error> {
        let core = self.core.clone();
        core.wait(self.into_future())
    }
}

impl<T: DeserializeOwned + Send + 'static> IntoFuture for SaveFile<T> {
    type Output = Result<T, Error>;
    type IntoFuture = Reply<T>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            core,
            method,
            params,
            path: given,
            call,
            kind,
            timeout,
            reply: _,
        } = self;
        let trace_context = core.0.sender.trace_context();
        Box::pin(async move {
            let path = file_saving::absolute(&given, &call)?;
            let mut params = params?;
            let Value::Object(fields) = &mut params else {
                return Err(Error::shape(serde_json::Error::custom(
                    "a save's params are an object",
                )));
            };
            if !core.is_daemon() {
                fields.insert("path".to_owned(), to_value(&path)?);
            }
            trace_context::carry(&mut params, trace_context);
            let saving = Saving {
                given,
                path,
                call,
                kind,
                id: CallId::default(),
                sink: None,
                sender: core.0.sender.clone(),
            };
            let result = core.saved(method, params, timeout, saving).await?;
            serde_json::from_value(result).map_err(Error::shape)
        })
    }
}

/// Decodes one `$/chunk` notification's Base64 payload into its bytes.
pub(super) fn decode_chunk(params: Value) -> Result<Vec<u8>, Error> {
    let chunk: Chunk = serde_json::from_value(params).map_err(Error::shape)?;
    BASE64.decode(chunk.data.as_bytes()).map_err(|error| {
        Error::shape(serde_json::Error::custom(format!(
            "a chunk's data is no Base64: {error}"
        )))
    })
}

/// A save under way: the path as given and resolved, the call that writes
/// it, its target kind, its id once admitted and the partial it has started,
/// if any chunk came. The Connection retires the id before delivering a reply.
struct Saving {
    given: PathBuf,
    path: PathBuf,
    call: String,
    kind: SaveKind,
    id: CallId,
    sink: Option<SavingSink>,
    sender: Sender,
}

impl Drop for Saving {
    fn drop(&mut self) {
        self.sender.cancel_call(&self.id);
    }
}
