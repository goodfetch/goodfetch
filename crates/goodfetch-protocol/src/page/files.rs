//! Program file uploads and file choosers (ADRs 0056, 0085 and 0099):
//! - `run.upload_file` streams a file's bytes from the Client over the
//!   JSON-RPC connection in `$/upload_chunk` notifications (at most 64 KiB
//!   before Base64 per chunk, under `$/credit` grants from the engine) into
//!   the Run's directory and answers an [`UploadId`] that
//!   `locator.set_input_files` and `file_chooser.set_files` pass to
//!   `DOM.setFileInputFiles`.
//! - `page.file_chooser` is emitted on each `page.on` listener watching
//!   `file_chooser` whenever the page opens a native file chooser dialog
//!   (intercepted while a listener is active).
//! - `file_chooser.set_files` sets the chosen files on that file chooser's
//!   `<input type="file">` as a page Gesture (serialized in arrival order
//!   with the page's other Gestures).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ARRIVED_IN, Acted, PageId};
use crate::catalog::{
    Event, EventClass, Operation, OperationClass, OperationKind, Reach, Stability, StreamInput,
    schema_of,
};
use crate::jsonrpc::RequestId;
use crate::run::RunId;

/// The client -> engine notification carrying one chunk of a file streamed by
/// `run.upload_file` (ADR 0024).
pub const UPLOAD_CHUNK: &str = "$/upload_chunk";

/// How many unread `$/upload_chunk` notifications the engine grants per
/// `run.upload_file` call (16 × 64 KiB = 1 MiB in flight at most).
pub const UPLOAD_CHUNK_CREDITS: u32 = 16;

/// Separator between a Run ID and the upload's sequence number in [`UploadId`].
const UPLOAD_MARK: &str = ".upload-";

/// Separator between a Page ID and the file chooser's sequence number in
/// [`FileChooserId`].
const FILE_CHOOSER_MARK: &str = ".file-chooser-";

/// A file staged in a Run's directory by `run.upload_file`:
/// `<run_id>.upload-<position>`.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct UploadId(pub String);

impl UploadId {
    /// The ID of the Run `run_id`'s upload staged at `position`.
    #[must_use]
    pub fn of(run_id: &RunId, position: u64) -> Self {
        Self(format!("{run_id}{UPLOAD_MARK}{position}"))
    }

    /// Its Run and sequence position, or `None` when malformed.
    #[must_use]
    pub fn split(&self) -> Option<(RunId, u64)> {
        let (run, position) = self.0.rsplit_once(UPLOAD_MARK)?;
        if position.is_empty() || !position.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some((RunId::parse(run).ok()?, position.parse().ok()?))
    }
}

/// A file chooser opened by a page and reported by `page.file_chooser`:
/// `<page_id>.file-chooser-<position>`.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct FileChooserId(pub String);

impl FileChooserId {
    /// The ID of `page_id`'s file chooser opened at `position`.
    #[must_use]
    pub fn of(page_id: &PageId, position: u64) -> Self {
        Self(format!("{}{FILE_CHOOSER_MARK}{position}", page_id.0))
    }

    /// The page that opened this file chooser, or `None` when malformed.
    #[must_use]
    pub fn page_id(&self) -> Option<PageId> {
        let (page, position) = self.0.rsplit_once(FILE_CHOOSER_MARK)?;
        if page.is_empty()
            || position.is_empty()
            || !position.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        Some(PageId(page.to_owned()))
    }
}

/// What `run.upload_file` takes: the live Run, the file name exposed to the
/// page, and optional MIME type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUploadFileParams {
    /// The live Run whose directory holds the uploaded file until the Run is
    /// discarded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The file name exposed on `File.name` (e.g. `"upload.txt"`): one safe
    /// file name with no path separators or traversal parts (ADR 0067).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Optional MIME type for the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mime_type: Option<String>,
}

/// One client -> engine `$/upload_chunk` notification carrying the next bytes
/// of a `run.upload_file` stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadChunkParams {
    /// The `run.upload_file` call's request ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: RequestId,
    /// The chunk's bytes encoded in standard Base64 (RFC 4648), at most
    /// 64 KiB before encoding; may be empty on the final chunk (`end: true`).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub data_base64: String,
    /// `true` on the final chunk of the file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub end: bool,
}

