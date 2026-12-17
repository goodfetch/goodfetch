//! A crawl's Datasets and the Records its handlers push into them (ADRs
//! 0082 and 0103): each Dataset a crawl declares at its start, with its
//! JSON Schema and its key; `crawl_request.push`, a handler context's
//! `push`, which checks one Record or several against their Dataset in one
//! message and stages those that hold with the attempt (ADR 0147); `run.records`, the cursor that reads a Dataset's committed
//! Records from the first, or after a number, following the Run live under
//! its Client's credits, so a reader never slows the crawl; and the Error
//! codes of a declaration or a Record that does not hold. Foxhound's own.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Bound, Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass,
    OperationKind, ProtocolVersion, Reach, Setting, Stability, ValueKind, ValueShape, schema_of,
};
use crate::foxhound::dataset_view::DATASET_PAGE;
pub use crate::foxhound::record::{DatasetRecord, RecordData};
use crate::jsonrpc::RequestId;
use crate::run::RunId;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// One Dataset a crawl declares (ADR 0103): its name, the JSON Schema its
/// Records are checked against, and the top-level fields that identify one
/// Record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatasetDeclaration {
    /// Its name, unique in the crawl.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The JSON Schema its Records are checked against, the side the
    /// program's schema parses from; none takes any JSON object (ADR 0082).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub schema: Option<Value>,
    /// The top-level fields that identify one Record, each one the schema
    /// requires; none when no field does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: Vec<String>,
}

/// What `crawl_request.push` takes: the Records of one push of an
/// attempt into one of its crawl's Datasets, one or several (ADR 0147).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlRequestPushParams {
    /// The crawl's Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The ID of the crawl request whose attempt pushes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub crawl_request_id: String,
    /// The attempt's lease epoch, as `crawl_request.handle` gave it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lease_epoch: u64,
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The Records, at least one, in the order pushed: a Record's position
    /// in this list is how `record_invalid` names it.
    #[schemars(length(min = 1))]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: Vec<RecordData>,
}

/// What `crawl_request.push` answers once every Record is staged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlRequestPushed {}

/// `crawl_request.push`.
pub const CRAWL_REQUEST_PUSH: Operation = Operation {
    name: "crawl_request.push",
    description: "Pushes one Record or several, in one message, into a Dataset the crawl declares from inside a handler's attempt, a handler context's `push`, and answers once they are staged: they commit once with the attempt's other outputs when the handler returns, and are discarded with them when the attempt ends any other way. Each Record is checked first. A push of no Record fails with `invalid_params`. A Dataset the crawl does not declare fails with `dataset_unknown`, and none of the Records is staged. A Record that is no JSON object, has a top-level field whose name starts with `#` (reserved for the engine), fails its Dataset's JSON Schema or lacks one of its key's fields is not staged: its rejection is staged instead, entering the Dataset's rejection table (`run.rejected_records`) if the attempt commits, while the Records that hold are staged and the attempt keeps what it staged before; the call then fails with `record_invalid`, naming each such Record by its position in the list and each of its issues by its path. An attempt that already ended fails with `attempt_ended`.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::SdkOnly,
    params: schema_of::<CrawlRequestPushParams>,
    result: schema_of::<CrawlRequestPushed>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The notification that carries one Record `run.records` sends.
pub const RECORD: &str = "$/record";

/// What `run.records` takes: a crawl's Run, one of its Datasets, and where
/// to start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunRecordsParams {
    /// The crawl's Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The number of the last Record the reader handled: the call starts
    /// after it. Absent, it starts at the Dataset's first Record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: Option<u64>,
    /// The number of the last Record to read, such as the last one
    /// committed when the reader began (`dataset.page`'s `through`): the
    /// call answers once it sent every Record numbered through it, waiting
    /// on a live Run for those not committed yet. Absent, it follows a live
    /// Run until the Run ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub through: Option<u64>,
    /// `true` reads only the Records whose page was read past a Wall,
    /// `false` only the others; absent, every Record (ADR 0052).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub wall: Option<bool>,
    /// `true` reads retained Records fresh; refused with `after`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fresh: bool,
}

