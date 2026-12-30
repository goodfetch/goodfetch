//! A Download's file, which the engine keeps with its Run until the program
//! saves it (ADRs 0001, 0085 and 0116): `download.save_as` puts the whole
//! file at the program's path or leaves the path as it was. An Attached
//! engine, which runs on the program's machine, writes the path itself
//! through a hidden temporary file beside it, synced, then renamed over it;
//! any other engine writes nothing on its own machine and sends the file in
//! `$/chunk` notifications, one per credit the Client grants, so the SDK
//! writes the path the same way. A Download has no `stream()` and no
//! `path()`: a path on the engine's machine means nothing to the program.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    ProtocolVersion, Reach, Stability, schema_of,
};
use crate::run::RunId;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Default page size for `run.downloads`.
pub const DOWNLOADS_PAGE_DEFAULT: u32 = 50;

/// Maximum page size for `run.downloads`.
pub const DOWNLOADS_PAGE_MAX: u32 = 200;

/// What separates a Download's Run ID from its position in its ID; a
/// position is digits alone, so the last one splits the ID.
const DOWNLOAD_MARK: &str = ".download-";

/// A Download of a Run, named by the engine when it keeps its file:
/// `<run_id>.download-<position>`.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct DownloadId(pub String);

impl DownloadId {
    /// The ID of the Run `run_id`'s file kept at `position`.
    pub fn of(run_id: &RunId, position: u64) -> Self {
        Self(format!("{run_id}{DOWNLOAD_MARK}{position}"))
    }

    /// Its Run and its position, or `None` for a text no engine names a
    /// Download with.
    pub fn split(&self) -> Option<(RunId, u64)> {
        let (run, position) = self.0.rsplit_once(DOWNLOAD_MARK)?;
        if position.is_empty() || !position.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some((RunId::parse(run).ok()?, position.parse().ok()?))
    }
}

/// What `download.save_as` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DownloadSaveAsParams {
    /// The Download.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub download_id: DownloadId,
    /// The program's path, absolute, which an Attached engine writes
    /// itself; any other engine leaves it to the SDK and sends the file's
    /// bytes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
}

/// What `download.save_as` answers once the file is whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadSaved {
    /// The file's size in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: String,
    /// Whether the engine wrote the program's path itself; when not, the
    /// `$/chunk` notifications before this answer carried every byte, and
    /// the SDK writes the path.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub written: bool,
}

/// The lifecycle state of a Run's Download (ADR 0085; #4760).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// The browser is still transferring the download into the Run's staging
    /// folder; `size` and `sha256` remain absent until completion.
    Active,
    /// The complete file is kept content-addressed with the Run and ready for
    /// `download.save_as`.
    Complete,
    /// The browser download failed or was interrupted (for example by a
    /// network error or Checkpoint restore while active).
    Failed,
    /// The download was explicitly cancelled before completion.
    Cancelled,
}

impl DownloadState {
    /// Its canonical `snake_case` storage representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stored state name, returning `None` for unknown strings.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "complete" => Some(Self::Complete),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Summary of one Download tracked by a Run, returned by `run.downloads`
/// without copying the file's bytes (ADR 0085; #4760).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadSummary {
    /// The Run-scoped Download handle ID (`<run_id>.download-<position>`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub download_id: DownloadId,
    /// The Download's stable monotonic position in its Run, from 1.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: u64,
    /// The page that started the download, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: Option<String>,
    /// The file's URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The file name the browser suggested for it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub suggested_filename: String,
    /// Current lifecycle state of this Download.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub state: DownloadState,
    /// Complete file size in bytes; absent until `state` is `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: Option<u64>,
    /// Lowercase hex SHA-256 of the kept file; absent until `state` is
    /// `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: Option<String>,
    /// Why the download failed or was cancelled; absent while `active` or
    /// `complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub failure: Option<String>,
}

/// What `run.downloads` takes: the Run, optional pagination cursor and fixed
/// upper position bound, and page size limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunDownloadsParams {
    /// The Run whose Downloads to list.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Exclusive position cursor: return only Downloads with `position > after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<u64>,
    /// Inclusive upper position bound fixed at the start of a paged scan; when
    /// absent, the engine snapshots the Run's current highest position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub upper_bound: Option<u64>,
    /// Maximum entries returned in this page (default 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200), extend("arrived_in" = "0.1"))]
    pub limit: Option<u32>,
}

/// What `run.downloads` answers: one bounded page of Run-scoped Downloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunDownloadsResult {
    /// Downloads in ascending `position` order up to `upper_bound`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub downloads: Vec<DownloadSummary>,
    /// Cursor to pass as `after` for the next page, when `has_more` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next: Option<u64>,
    /// The inclusive upper position bound this page scanned within.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub upper_bound: u64,
    /// Whether additional Downloads exist within `upper_bound` past `next`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub has_more: bool,
}

/// What `download_failed` details (ADR 0085).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadFailedDetails {
    /// The Download that failed or was cancelled.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub download_id: DownloadId,
    /// Why the download failed, was cancelled, or was interrupted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// A Download that failed in the browser, was cancelled, or was interrupted
/// before completing (ADR 0085).
pub const DOWNLOAD_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "download_failed",
    description: "The browser download failed, was cancelled, or was interrupted before completing, so no complete file is kept with the Run. `download.save_as` raises this without writing to the destination path.",
    group: ErrorGroup::Unavailable,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `download.save_as`.
pub const DOWNLOAD_SAVE_AS: Operation = Operation {
    name: "download.save_as",
    description: "Saves a Download's file, which the engine keeps with its Run, whole or not at all. An Attached engine given the program's path writes it through a hidden temporary file beside it, synced and renamed over it, creating missing folders and replacing a file there; any other engine writes nothing on its own machine and sends the file in `$/chunk` notifications of at most 64 KiB, one per credit granted with `$/credit`, for the SDK to write. Answers the file's size and SHA-256. A download that failed or was cancelled raises `download_failed` without writing to the path. Before replacement, a path that cannot be written raises `path_not_writable` and full or failing storage `file_write_failed`, leaving the path as it was; if folder synchronization fails after replacement, raises `file_write_failed` with `replaced: true` and `durability: \"uncertain\"`.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<DownloadSaveAsParams>,
    result: schema_of::<DownloadSaved>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `run.downloads`.
pub const RUN_DOWNLOADS: Operation = Operation {
    name: "run.downloads",
    description: "Lists a Run's Downloads in bounded pages by stable position, recovering Download IDs, states, known sizes and SHA-256 digests after missed events, Page closure or Checkpoint restoration without copying file bytes. Snapshots `upper_bound` on the first page so concurrent additions do not duplicate or shift later pages; rechecks caller authority on every page.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<RunDownloadsParams>,
    result: schema_of::<RunDownloadsResult>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[DOWNLOAD_SAVE_AS, RUN_DOWNLOADS],
    events: &[],
    handler_requests: &[],
    error_codes: &[DOWNLOAD_FAILED],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests;
