//! A crawl's Dataset Records (ADRs 0103 and 0123): the raw JSON data a
//! handler pushes ([`RecordData`]), a handler's pushed Record targeting a
//! Dataset ([`PushedRecord`]), and one committed Record as a reader reads it
//! ([`DatasetRecord`]). Shared by `dataset`, `dataset_view`, `crawl` and
//! `hook`. Foxhound's own.

use std::borrow::Cow;
use std::time::SystemTime;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::foxhound::provenance::RecordProvenance;
use crate::point_in_time::PointInTime;

/// A pushed Record's data: the JSON text its program wrote, read where it
/// came, so its fields keep the order the program wrote them in, the
/// columns' order of a table Export, which a parsed [`Value`] sorts
/// (issue 2394). Its schema is any JSON value's.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecordData(Box<RawValue>);

impl RecordData {
    /// `record` written as JSON, its fields in the order it writes them.
    ///
    /// # Errors
    ///
    /// When `record` does not write as JSON.
    pub fn of<T: Serialize + ?Sized>(record: &T) -> Result<Self, serde_json::Error> {
        serde_json::value::to_raw_value(record).map(Self)
    }

    /// Its JSON text, as the program wrote it.
    #[must_use]
    pub fn json(&self) -> &str {
        self.0.get()
    }

    /// Its JSON text, as a borrowed raw value.
    #[must_use]
    pub fn raw(&self) -> &RawValue {
        &self.0
    }

    /// It, read as a [`Value`], whose objects sort their fields.
    #[must_use]
    pub fn value(&self) -> Value {
        let mut deserializer = serde_json::Deserializer::from_str(self.json());
        // Its depth is bounded where it was made: a frame's by framing's,
        // a code-free page's by its structured data's, past `serde_json`'s
        // own limit (issue 2394).
        deserializer.disable_recursion_limit();
        Value::deserialize(&mut deserializer)
            .expect("invariant: a raw JSON value reads as a JSON value")
    }
}

/// Two are equal when their JSON texts are.
impl PartialEq for RecordData {
    fn eq(&self, other: &Self) -> bool {
        self.json() == other.json()
    }
}

impl Eq for RecordData {}

impl JsonSchema for RecordData {
    fn inline_schema() -> bool {
        Value::inline_schema()
    }

    fn schema_name() -> Cow<'static, str> {
        Value::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        Value::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        Value::json_schema(generator)
    }
}

/// One Record a handler pushed into a Dataset (ADR 0103).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushedRecord {
    /// The Dataset's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub dataset: String,
    /// The Record.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub data: RecordData,
}

/// One committed Record of a Dataset, as a reader reads it (ADR 0103).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetRecord {
    /// Its number in its Dataset, from 1, in commit order, with no gaps.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub number: u64,
    /// The Record, as JSON; the program's schema parses it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: Value,
    /// The ID of the crawl request whose attempt committed it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub request_id: String,
    /// That crawl request's URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// When it was committed.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub committed_at: SystemTime,
    /// How it was obtained (ADR 0123's Provenance of a Record).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub provenance: RecordProvenance,
}
