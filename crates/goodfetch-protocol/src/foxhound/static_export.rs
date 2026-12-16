//! Browsable static HTML folder Export from a Foxhound crawl Run's retained
//! captures (ADRs 0003, 0095, 0103 and 0116; spec #4758).
//!
//! `run.export_static` builds a bounded snapshot of authorized retained
//! captures, rewrites links into a collision-safe local namespace, strips
//! active code and automatic network references, records separate source and
//! rewritten SHA-256 hashes alongside a missing-resource report, and either
//! switches `path` directly on an Attached engine or stages the folder for
//! `static_export.save_as`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::run::RunId;

use super::export::ExportId;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// What `run.export_static` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunExportStaticParams {
    /// Run ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// Output folder (Attached); omit to stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
    /// Include assets (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub include_assets: Option<bool>,
    /// Max pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_pages: Option<u64>,
    /// Max bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max_bytes: Option<u64>,
}

/// Kind of dependency listed in a static Export's missing-resource report.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StaticResourceKind {
    /// Linked HTML document.
    Document,
    /// CSS stylesheet.
    Stylesheet,
    /// Image or icon.
    Image,
    /// Removed script reference.
    ScriptStripped,
    /// Frame or embedded document.
    Frame,
    /// Web font.
    Font,
    /// Audio or video media.
    Media,
    /// Any other resource reference.
    Other,
}

/// Why a referenced dependency was omitted or neutralized in the static Export.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StaticMissingReason {
    /// Not present in the Run's bounded capture snapshot.
    NotCaptured,
    /// Capture was excluded by authorization or bounds.
    Unauthorized,
    /// Active code was stripped during sanitization.
    ActiveCodeRemoved,
    /// Automatic network reference was stripped to prevent offline requests.
    ExternalReferenceStripped,
}

/// One exported file inside a static HTML folder, keeping source and rewritten
/// hashes separate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StaticExportedFile {
    /// Canonical captured URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Collision-safe relative path inside the static folder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub local_path: String,
    /// Media type of the captured response.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// Lowercase hex SHA-256 of the original captured body.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_sha256: String,
    /// Lowercase hex SHA-256 of the sanitized, rewritten file written to disk.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rewritten_sha256: String,
    /// Captured redirect source URLs resolved to this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub redirect_from: Vec<String>,
}

/// One missing or neutralized resource referenced by exported documents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StaticMissingResource {
    /// Referenced URL or target.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Relative local paths of exported files that referenced it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub referenced_by: Vec<String>,
    /// Resource kind.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: StaticResourceKind,
    /// Why it was omitted or stripped.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: StaticMissingReason,
}

/// What `run.export_static` answers once the static folder or staged bundle is
/// whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StaticExport {
    /// Export ID passed to `static_export.save_as`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub export_id: ExportId,
    /// Run epoch of the state read for this Export (ADR 0003).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// Highest committed WARC sequence included in the bounded snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub snapshot_sequence: u64,
    /// Number of committed capture files read for the snapshot.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub captured_files: u64,
    /// Relative path to the entry HTML document inside the folder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entry_point: String,
    /// Lowercase hex SHA-256 of `manifest.json`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub manifest_sha256: String,
    /// Total bytes across all files in the static folder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub total_bytes: u64,
    /// Exported pages and assets with distinct source and rewritten hashes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub files: Vec<StaticExportedFile>,
    /// Missing or stripped dependencies reported without fetching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub missing: Vec<StaticMissingResource>,
    /// Whether an Attached engine switched `path` directly.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub written: bool,
}

/// `run.export_static`.
pub const RUN_EXPORT_STATIC: Operation = Operation {
    name: "run.export_static",
    description: "Export a crawl Run's captures to a sanitized offline static HTML folder with hashes and missing report.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<RunExportStaticParams>,
    result: schema_of::<StaticExport>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `static_export.save_as` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StaticExportSaveAsParams {
    /// The static Export ID returned by `run.export_static`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub export_id: ExportId,
    /// Destination directory path, absolute, written directly by an Attached
    /// engine; omit on a Daemon to receive a framed bundle over `$/chunk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
}

/// What `static_export.save_as` answers once the folder is whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StaticExportSaved {
    /// Total bytes across all published files (or streamed bundle bytes).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// Lowercase hex SHA-256 of `manifest.json`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub manifest_sha256: String,
    /// Number of files in the published static folder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub files: u64,
    /// Whether the Attached engine switched `path` directly; when false,
    /// `$/chunk` notifications carried the framed bundle for the SDK to switch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub written: bool,
    /// Run epoch the static Export was written under (ADR 0003).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
}

/// `static_export.save_as`.
pub const STATIC_EXPORT_SAVE_AS: Operation = Operation {
    name: "static_export.save_as",
    description: "Publishes a staged static HTML Export folder whole or not at all (ADR 0116). An Attached engine stages a complete sibling folder and switches `path` directly; any other engine streams a framed bundle in `$/chunk` notifications of at most 64 KiB under `$/credit` for the SDK to stage and switch. Before replacement, bad paths raise `path_not_writable` and storage failures `file_write_failed` with prior output intact; a parent-folder sync failure after switch raises `file_write_failed` with `replaced: true` and `durability: \"uncertain\"`.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<StaticExportSaveAsParams>,
    result: schema_of::<StaticExportSaved>,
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
    operations: &[RUN_EXPORT_STATIC, STATIC_EXPORT_SAVE_AS],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