/// What `$/record` carries: the next Record a `run.records` call reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordRead {
    /// The id of the `run.records` call.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub id: RequestId,
    /// The Record.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub record: DatasetRecord,
}

/// What `run.records` answers once it sent the last Record: how many it
/// sent, and the number of the last, which a later call's `after` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordsRead {
    /// How many Records it sent.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub count: u64,
    /// The number of the last Record it sent, else the `after` it took, 0
    /// without one.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub last: u64,
}

/// `dataset.page`'s params that ask for the last Record committed to the
/// Dataset `run.records`'s params name, and for no Record's value.
fn last_committed(records: &Value) -> Value {
    json!({
        "run_id": records["run_id"],
        "dataset": records["dataset"],
        "limit": 1,
        "columns": [],
    })
}

/// `run.records`.
pub const RUN_RECORDS: Operation = Operation {
    name: "run.records",
    description: "Streams committed Records of a Dataset in number order from the start or after `after` via `$/record` paced by `$/credit`. Follows a live Run unless bounded by `through`, supports `wall` and `fresh` reads, never slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.",
    class: OperationClass::Read,
    kind: OperationKind::Sequence,
    reach: Reach::AllSurfaces,
    params: schema_of::<RunRecordsParams>,
    result: schema_of::<RecordsRead>,
    events: &[],
    cancellable: true,
    input: None,
    bound: Some(Bound {
        read: &DATASET_PAGE,
        params: last_committed,
        through: "through",
    }),
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// A crawl that declares two Datasets of one name (ADR 0103).
pub const DATASET_DUPLICATE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "dataset_duplicate",
    description: "The crawl declares a second Dataset of a name it already declares, so it was not started. The details name the Dataset. Give each Dataset its own name.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Record pushed into a Dataset the crawl does not declare (ADR 0103).
pub const DATASET_UNKNOWN: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "dataset_unknown",
    description: "A Record was pushed into a Dataset the crawl does not declare, such as another crawl's, so it was not staged; `run.records` read such a Dataset, so nothing was read; or a start under the ID of a Run whose Dataset holds Records no longer declares it, a renamed one included, so the Run did no work and no Record is orphaned. The details name the Dataset and those the crawl declares. Declare the Dataset again, or start a new Run.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Dataset's key on a field its schema does not require (ADR 0103).
pub const DATASET_KEY_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "dataset_key_invalid",
    description: "A Dataset's key names a field that is no top-level field its JSON Schema requires, so a Record could lack it and the crawl was not started (`reason` `not_required`, naming the field); or a start under the ID of a Run changes the key of a Dataset that holds Records, so the Run did no work and a Sink's upsert never mixes two identities (`reason` `changed`, naming both keys). The details name the Dataset. Key a Dataset only by fields its schema requires, and keep its key for the Run's life or start a new Run.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Unread Records vanished before a continuing `run.records` read could observe them (ADR 0103).
pub const DATASET_GAP: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "dataset_gap",
    description: "One or more unread committed Records in the continuing `run.records` range are no longer retained (expired or erased), so the read stopped before skipping past them or claiming completion. The details name the Dataset, the `after` position, and the first remaining retained Record number (`next_retained`) if any. Request a fresh read (`fresh: true` without `after`) to read the currently retained Records without retrying crawl work.",
    group: ErrorGroup::Unavailable,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Record that does not hold for its Dataset (ADRs 0082 and 0103).
pub const RECORD_INVALID: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "record_invalid",
    description: "A Record is no JSON object, has a top-level field whose name starts with `#` (reserved for the engine), fails its Dataset's JSON Schema, or lacks a field of its Dataset's key, so it was not staged. The details name the Dataset and each such Record by its position, from 0, among the Records pushed together, with each of its issues by its path, a JSON Pointer into the Record. An SDK reading `run.records` raises it too when its native parser rejects a Record the engine committed, naming that Record by its `number` and ending the read. Caught in the handler, the attempt keeps its other outputs; escaping it, the request ends `failed` and is not retried, since the same Record fails the same way.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `dataset_duplicate` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetDuplicateDetails {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
}

