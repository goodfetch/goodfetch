//! Direct read (`crawl.read`, spec #4753, #4816): reads one URL directly as a
//! single-seed code-free crawl with `ExtractionFollow::None`, returning its
//! separate metadata, formats, extracted fields and outcome in one round trip
//! without visiting any extracted link. Foxhound's own.

use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{
    Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
};
use crate::foxhound::declaration::ExtractionFields;
use crate::foxhound::frontier::Enqueued;
use crate::foxhound::outcomes::CrawlRequestOutcome;
use crate::page::{
    Contacts, FormatsRequest, Image, Link, MainContent, Media, Metadata, Passages, Table,
};
use crate::point_in_time::PointInTime;
use crate::run::{RUN_ID_PATTERN, Recording, RunId, RunLimit, Tags};
use crate::settings::ProjectSettings;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// What `crawl.read` takes: one URL, optional formats and named fields, and
/// Run-level settings and Limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlReadParams {
    /// The URL to read.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The formats to read from the page, as `page.formats` takes them. When
    /// omitted and `fields` is empty, defaults to Markdown (`markdown: true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub formats: Option<FormatsRequest>,
    /// Named fields read from the page beside its formats, each a CSS selector
    /// or XPath expression with its Value transform. Top-level names starting
    /// with `#` are reserved for the engine and refused before any visit.
    #[serde(default, skip_serializing_if = "ExtractionFields::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: ExtractionFields,
    // ADR 0038 forbids `#[serde(flatten)]` alongside `#[serde(deny_unknown_fields)]` on wire params.
    // jscpd:ignore-start
    /// The Run's ID, as `run.start` takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1", "pattern" = RUN_ID_PATTERN))]
    pub run_id: Option<String>,
    /// The Run's opaque tags.
    #[serde(default, skip_serializing_if = "Tags::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tags: Tags,
    /// The Run's settings, nested by key: the run layer (ADR 0083).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub settings: Map<String, Value>,
    /// The project configuration the Client found, layer 3 (ADR 0083).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub project: Option<ProjectSettings>,
    /// The Run's own Limits, as `run.start` takes them (ADRs 0041 and 0080).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: Vec<RunLimit>,
    // jscpd:ignore-end
    /// How long the Run may last, in milliseconds, at least 1, as
    /// `timeout.run` for this Run (ADR 0080): absent for the setting's value,
    /// `null` for none.
    #[serde(
        default,
        deserialize_with = "crate::settings::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(extend("arrived_in" = "0.1", "setting" = "timeout.run"))]
    pub timeout: Option<Option<u64>>,
    /// The Response recording the read replays or records (ADR 0105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording: Option<Recording>,
    /// The Response recording's bytes in Base64, when the SDK read the file on
    /// the program's machine for `mode: "replay"` (ADR 0105).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recording_bytes: Option<String>,
}

/// What `crawl.read` answers: the Run's ID, the source and final URLs, the
/// response status and read time, the document title kept separate from raw
/// Markdown bytes, each requested format once, any extracted fields, the
/// seed's admission answer and the crawl request's outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrawlReadResult {
    /// The Run's ID, whose `pages` Dataset holds the committed Record when one
    /// was kept.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: RunId,
    /// The URL submitted to `crawl.read`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source_url: String,
    /// The document's URL after policy-permitted redirects; absent when no
    /// document was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub final_url: Option<String>,
    /// The document's base URL, as `page.formats` reports it; absent when no
    /// document was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub base_url: Option<String>,
    /// The HTTP status of the document's response; `null` when unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: Option<u16>,
    /// When the engine read the page, in UTC (RFC 3339); absent when no
    /// document was committed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::point_in_time::nullable"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub fetched_at: Option<SystemTime>,
    /// The document's title, kept separate from raw `markdown` bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub title: Option<String>,
    /// Whether the document has main content, when a main-content format was
    /// requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "MainContent", extend("arrived_in" = "0.1"))]
    pub main_content: Option<MainContent>,
    /// The page's Markdown, unmodified, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub markdown: Option<String>,
    /// The page's HTML, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub html: Option<String>,
    /// The page's main-content text, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub text: Option<String>,
    /// The page's links, when requested; none are visited by `crawl.read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Link>", extend("arrived_in" = "0.1"))]
    pub links: Option<Vec<Link>>,
    /// The page's images, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Image>", extend("arrived_in" = "0.1"))]
    pub images: Option<Vec<Image>>,
    /// The page's media sources, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Media>", extend("arrived_in" = "0.1"))]
    pub media: Option<Vec<Media>>,
    /// The page's tables, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Table>", extend("arrived_in" = "0.1"))]
    pub tables: Option<Vec<Table>>,
    /// The page's metadata, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Metadata", extend("arrived_in" = "0.1"))]
    pub metadata: Option<Metadata>,
    /// The page's contacts, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Contacts", extend("arrived_in" = "0.1"))]
    pub contacts: Option<Contacts>,
    /// Cited passages of the extraction, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Passages", extend("arrived_in" = "0.1"))]
    pub passages: Option<Passages>,
    /// The named fields evaluated on the page, null where absent.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: Map<String, Value>,
    /// The Frontier's answer to the seed URL.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub seed: Enqueued,
    /// How the single crawl request ended; absent when the seed was not
    /// admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: Option<CrawlRequestOutcome>,
}

/// `crawl.read`.
pub const CRAWL_READ: Operation = Operation {
    name: "crawl.read",
    description: "Reads one URL directly as a single-seed code-free crawl without following links, committing its Record to the Run's `pages` Dataset and answering its metadata, requested formats, extracted fields and outcome in one round trip. Refuses `dataset.records: false`, reserved `#`-prefixed top-level fields and invalid XPath expressions before visiting the URL.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<CrawlReadParams>,
    result: schema_of::<CrawlReadResult>,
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
    operations: &[CRAWL_READ],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[],
};