/// What `run.upload_file` answers once every chunk has been written to the
/// Run's directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadedFile {
    /// Handle naming the staged file in the Run's directory, passed in
    /// `InputFile.upload_id` to `locator.set_input_files` or
    /// `file_chooser.set_files`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub upload_id: UploadId,
    /// The file name kept for `File.name`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Total bytes written.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// The SHA-256 of the uploaded bytes in lowercase hexadecimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: String,
}

/// What `page.file_chooser` reports: the page opened a file chooser dialog
/// intercepted while a `page.on` listener watches `file_chooser` (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PageFileChooser {
    /// The page that opened the file chooser.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The file chooser handle ID, passed to `file_chooser.set_files`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub file_chooser_id: FileChooserId,
    /// Whether this file chooser accepts multiple files.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub is_multiple: bool,
}

/// One file passed to `locator.set_input_files` or `file_chooser.set_files`
/// (ADRs 0056 and 0085): pass exactly one of `upload_id` (a file streamed into
/// the Run's directory with `run.upload_file`), `path` (a file on the engine's
/// machine, refused on a Daemon with accounts), or `name` + `content_base64`
/// (an in-memory file).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputFile {
    /// Handle of a file streamed into the Run's directory by `run.upload_file`
    /// (works through any engine: Attached, Daemon, Daemon with accounts or
    /// remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub upload_id: Option<UploadId>,
    /// Path to a file on the engine's machine (allowed only on an engine
    /// without accounts; refused on a Daemon with accounts or an Exposed
    /// Daemon, ADR 0056).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
    /// The file name exposed on `File.name` (e.g. `"report.txt"`), required
    /// for an in-memory file (`content_base64`) and optional to override the
    /// name of a `path` upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: Option<String>,
    /// Optional MIME type metadata (e.g. `"text/plain"`). Chromium's
    /// `DOM.setFileInputFiles` infers `File.type` from the staged file name's
    /// extension rather than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mime_type: Option<String>,
    /// The file's bytes encoded in standard Base64 (RFC 4648) for an in-memory
    /// file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_base64: Option<String>,
}

/// What `file_chooser.set_files` takes: the file chooser from
/// `page.file_chooser` and the files to attach (empty to clear).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileChooserSetFilesParams {
    /// The file chooser handle ID from `page.file_chooser`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub file_chooser_id: FileChooserId,
    /// The files to set on the file chooser's `<input type="file">`; an empty
    /// list clears the selection. Passing more than one file when
    /// `is_multiple` is false fails at once with `target_unsupported`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub files: Vec<InputFile>,
}

/// Playwright's `filechooser` event.
pub const PAGE_FILE_CHOOSER: Event = Event {
    name: "page.file_chooser",
    description: "The page opened a file chooser dialog, intercepted while a `page.on` call listens to `file_chooser`; answer it with `file_chooser.set_files` (ADR 0085).",
    class: EventClass::Lossless,
    payload: schema_of::<PageFileChooser>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `run.upload_file`.
pub const RUN_UPLOAD_FILE: Operation = Operation {
    name: "run.upload_file",
    description: "Streams a file from the program over the JSON-RPC connection into the Run's directory in `$/upload_chunk` notifications of at most 64 KiB before Base64, one per credit granted with `$/credit`, and answers its `upload_id` for `locator.set_input_files` or `file_chooser.set_files` (ADRs 0056 and 0085). Works identically through an Attached engine, a Daemon, a Daemon with accounts or a remote engine.",
    class: OperationClass::Effect,
    kind: OperationKind::Sequence,
    reach: Reach::SdkOnly,
    params: schema_of::<RunUploadFileParams>,
    result: schema_of::<UploadedFile>,
    events: &[],
    cancellable: true,
    input: Some(StreamInput {
        notification: UPLOAD_CHUNK,
        field: "data_base64",
    }),
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `file_chooser.set_files`.
pub const FILE_CHOOSER_SET_FILES: Operation = Operation {
    name: "file_chooser.set_files",
    description: "Sets the files on the `<input type=\"file\">` that opened the file chooser reported by `page.file_chooser`, through `DOM.setFileInputFiles`, serialized as a page Gesture (ADR 0085). Takes streamed `upload_id` handles, in-memory bytes, or (only on an engine without accounts, ADR 0056) a local path. Fails at once with `target_unsupported` when given multiple files for a single-file chooser.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<FileChooserSetFilesParams>,
    result: schema_of::<Acted>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};