/// What `dataset_gap` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetGapDetails {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The number the continuing read resumed after.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub after: u64,
    /// The first retained Record number still present after `after`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub next_retained: Option<u64>,
    /// Concrete recovery guidance for starting a fresh read without retrying crawl work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// What `dataset_unknown` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetUnknownDetails {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The names of the Datasets the crawl declares, in order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub declared: Vec<String>,
}

/// What `dataset_key_invalid` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetKeyInvalidDetails {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// Why its key is refused.
    #[serde(flatten)]
    pub refused: KeyRefused,
}

/// Why a Dataset's key is refused, its `reason`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum KeyRefused {
    /// The key names a field that is no top-level field its schema
    /// requires, as the Dataset is declared.
    NotRequired {
        /// That field.
        #[schemars(extend("arrived_in" = "0.1"))]
        field: String,
    },
    /// At a resume, the key of a Dataset that holds Records differs from
    /// the one the Run began with.
    Changed {
        /// The key the crawl declares now.
        #[schemars(extend("arrived_in" = "0.1"))]
        key: Vec<String>,
        /// The key the Run began with.
        #[schemars(extend("arrived_in" = "0.1"))]
        began_with: Vec<String>,
    },
}

/// One way a Record does not hold for its Dataset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordIssue {
    /// Where in the Record, a JSON Pointer: empty for the Record itself.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: String,
    /// What is wrong there.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
}

/// What `record_invalid` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordInvalidDetails {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// Each Record that does not hold, in position order, at least one.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub records: Vec<InvalidRecord>,
    /// The Record's number in its Dataset when an SDK reading it from
    /// `run.records` could not parse it, which `records` then holds at
    /// position 0; absent when a push is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub number: Option<u64>,
}

/// One Record that does not hold for its Dataset, as `record_invalid`
/// names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InvalidRecord {
    /// Its position, from 0, among the Records pushed together.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub position: u64,
    /// Each way it does not hold, at least one.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub issues: Vec<RecordIssue>,
}

/// Per-Dataset settings, as `datasets.<name>.*` (ADR 0016).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatasetSettings {
    /// How long, in milliseconds, the engine keeps committed Records of this
    /// Dataset before deleting them; none by default (nothing is deleted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub retention: Option<u64>,
}

/// Reads `value` as one Dataset's settings entry (`datasets.<name>`).
///
/// # Errors
///
/// What is wrong with the entry, for `setting_invalid`.
pub fn read_dataset_settings(value: &Value) -> Result<DatasetSettings, String> {
    serde_json::from_value(value.clone())
        .map_err(|error| format!("expected a Dataset's settings entry (`retention`): {error}"))
}

impl crate::catalog::SettingJson for DatasetSettings {
    fn into_setting_json(self) -> Value {
        crate::catalog::shape_json(self)
    }
}

/// A value of `datasets`: one Dataset's settings entry.
pub const DATASET_SETTINGS_SHAPE: ValueShape = ValueShape {
    name: "DatasetSettings",
    check: |value| read_dataset_settings(value).map(drop),
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<DatasetSettings>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    examples: || vec![json!({ "retention": 86_400_000 })],
};

fn no_datasets() -> Value {
    json!({})
}

/// `datasets` (`datasets.<name>.retention`, ADR 0016).
pub const DATASETS: Setting = Setting {
    name: "datasets",
    description: "Per-Dataset settings, each by its Dataset's name, as `datasets.<name>.*`: `retention`, how long in milliseconds the engine keeps committed Records of that Dataset before deleting them (none by default: nothing is deleted). Applied when the Run starts and then on a timer task of the Run's tasks, never on a Record's commit or an attempt (ADRs 0016 and 0140). Empty by default. Set on a connection or a crawl's Run; a Label refuses it with `setting_not_applicable`.",
    kind: ValueKind::Map(&ValueKind::Shape(&DATASET_SETTINGS_SHAPE)),
    default: no_datasets,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The module's entries.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[CRAWL_REQUEST_PUSH, RUN_RECORDS],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        DATASET_DUPLICATE,
        DATASET_GAP,
        DATASET_UNKNOWN,
        DATASET_KEY_INVALID,
        RECORD_INVALID,
    ],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[DATASETS],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests;
