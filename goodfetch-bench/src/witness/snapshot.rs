//! Fixed-snapshot `dataset.page` drainer and independent article-delivery
//! verifier (`#4775`).
//!
//! Reads every committed Record from one pinned snapshot (`through`), detects
//! missing, repeated, or non-advancing continuations without looping, verifies
//! exact identities, multiplicity, independent content markers, and requested
//! format at the consumer, and records delivery lifecycle timings through
//! mandatory close.
//!
//! Size: one concern, the pinned `dataset.page` snapshot drain state machine,
//! extraction/handled/rendered Record parsers, independent article-delivery
//! verifier, and unit tests.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Instant;

use super::raw_visit::trial_http_url;
use goodfetch_test_support::{ArticleAnswer, ArticleAnswers};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use url::Origin;

use crate::adapter::{AdapterItem, AdapterTrialSpec, DeliveryTiming};
use crate::extraction::{
    MIN_ARTICLE_EXTRACTION_F1, MIN_ARTICLE_EXTRACTION_RECALL, PageQualityScore, score_article_page,
};
use crate::schema::MicroError;

/// Protocol maximum Records returned by a single `dataset.page` reply
/// (`crates/goodfetch-protocol/src/foxhound/dataset_view.rs`).
pub const DATASET_PAGE_MAX_LIMIT: u32 = 1_000;

/// Requested consumer output format for extraction trials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionFormat {
    /// Extracted plain main text (`value.text`).
    #[default]
    Text,
    /// Extracted Markdown main content (`value.markdown`).
    Markdown,
}

impl ExtractionFormat {
    /// Canonical wire and report label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Markdown => "markdown",
        }
    }

    /// JSON object passed under `crawl.start`'s `extraction.formats`.
    #[must_use]
    pub fn crawl_formats_json(self) -> Value {
        match self {
            Self::Text => serde_json::json!({ "text": true, "metadata": true }),
            Self::Markdown => serde_json::json!({ "markdown": true, "metadata": true }),
        }
    }

    /// Parses the requested extraction format from `spec.extra["format"]`,
    /// defaulting to [`Self::Text`] when omitted.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if `spec.extra["format"]` is
    /// present but names an unsupported format.
    pub fn from_spec(spec: &AdapterTrialSpec) -> Result<Self, MicroError> {
        let Some(raw) = spec.extra.get("format") else {
            return Ok(Self::Text);
        };
        let Some(name) = raw.as_str() else {
            return Err(MicroError::InvalidArgument(format!(
                "extraction `spec.extra.format` must be a string, got `{raw}`"
            )));
        };
        Self::parse(name)
    }

    /// Parses a format string (`"text"` or `"markdown"`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] on unknown formats.
    pub fn parse(raw: &str) -> Result<Self, MicroError> {
        match raw.trim() {
            "text" => Ok(Self::Text),
            "markdown" => Ok(Self::Markdown),
            other => Err(MicroError::InvalidArgument(format!(
                "unsupported extraction format `{other}` (expected `text` or `markdown`)"
            ))),
        }
    }
}

/// Typed failure modes detected while draining a pinned `dataset.page` snapshot.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotDrainError {
    /// The JSON-RPC reply omitted a required protocol field.
    #[error("dataset.page reply missing required field `{field}`")]
    MissingField {
        /// Missing JSON field path.
        field: &'static str,
    },
    /// The server changed `through` mid-drain instead of honoring the pinned snapshot.
    #[error(
        "dataset.page snapshot upper bound drifted from {expected_through} to {observed_through}"
    )]
    UpperBoundDrifted {
        /// Snapshot upper bound pinned on the first page.
        expected_through: u64,
        /// Divergent upper bound returned on a later page.
        observed_through: u64,
    },
    /// A returned Record had a sequence number past the pinned snapshot upper bound.
    #[error(
        "dataset.page returned record #{record_number} past pinned snapshot through={fixed_through}"
    )]
    RecordPastUpperBound {
        /// Out-of-bounds record number.
        record_number: u64,
        /// Snapshot upper bound pinned on the first page.
        fixed_through: u64,
    },
    /// Record numbers did not strictly increase across or within pages.
    #[error("dataset.page record number {observed} did not advance past {previous}")]
    NonMonotonicRecordNumber {
        /// Last accepted record number.
        previous: u64,
        /// Repeated or regressed record number.
        observed: u64,
    },
    /// A page returned zero Records yet still emitted a continuation cursor.
    #[error("dataset.page returned an empty page with continuation cursor {next}")]
    EmptyPageWithContinuation {
        /// Non-advancing continuation cursor.
        next: u64,
    },
    /// A continuation cursor repeated one that was already followed.
    #[error("dataset.page repeated continuation cursor {cursor}")]
    RepeatedContinuation {
        /// Repeated cursor value.
        cursor: u64,
    },
    /// A continuation cursor failed to advance strictly past the previous cursor.
    #[error("dataset.page continuation cursor {next} did not advance past {previous}")]
    NonAdvancingContinuation {
        /// Previous cursor passed in `after`.
        previous: u64,
        /// Non-advancing cursor returned in `next`.
        next: u64,
    },
    /// The returned continuation cursor did not match the page's final Record number.
    #[error(
        "dataset.page continuation cursor {next} did not match page tail record #{last_record}"
    )]
    ContinuationMismatch {
        /// Cursor returned in `next`.
        next: u64,
        /// Number of the last record on that page.
        last_record: u64,
    },
    /// The continuation cursor exceeded the pinned snapshot upper bound.
    #[error(
        "dataset.page continuation cursor {next} exceeded pinned snapshot through={fixed_through}"
    )]
    ContinuationPastUpperBound {
        /// Cursor returned in `next`.
        next: u64,
        /// Snapshot upper bound pinned on the first page.
        fixed_through: u64,
    },
    /// The reply omitted `next` before reaching the pinned snapshot upper bound.
    #[error(
        "dataset.page omitted continuation cursor at record #{last_seen} before pinned snapshot through={fixed_through}"
    )]
    MissingContinuation {
        /// Last record number received before the stream stopped.
        last_seen: u64,
        /// Snapshot upper bound pinned on the first page.
        fixed_through: u64,
    },
    /// Defensive iteration bound tripped to guarantee loop termination.
    #[error(
        "dataset.page exceeded maximum page bound ({pages_fetched} pages for through={fixed_through})"
    )]
    PageLimitExceeded {
        /// Number of pages fetched before aborting.
        pages_fetched: u64,
        /// Snapshot upper bound pinned on the first page.
        fixed_through: u64,
    },
    /// A Record did not materialize the requested extraction format.
    #[error(
        "record #{record_number} ({url}) missing requested format `{}`",
        format.label()
    )]
    MissingRequestedFormat {
        /// Record sequence number.
        record_number: u64,
        /// Record URL.
        url: String,
        /// Requested output format.
        format: ExtractionFormat,
    },
    /// Underlying RPC or transport error while fetching a page.
    #[error("dataset.page fetch failed: {detail}")]
    FetchFailed {
        /// Transport or RPC error description.
        detail: String,
    },
}

/// Result of draining a complete `dataset.page` snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotDrainOutcome {
    /// All consumed items from the pinned snapshot in commit order.
    pub items: Vec<AdapterItem>,
    /// Pinned upper bound (`through`) captured on page 1 and held across all pages.
    pub fixed_through: u64,
    /// Number of `dataset.page` replies consumed.
    pub pages_read: u64,
    /// Elapsed milliseconds from trial start to first received Record.
    pub first_result_ms: Option<f64>,
    /// Elapsed milliseconds from trial start to last consumed Record.
    pub last_consumed_ms: Option<f64>,
}

impl SnapshotDrainOutcome {
    /// Builds a [`DeliveryTiming`] milestone record once mandatory close finishes.
    #[must_use]
    pub fn into_delivery_timing(&self, close_completed_ms: f64) -> DeliveryTiming {
        DeliveryTiming::from_milestones(
            self.first_result_ms,
            self.last_consumed_ms,
            close_completed_ms,
            self.items.len() as u64,
        )
    }
}

/// Request parameters for the next `dataset.page` call in a pinned snapshot drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotPageRequest {
    /// Cursor of the previous page's final Record (`None` on page 1).
    pub after: Option<u64>,
    /// Pinned snapshot upper bound (`None` on page 1, `Some(fixed_through)` thereafter).
    pub through: Option<u64>,
    /// Page size limit clamped to `1..=DATASET_PAGE_MAX_LIMIT`.
    pub limit: u32,
}

/// Payload interpretation for a pinned `dataset.page` snapshot drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotPayloadMode {
    /// Code-free extraction records carrying a materialized text or markdown body (`#4775`).
    Extraction(ExtractionFormat),
    /// Matched text extraction using the public CSS field list.
    ArticleParagraphs,
    /// Handled crawl records carrying the 20 structured fields pushed by a handler (`#4777`).
    HandledFields,
    /// Rendered crawl records carrying per-page script-execution markers (`#4778`).
    RenderedMarker,
}

/// Pure, zero-lifetime state machine driving a pinned `dataset.page` snapshot
/// drain (`#4775`, `#4777`).
#[derive(Debug)]
pub struct SnapshotDrainState {
    limit: u32,
    payload_mode: SnapshotPayloadMode,
    started: Instant,
    after: Option<u64>,
    fixed_through: Option<u64>,
    last_seen_number: Option<u64>,
    seen_cursors: BTreeSet<u64>,
    items: Vec<AdapterItem>,
    pages_read: u64,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
}

impl SnapshotDrainState {
    /// Starts a new pinned snapshot drain for `requested_format`.
    #[must_use]
    pub fn new(page_limit: u32, requested_format: ExtractionFormat, started: Instant) -> Self {
        Self::with_mode(
            page_limit,
            SnapshotPayloadMode::Extraction(requested_format),
            started,
        )
    }

    /// Starts a new pinned snapshot drain for handled 20-field Dataset Records (`#4777`).
    #[must_use]
    pub fn new_handled(page_limit: u32, started: Instant) -> Self {
        Self::with_mode(page_limit, SnapshotPayloadMode::HandledFields, started)
    }

    /// Starts a new pinned snapshot drain for rendered per-page script markers (`#4778`).
    #[must_use]
    pub fn new_rendered(page_limit: u32, started: Instant) -> Self {
        Self::with_mode(page_limit, SnapshotPayloadMode::RenderedMarker, started)
    }

    pub(crate) fn with_mode(
        page_limit: u32,
        payload_mode: SnapshotPayloadMode,
        started: Instant,
    ) -> Self {
        Self {
            limit: page_limit.clamp(1, DATASET_PAGE_MAX_LIMIT),
            payload_mode,
            started,
            after: None,
            fixed_through: None,
            last_seen_number: None,
            seen_cursors: BTreeSet::new(),
            items: Vec::new(),
            pages_read: 0,
            first_result_ms: None,
            last_consumed_ms: None,
        }
    }

    /// Returns the next `dataset.page` request parameters, enforcing the
    /// defensive upper bound on page count so a broken server cannot loop.
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotDrainError::PageLimitExceeded`] if paging exceeds the
    /// maximum pages needed for the pinned snapshot.
    pub fn next_request(&self) -> Result<SnapshotPageRequest, SnapshotDrainError> {
        if let Some(through) = self.fixed_through {
            let max_pages = through
                .saturating_div(u64::from(self.limit))
                .saturating_add(2);
            if self.pages_read >= max_pages {
                return Err(SnapshotDrainError::PageLimitExceeded {
                    pages_fetched: self.pages_read,
                    fixed_through: through,
                });
            }
        }
        Ok(SnapshotPageRequest {
            after: self.after,
            through: self.fixed_through,
            limit: self.limit,
        })
    }

    /// Validates and consumes one `dataset.page` JSON-RPC reply.
    ///
    /// Returns `Ok(Some(outcome))` when the pinned snapshot is fully drained,
    /// or `Ok(None)` when another page must be fetched via [`Self::next_request`].
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotDrainError`] on any missing, repeated, non-advancing,
    /// or inconsistent continuation, snapshot drift, out-of-bounds record, or
    /// missing requested format.
    pub fn accept_page(
        &mut self,
        resp: &Value,
    ) -> Result<Option<SnapshotDrainOutcome>, SnapshotDrainError> {
        self.pages_read = self.pages_read.saturating_add(1);
        let page = parse_snapshot_page(resp, self.payload_mode)?;
        let pinned_through = if let Some(expected) = self.fixed_through {
            if page.through != expected {
                return Err(SnapshotDrainError::UpperBoundDrifted {
                    expected_through: expected,
                    observed_through: page.through,
                });
            }
            expected
        } else {
            self.fixed_through = Some(page.through);
            page.through
        };

        let mut page_last_number: Option<u64> = None;
        for record in page.records {
            if record.number > pinned_through {
                return Err(SnapshotDrainError::RecordPastUpperBound {
                    record_number: record.number,
                    fixed_through: pinned_through,
                });
            }
            if let Some(prev) = self.last_seen_number
                && record.number <= prev
            {
                return Err(SnapshotDrainError::NonMonotonicRecordNumber {
                    previous: prev,
                    observed: record.number,
                });
            }
            if self.first_result_ms.is_none() {
                self.first_result_ms = Some(self.started.elapsed().as_secs_f64() * 1000.0);
            }
            self.last_seen_number = Some(record.number);
            page_last_number = Some(record.number);
            self.items.push(record.item);
        }

        if page_last_number.is_some() {
            self.last_consumed_ms = Some(self.started.elapsed().as_secs_f64() * 1000.0);
        }

        if let Some(next_cursor) = page.next {
            let Some(tail) = page_last_number else {
                return Err(SnapshotDrainError::EmptyPageWithContinuation { next: next_cursor });
            };
            if !self.seen_cursors.insert(next_cursor) {
                return Err(SnapshotDrainError::RepeatedContinuation {
                    cursor: next_cursor,
                });
            }
            if let Some(prev_after) = self.after
                && next_cursor <= prev_after
            {
                return Err(SnapshotDrainError::NonAdvancingContinuation {
                    previous: prev_after,
                    next: next_cursor,
                });
            }
            if next_cursor > pinned_through {
                return Err(SnapshotDrainError::ContinuationPastUpperBound {
                    next: next_cursor,
                    fixed_through: pinned_through,
                });
            }
            if next_cursor != tail {
                return Err(SnapshotDrainError::ContinuationMismatch {
                    next: next_cursor,
                    last_record: tail,
                });
            }
            self.after = Some(next_cursor);
            Ok(None)
        } else {
            let seen = self.last_seen_number.unwrap_or(0);
            if pinned_through > 0 && seen < pinned_through {
                return Err(SnapshotDrainError::MissingContinuation {
                    last_seen: seen,
                    fixed_through: pinned_through,
                });
            }
            Ok(Some(SnapshotDrainOutcome {
                items: std::mem::take(&mut self.items),
                fixed_through: pinned_through,
                pages_read: self.pages_read,
                first_result_ms: self.first_result_ms,
                last_consumed_ms: self.last_consumed_ms,
            }))
        }
    }
}

/// Drains every committed Record from one pinned `dataset.page` snapshot.
///
/// The first call passes `after = None` and `through = None` and pins the
/// returned `through` upper bound. Every subsequent call passes both
/// `after = Some(prev_next)` and `through = Some(fixed_through)` so commits
/// arriving after page 1 cannot shift the snapshot or cause repeats/skips.
///
/// # Cancel safety
///
/// Dropping the future stops paging after the currently awaited page fetch;
/// no partial state is mutated outside the returned future.
///
/// # Errors
///
/// Returns [`SnapshotDrainError`] on any missing, repeated, non-advancing, or
/// inconsistent continuation, snapshot drift, out-of-bounds record, missing
/// requested format, or transport failure.
pub async fn drain_dataset_snapshot<F, Fut>(
    fetch_page: F,
    page_limit: u32,
    requested_format: ExtractionFormat,
    started: Instant,
) -> Result<SnapshotDrainOutcome, SnapshotDrainError>
where
    F: FnMut(Option<u64>, Option<u64>, u32) -> Fut,
    Fut: Future<Output = Result<Value, MicroError>>,
{
    drain_snapshot_with_state(
        fetch_page,
        SnapshotDrainState::new(page_limit, requested_format, started),
    )
    .await
}

/// Drains every committed handled Record from one pinned `dataset.page`
/// snapshot (`#4775` + `#4777`), supporting multi-page spans past 1,000 items.
///
/// # Cancel safety
///
/// Dropping the future stops paging after the currently awaited page fetch;
/// no partial state is mutated outside the returned future.
///
/// # Errors
///
/// Returns [`SnapshotDrainError`] on any missing, repeated, non-advancing, or
/// inconsistent continuation, snapshot drift, out-of-bounds record, non-object
/// record payload, or transport failure.
pub async fn drain_handled_dataset_snapshot<F, Fut>(
    fetch_page: F,
    page_limit: u32,
    started: Instant,
) -> Result<SnapshotDrainOutcome, SnapshotDrainError>
where
    F: FnMut(Option<u64>, Option<u64>, u32) -> Fut,
    Fut: Future<Output = Result<Value, MicroError>>,
{
    drain_snapshot_with_state(
        fetch_page,
        SnapshotDrainState::new_handled(page_limit, started),
    )
    .await
}

async fn drain_snapshot_with_state<F, Fut>(
    mut fetch_page: F,
    mut state: SnapshotDrainState,
) -> Result<SnapshotDrainOutcome, SnapshotDrainError>
where
    F: FnMut(Option<u64>, Option<u64>, u32) -> Fut,
    Fut: Future<Output = Result<Value, MicroError>>,
{
    loop {
        let req = state.next_request()?;
        let resp = fetch_page(req.after, req.through, req.limit)
            .await
            .map_err(|err| SnapshotDrainError::FetchFailed {
                detail: err.to_string(),
            })?;
        if let Some(outcome) = state.accept_page(&resp)? {
            return Ok(outcome);
        }
    }
}

struct ParsedSnapshotRecord {
    number: u64,
    item: AdapterItem,
}

struct ParsedSnapshotPage {
    through: u64,
    next: Option<u64>,
    records: Vec<ParsedSnapshotRecord>,
}

fn parse_snapshot_page(
    page_resp: &Value,
    payload_mode: SnapshotPayloadMode,
) -> Result<ParsedSnapshotPage, SnapshotDrainError> {
    let result = page_resp
        .get("result")
        .ok_or(SnapshotDrainError::MissingField { field: "result" })?;
    let through =
        result
            .get("through")
            .and_then(Value::as_u64)
            .ok_or(SnapshotDrainError::MissingField {
                field: "result.through",
            })?;
    let next = match result.get("next") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let cursor = val.as_u64().ok_or(SnapshotDrainError::MissingField {
                field: "result.next",
            })?;
            Some(cursor)
        }
    };
    let raw_records = result.get("records").and_then(Value::as_array).ok_or(
        SnapshotDrainError::MissingField {
            field: "result.records",
        },
    )?;

    let mut records = Vec::with_capacity(raw_records.len());
    for rec in raw_records {
        let number =
            rec.get("number")
                .and_then(Value::as_u64)
                .ok_or(SnapshotDrainError::MissingField {
                    field: "result.records[].number",
                })?;
        let url = rec["url"]
            .as_str()
            .or_else(|| rec["value"]["url"].as_str())
            .unwrap_or("")
            .to_owned();
        if url.is_empty() {
            return Err(SnapshotDrainError::MissingField {
                field: "result.records[].url",
            });
        }
        let item = parse_snapshot_record_item(number, url, rec, payload_mode)?;
        records.push(ParsedSnapshotRecord { number, item });
    }

    Ok(ParsedSnapshotPage {
        through,
        next,
        records,
    })
}

fn parse_snapshot_record_item(
    number: u64,
    url: String,
    rec: &Value,
    payload_mode: SnapshotPayloadMode,
) -> Result<AdapterItem, SnapshotDrainError> {
    // DatasetRecord carries the request URL and provenance, but no HTTP
    // status. The site witness independently checks the response for it.
    let status = 0;
    match payload_mode {
        SnapshotPayloadMode::Extraction(requested_format) => {
            let value = &rec["value"];
            article_record(
                number,
                url,
                requested_format,
                value["metadata"]["title"].as_str(),
                value[requested_format.label()].as_str().map(str::to_owned),
            )
        }
        SnapshotPayloadMode::ArticleParagraphs => {
            let value = &rec["value"];
            let fields = value.get("fields").unwrap_or(value);
            article_record(
                number,
                url,
                ExtractionFormat::Text,
                fields["title"].as_str(),
                selected_article_text(fields),
            )
        }
        SnapshotPayloadMode::HandledFields => {
            let Some(value_obj) = rec.get("value").and_then(Value::as_object) else {
                return Err(SnapshotDrainError::MissingField {
                    field: "result.records[].value",
                });
            };
            let title = value_obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let fields: BTreeMap<String, Value> = value_obj
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let bytes = serde_json::to_vec(&fields).map_or(0, |buf| buf.len() as u64);
            Ok(AdapterItem {
                url,
                status,
                title,
                main_text: None,
                format: Some("fields".to_owned()),
                fields: Some(fields),
                script_marker: None,
                rendered_page: None,
                bytes,
            })
        }
        SnapshotPayloadMode::RenderedMarker => {
            let script_marker = rec["value"]["script_marker"]
                .as_str()
                .or_else(|| rec["value"]["fields"]["script_marker"].as_str())
                .map(str::to_owned);
            let observed_viewport = rec["value"]["rendered_viewport"]
                .as_str()
                .or_else(|| rec["value"]["fields"]["rendered_viewport"].as_str())
                .and_then(parse_rendered_viewport);
            let rendered_page = observed_viewport.map(|vp| crate::types::RenderedPageEvidence {
                viewport: Some(vp),
                public_context_marker: rec["value"]["rendered_context"]
                    .as_str()
                    .or_else(|| rec["value"]["fields"]["rendered_context"].as_str())
                    .map(str::to_owned),
                ..crate::types::RenderedPageEvidence::default()
            });
            let bytes = script_marker.as_deref().map_or(0, str::len) as u64;
            Ok(AdapterItem {
                url,
                status,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker,
                rendered_page,
                bytes,
            })
        }
    }
}

pub(crate) fn selected_article_text(fields: &Value) -> Option<String> {
    let paragraphs = fields["paragraphs"].as_array()?;
    let lines = paragraphs
        .iter()
        .map(|text| text.as_str().filter(|s| !s.trim().is_empty()))
        .collect::<Option<Vec<_>>>()?;
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

fn article_record(
    number: u64,
    url: String,
    requested_format: ExtractionFormat,
    title: Option<&str>,
    content: Option<String>,
) -> Result<AdapterItem, SnapshotDrainError> {
    let Some(main_text) = content.filter(|text| !text.trim().is_empty()) else {
        return Err(SnapshotDrainError::MissingRequestedFormat {
            record_number: number,
            url,
            format: requested_format,
        });
    };
    Ok(AdapterItem {
        url,
        status: 0,
        title: title.map(normalize_whitespace),
        bytes: main_text.len() as u64,
        main_text: Some(main_text),
        format: Some(requested_format.label().to_owned()),
        fields: None,
        script_marker: None,
        rendered_page: None,
    })
}

/// Parses a DOM-stamped `"<width>x<height>"` viewport string (`data-rendered-viewport`).
#[must_use]
pub fn parse_rendered_viewport(raw: &str) -> Option<crate::types::ViewportSize> {
    let (w_str, h_str) = raw.trim().split_once('x')?;
    let width: u32 = w_str.trim().parse().ok()?;
    let height: u32 = h_str.trim().parse().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(crate::types::ViewportSize { width, height })
}

/// Independent consumer-side article delivery verdict (`#4775`).
#[derive(Clone, Debug, PartialEq)]
pub struct ArticleDeliveryReport {
    /// Expected number of distinct documents in the controlled graph.
    pub expected_pages: u64,
    /// Number of expected documents verified with exact multiplicity, format,
    /// and independent content markers.
    pub verified_pages: u64,
    /// Number of expected identities observed at least once.
    pub matched_identities: u64,
    /// Expected normalized paths omitted from consumer output.
    pub missing_identities: Vec<String>,
    /// Expected normalized paths delivered more than once (`path -> count`).
    pub duplicate_identities: BTreeMap<String, u64>,
    /// Delivered paths not present in the controlled graph.
    pub unexpected_identities: Vec<String>,
    /// Paths whose delivered format disagreed with the requested format.
    pub format_mismatches: Vec<String>,
    /// Paths whose independent content markers or token recall/F1 failed.
    pub content_failures: Vec<String>,
    /// Paths where Proving ground boilerplate leaked into main content.
    pub boilerplate_leaks: Vec<String>,
    /// Mean token F1 across expected pages.
    pub mean_f1: Option<f64>,
    /// Mean ROUGE-LSum across expected pages.
    pub mean_rouge_lsum: Option<f64>,
    /// Human-readable failure explanation when `ok == false`.
    pub failure_reason: Option<String>,
    /// True only when identities, multiplicity, format, and independent markers all match.
    pub ok: bool,
}

/// Verifies consumer-delivered extraction items against the independent Proving
/// ground [`ArticleAnswers`] graph (`#4775`).
///
/// Rejects any missing identity, duplicate identity (even when total count
/// equals `expected_pages`), unexpected identity, mismatched format, missing
/// unique content marker, failed recall/F1 score, or leaked boilerplate marker.
#[must_use]
pub fn verify_article_delivery(
    items: &[AdapterItem],
    answers: &ArticleAnswers,
    expected_pages: u64,
    expected_format: Option<ExtractionFormat>,
    seed_url: &str,
) -> ArticleDeliveryReport {
    let origin = trial_http_url(seed_url).ok().map(|seed| seed.origin());
    let (delivered_by_path, unexpected_identities) =
        index_delivered_articles(items, answers, origin.as_ref());

    let mut missing_identities = Vec::new();
    let mut duplicate_identities = BTreeMap::new();
    let mut format_mismatches = Vec::new();
    let mut content_failures = Vec::new();
    let mut boilerplate_leaks = Vec::new();
    let mut f1_sum = 0.0_f64;
    let mut rouge_sum = 0.0_f64;
    let mut matched_identities = 0_u64;
    let mut verified_pages = 0_u64;

    for answer in &answers.pages {
        let Some(group) = delivered_by_path.get(&answer.path) else {
            missing_identities.push(answer.path.clone());
            continue;
        };
        matched_identities = matched_identities.saturating_add(1);
        if group.len() > 1 {
            duplicate_identities.insert(answer.path.clone(), group.len() as u64);
        }

        let item = group[0];
        let candidate_text = item.main_text.as_deref().unwrap_or("");
        let score: PageQualityScore = score_article_page(candidate_text, answer);
        f1_sum += score.f1;
        rouge_sum += score.rouge_lsum;

        let format_ok = check_expected_format(item, expected_format);
        if !format_ok {
            format_mismatches.push(format!(
                "{}: expected format `{}`, got `{}`",
                answer.path,
                expected_format.map_or("any", ExtractionFormat::label),
                item.format.as_deref().unwrap_or("missing")
            ));
        }

        let content_ok =
            if let Some(detail) = check_independent_content_markers(item, answer, &score) {
                content_failures.push(detail);
                false
            } else {
                true
            };

        let clean_ok = if let Some(marker) = check_boilerplate_leak(candidate_text, answers) {
            boilerplate_leaks.push(format!("{}: leaked boilerplate `{marker}`", answer.path));
            false
        } else {
            true
        };

        if group.len() == 1 && format_ok && content_ok && clean_ok {
            verified_pages = verified_pages.saturating_add(1);
        }
    }

    let (mean_f1, mean_rouge_lsum) = if answers.pages.is_empty() {
        (None, None)
    } else {
        #[expect(clippy::cast_precision_loss, reason = "answer page count fits in f64")]
        let denom = answers.pages.len() as f64;
        (Some(f1_sum / denom), Some(rouge_sum / denom))
    };

    let ok = answers.pages.len() as u64 == expected_pages
        && missing_identities.is_empty()
        && duplicate_identities.is_empty()
        && unexpected_identities.is_empty()
        && format_mismatches.is_empty()
        && content_failures.is_empty()
        && boilerplate_leaks.is_empty()
        && verified_pages == expected_pages;

    let failure_reason = (!ok).then(|| {
        format_article_delivery_failure(
            expected_pages,
            verified_pages,
            answers.pages.len() as u64,
            &missing_identities,
            &duplicate_identities,
            &unexpected_identities,
            &format_mismatches,
            &content_failures,
            &boilerplate_leaks,
        )
    });

    ArticleDeliveryReport {
        expected_pages,
        verified_pages,
        matched_identities,
        missing_identities,
        duplicate_identities,
        unexpected_identities,
        format_mismatches,
        content_failures,
        boilerplate_leaks,
        mean_f1,
        mean_rouge_lsum,
        failure_reason,
        ok,
    }
}

fn index_delivered_articles<'a>(
    items: &'a [AdapterItem],
    answers: &ArticleAnswers,
    origin: Option<&Origin>,
) -> (BTreeMap<String, Vec<&'a AdapterItem>>, Vec<String>) {
    let expected_paths: BTreeSet<&str> = answers
        .pages
        .iter()
        .map(|page| page.path.as_str())
        .collect();
    let mut delivered_by_path: BTreeMap<String, Vec<&'a AdapterItem>> = BTreeMap::new();
    let mut unexpected_identities: Vec<String> = Vec::new();
    for item in items {
        let Some(norm_path) = normalize_article_identity(&item.url, origin) else {
            unexpected_identities.push(item.url.clone());
            continue;
        };
        if !expected_paths.contains(norm_path.as_str()) {
            unexpected_identities.push(norm_path);
            continue;
        }
        delivered_by_path.entry(norm_path).or_default().push(item);
    }
    (delivered_by_path, unexpected_identities)
}

fn normalize_article_identity(raw_url: &str, origin: Option<&Origin>) -> Option<String> {
    let parsed = trial_http_url(raw_url).ok()?;
    if &parsed.origin() != origin?
        || parsed.host_str() != Some("article.localhost")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let path = parsed.path();
    (!path.is_empty()).then(|| path.to_owned())
}

fn check_expected_format(item: &AdapterItem, expected_format: Option<ExtractionFormat>) -> bool {
    item.format.as_deref().is_some_and(|actual| {
        matches!(actual, "text" | "markdown")
            && expected_format.is_none_or(|expected| actual == expected.label())
    })
}

fn check_independent_content_markers(
    item: &AdapterItem,
    answer: &ArticleAnswer,
    score: &PageQualityScore,
) -> Option<String> {
    let candidate_text = item.main_text.as_deref().unwrap_or("");
    if !matches!(item.status, 0 | 200) {
        return Some(format!(
            "{}: unexpected status {}",
            answer.path, item.status
        ));
    }
    if !score.meets_article_oracle() {
        return Some(format!(
            "{}: recall={:.2} f1={:.2} (min {:.2}/{:.2})",
            answer.path,
            score.recall,
            score.f1,
            MIN_ARTICLE_EXTRACTION_RECALL,
            MIN_ARTICLE_EXTRACTION_F1
        ));
    }
    if !answer.name.is_empty() && !candidate_text.contains(&answer.name) {
        return Some(format!(
            "{}: main content missing independent page name marker `{}`",
            answer.path, answer.name
        ));
    }
    let norm_title = normalize_whitespace(item.title.as_deref().unwrap_or_default());
    let norm_expected = normalize_whitespace(&answer.title);
    if norm_title.is_empty() || norm_title != norm_expected {
        return Some(format!(
            "{}: title `{norm_title}` did not match expected `{norm_expected}`",
            answer.path
        ));
    }
    // A high token score can hide dropped or duplicated sentences. The
    // fixture's body is plain prose, optionally preceded by its heading.
    let body = normalize_whitespace(candidate_text);
    let expected = normalize_whitespace(&answer.paragraphs.join(" "));
    if body != expected
        && body != format!("{} {expected}", answer.name)
        && !(item.format.as_deref() == Some("markdown")
            && body == format!("# {} {expected}", answer.name))
    {
        return Some(format!(
            "{}: body does not match the complete article in order",
            answer.path
        ));
    }
    None
}

fn check_boilerplate_leak<'a>(
    candidate_text: &str,
    answers: &'a ArticleAnswers,
) -> Option<&'a str> {
    answers
        .boilerplate
        .iter()
        .chain(std::iter::once(&answers.ad))
        .find(|marker| !marker.is_empty() && candidate_text.contains(marker.as_str()))
        .map(String::as_str)
}

fn normalize_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[expect(
    clippy::too_many_arguments,
    reason = "failure formatter summarizes every independent verification dimension into one concise diagnostic"
)]
fn format_article_delivery_failure(
    expected_pages: u64,
    verified_pages: u64,
    graph_pages: u64,
    missing: &[String],
    duplicates: &BTreeMap<String, u64>,
    unexpected: &[String],
    format_mismatches: &[String],
    content_failures: &[String],
    boilerplate_leaks: &[String],
) -> String {
    let mut parts = Vec::new();
    if graph_pages != expected_pages {
        parts.push(format!(
            "graph size mismatch ({graph_pages} answers vs {expected_pages} expected)"
        ));
    }
    if !missing.is_empty() {
        let sample = missing
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("missing {} ({sample})", missing.len()));
    }
    if !duplicates.is_empty() {
        let sample = duplicates
            .iter()
            .take(3)
            .map(|(p, c)| format!("{p}x{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("duplicates {} ({sample})", duplicates.len()));
    }
    if !unexpected.is_empty() {
        let sample = unexpected
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("unexpected {} ({sample})", unexpected.len()));
    }
    if !format_mismatches.is_empty() {
        let sample = format_mismatches
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        parts.push(format!("format mismatches ({sample})"));
    }
    if !content_failures.is_empty() {
        let sample = content_failures
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        parts.push(format!("content marker failures ({sample})"));
    }
    if !boilerplate_leaks.is_empty() {
        let sample = boilerplate_leaks
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        parts.push(format!("boilerplate leaks ({sample})"));
    }
    format!(
        "extraction oracle verified {verified_pages}/{expected_pages} article page(s): {}",
        parts.join("; ")
    )
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests supply monotonic Instant::now() clocks to exercise delivery timing milestones"
)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use serde_json::json;

    use super::*;

    type PageCall = (Option<u64>, Option<u64>, u32);

    fn fake_record_json(number: u64, size: u64, format: ExtractionFormat) -> Value {
        let url = format!("http://article.localhost:8080/sites/{size}/{number}");
        let body = format!("Article {number} is piece number {number} of the catalogue.");
        let mut val = json!({
            "url": url,
            "metadata": { "title": format!("Article {number}") },
        });
        match format {
            ExtractionFormat::Text => {
                val["text"] = json!(body);
            }
            ExtractionFormat::Markdown => {
                val["markdown"] = json!(format!("# Article {number}\n\n{body}"));
            }
        }
        json!({
            "number": number,
            "url": url,
            "value": val,
        })
    }

    fn fake_answers(size: u64) -> ArticleAnswers {
        ArticleAnswers {
            pages: (1..=size)
                .map(|n| ArticleAnswer {
                    path: format!("/sites/{size}/{n}"),
                    title: format!("Article {n}"),
                    paragraphs: vec![format!("Article {n} is piece number {n} of the catalogue.")],
                    id: format!("S-{n:07}"),
                    name: format!("Article {n}"),
                    children: Vec::new(),
                })
                .collect(),
            home: goodfetch_test_support::ArticleLink {
                path: format!("/sites/{size}/1"),
                name: "Home".to_owned(),
            },
            boilerplate: vec![
                "Tidewater Supply masthead".to_owned(),
                "Catalogue index navigation".to_owned(),
            ],
            ad: "Sponsored offer".to_owned(),
        }
    }

    #[rstest::rstest]
    #[case::below_limit(999, 1, &[(None, None, 1_000)])]
    #[case::at_limit(1_000, 1, &[(None, None, 1_000)])]
    #[case::one_more(1_001, 2, &[(None, None, 1_000), (Some(1_000), Some(1_001), 1_000)])]
    #[case::two_more(1_002, 2, &[(None, None, 1_000), (Some(1_000), Some(1_002), 1_000)])]
    fn drain_snapshot_crosses_1000_page_boundary_for_999_1000_1001_1002(
        #[case] size: u64,
        #[case] expected_pages_read: u64,
        #[case] expected_calls: &[PageCall],
    ) {
        let rt = crate::bricks::build_runtime("test-snapshot", 1, 1).expect("rt");
        let answers = fake_answers(size);
        let calls: Rc<RefCell<Vec<PageCall>>> = Rc::new(RefCell::new(Vec::new()));
        let calls_ref = Rc::clone(&calls);

        let outcome = rt
            .block_on(drain_dataset_snapshot(
                move |after, through, limit| {
                    calls_ref.borrow_mut().push((after, through, limit));
                    async move {
                        let effective_through = through.unwrap_or(size);
                        let start = after.map_or(1, |a| a + 1);
                        let end = (start + u64::from(limit) - 1).min(effective_through);
                        let recs: Vec<Value> = if start <= end {
                            (start..=end)
                                .map(|n| fake_record_json(n, size, ExtractionFormat::Text))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let next = (end < effective_through).then_some(end);
                        Ok(json!({
                            "result": {
                                "records": recs,
                                "through": effective_through,
                                "next": next,
                            }
                        }))
                    }
                },
                DATASET_PAGE_MAX_LIMIT,
                ExtractionFormat::Text,
                Instant::now(),
            ))
            .expect("drain must succeed");

        assert_eq!(outcome.fixed_through, size);
        assert_eq!(outcome.items.len() as u64, size);
        assert_eq!(outcome.pages_read, expected_pages_read);
        assert_eq!(calls.borrow().as_slice(), expected_calls);
        let report = verify_article_delivery(
            &outcome.items,
            &answers,
            size,
            Some(ExtractionFormat::Text),
            &format!("http://article.localhost:8080/sites/{size}/1"),
        );
        assert!(report.ok, "size {size} failed: {:?}", report.failure_reason);
        assert_eq!(report.verified_pages, size);
    }

    #[test]
    fn drain_snapshot_holds_upper_bound_fixed_when_later_commit_arrives() {
        let rt = crate::bricks::build_runtime("test-fixed-bound", 1, 1).expect("rt");
        let latest_committed = Rc::new(Cell::new(1_002_u64));
        let latest_ref = Rc::clone(&latest_committed);
        let outcome = rt
            .block_on(drain_dataset_snapshot(
                move |after, through, limit| {
                    let latest = Rc::clone(&latest_ref);
                    async move {
                        // Simulate a later commit (#1003) arriving between page 1 and page 2.
                        if after.is_some() {
                            latest.set(1_003);
                        }
                        let bound = through.unwrap_or_else(|| latest.get());
                        let start = after.map_or(1, |a| a + 1);
                        let end = (start + u64::from(limit) - 1).min(bound);
                        let recs: Vec<Value> = (start..=end)
                            .map(|n| fake_record_json(n, 1_002, ExtractionFormat::Markdown))
                            .collect();
                        let next = (end < bound).then_some(end);
                        Ok(json!({
                            "result": {
                                "records": recs,
                                "through": bound,
                                "next": next,
                            }
                        }))
                    }
                },
                DATASET_PAGE_MAX_LIMIT,
                ExtractionFormat::Markdown,
                Instant::now(),
            ))
            .expect("fixed snapshot must ignore commit #1003");
        assert_eq!(outcome.fixed_through, 1_002);
        assert_eq!(outcome.items.len(), 1_002);
        assert!(
            outcome
                .items
                .iter()
                .all(|i| i.format.as_deref() == Some("markdown"))
        );
    }

    #[test]
    fn drain_snapshot_rejects_missing_repeated_and_non_advancing_continuations() {
        let rt = crate::bricks::build_runtime("test-broken-cont", 1, 1).expect("rt");

        // 1. Missing continuation: returns 1..=1000 of through=1001 with next=null.
        let err = rt
            .block_on(drain_dataset_snapshot(
                |_after, _through, _limit| async move {
                    let recs: Vec<Value> = (1..=1_000)
                        .map(|n| fake_record_json(n, 1_001, ExtractionFormat::Text))
                        .collect();
                    Ok(json!({ "result": { "records": recs, "through": 1_001, "next": null } }))
                },
                DATASET_PAGE_MAX_LIMIT,
                ExtractionFormat::Text,
                Instant::now(),
            ))
            .expect_err("missing continuation must fail");
        assert_eq!(
            err,
            SnapshotDrainError::MissingContinuation {
                last_seen: 1_000,
                fixed_through: 1_001,
            }
        );

        // 2. Repeated continuation cursor.
        let err = rt
            .block_on(drain_dataset_snapshot(
                |after, _through, _limit| async move {
                    let recs = if after.is_none() {
                        vec![fake_record_json(1, 3, ExtractionFormat::Text)]
                    } else {
                        vec![fake_record_json(2, 3, ExtractionFormat::Text)]
                    };
                    Ok(json!({ "result": { "records": recs, "through": 3, "next": 1 } }))
                },
                1,
                ExtractionFormat::Text,
                Instant::now(),
            ))
            .expect_err("repeated continuation must fail");
        assert_eq!(err, SnapshotDrainError::RepeatedContinuation { cursor: 1 });

        // 3. Non-advancing continuation on empty page.
        let err = rt
            .block_on(drain_dataset_snapshot(
                |_after, _through, _limit| async move {
                    Ok(json!({ "result": { "records": [], "through": 5, "next": 1 } }))
                },
                1,
                ExtractionFormat::Text,
                Instant::now(),
            ))
            .expect_err("empty page with continuation must fail");
        assert_eq!(
            err,
            SnapshotDrainError::EmptyPageWithContinuation { next: 1 }
        );

        // 4. Drifted snapshot upper bound when server ignores `through`.
        let err = rt
            .block_on(drain_dataset_snapshot(
                |after, _through, _limit| async move {
                    if after.is_none() {
                        Ok(json!({
                            "result": {
                                "records": [fake_record_json(1, 2, ExtractionFormat::Text)],
                                "through": 2,
                                "next": 1,
                            }
                        }))
                    } else {
                        Ok(json!({
                            "result": {
                                "records": [fake_record_json(2, 2, ExtractionFormat::Text)],
                                "through": 3,
                                "next": null,
                            }
                        }))
                    }
                },
                1,
                ExtractionFormat::Text,
                Instant::now(),
            ))
            .expect_err("drifted upper bound must fail");
        assert_eq!(
            err,
            SnapshotDrainError::UpperBoundDrifted {
                expected_through: 2,
                observed_through: 3,
            }
        );
    }

    const ARTICLE_URL: &str = "http://article.localhost:8080/sites/1/1";

    fn drain_one_record(mode: SnapshotPayloadMode, record: &Value) -> AdapterItem {
        let mut drain = SnapshotDrainState::with_mode(1, mode, Instant::now());
        let response = json!({
            "result": { "records": [record], "through": 1, "next": null }
        });
        let outcome = drain
            .accept_page(&response)
            .expect("valid page")
            .expect("complete snapshot");
        let [item] = outcome.items.try_into().expect("one delivered record");
        item
    }

    #[rstest::rstest]
    #[case::text(SnapshotPayloadMode::Extraction(ExtractionFormat::Text))]
    #[case::markdown(SnapshotPayloadMode::Extraction(ExtractionFormat::Markdown))]
    #[case::paragraphs(SnapshotPayloadMode::ArticleParagraphs)]
    #[case::handled(SnapshotPayloadMode::HandledFields)]
    #[case::rendered(SnapshotPayloadMode::RenderedMarker)]
    fn snapshot_records_leave_the_http_status_unknown(#[case] mode: SnapshotPayloadMode) {
        let record = json!({
            "number": 1,
            "url": ARTICLE_URL,
            "value": {
                "metadata": { "title": "Article 1" },
                "title": "Article 1",
                "text": "First paragraph.",
                "markdown": "# Article 1\n\nFirst paragraph.",
                "paragraphs": ["First paragraph."],
                "script_marker": "executed"
            }
        });

        let item = drain_one_record(mode, &record);

        assert_eq!(item.url, ARTICLE_URL);
        assert_eq!(item.status, 0);
    }

    fn text_article() -> AdapterItem {
        drain_one_record(
            SnapshotPayloadMode::Extraction(ExtractionFormat::Text),
            &fake_record_json(1, 1, ExtractionFormat::Text),
        )
    }

    #[rstest::rstest]
    #[case::complete(text_article(), true, 1)]
    #[case::other_origin(AdapterItem {
        url: "http://article.localhost:18080/sites/1/1".into(),
        ..text_article()
    }, false, 0)]
    #[case::missing_title(AdapterItem { title: None, ..text_article() }, false, 0)]
    #[case::missing_format(AdapterItem { format: None, ..text_article() }, false, 0)]
    #[case::advertisement(AdapterItem {
        main_text: Some("Article 1 is piece number 1 of the catalogue. Sponsored offer".into()),
        ..text_article()
    }, false, 0)]
    #[case::failed_request(AdapterItem { status: 503, ..text_article() }, false, 0)]
    #[case::unexpected_query(AdapterItem {
        url: "http://article.localhost:8080/sites/1/1?wrong=1".into(),
        ..text_article()
    }, false, 0)]
    fn article_delivery_requires_the_original_url_title_format_and_clean_text(
        #[case] item: AdapterItem,
        #[case] ok: bool,
        #[case] verified: u64,
    ) {
        let verdict = verify_article_delivery(&[item], &fake_answers(1), 1, None, ARTICLE_URL);

        assert_eq!(verdict.ok, ok, "{verdict:?}");
        assert_eq!(verdict.verified_pages, verified);
    }

    #[test]
    fn article_delivery_requires_the_last_paragraph_even_at_high_recall() {
        let mut answers = fake_answers(1);
        answers.pages[0].paragraphs.push("End.".into());

        let verdict = verify_article_delivery(
            &[text_article()],
            &answers,
            1,
            Some(ExtractionFormat::Text),
            ARTICLE_URL,
        );

        assert!(!verdict.ok);
        assert_eq!(verdict.verified_pages, 0);
        assert_eq!(verdict.content_failures.len(), 1);
    }

    fn five_articles(format: Option<&str>) -> Vec<AdapterItem> {
        (1..=5)
            .map(|n| AdapterItem {
                url: format!("http://article.localhost:8080/sites/5/{n}"),
                status: 200,
                title: Some(format!("Article {n}")),
                main_text: Some(format!("Article {n} is piece number {n} of the catalogue.")),
                format: format.map(str::to_owned),
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 48,
            })
            .collect()
    }

    #[test]
    fn duplicate_article_cannot_replace_a_missing_identity_at_the_same_total() {
        let mut items = five_articles(Some("text"));
        items[4] = items[0].clone();

        let report = verify_article_delivery(
            &items,
            &fake_answers(5),
            5,
            Some(ExtractionFormat::Text),
            "http://article.localhost:8080/sites/5/1",
        );

        assert!(!report.ok);
        assert_eq!(report.missing_identities, vec!["/sites/5/5"]);
        assert_eq!(report.duplicate_identities.get("/sites/5/1"), Some(&2));
        assert_eq!(report.verified_pages, 3);
    }

    #[rstest::rstest]
    #[case::wrong_format(Some("text"))]
    #[case::missing_format(None)]
    fn requested_markdown_rejects_every_article_without_that_format(#[case] format: Option<&str>) {
        let items = five_articles(format);

        let report = verify_article_delivery(
            &items,
            &fake_answers(5),
            5,
            Some(ExtractionFormat::Markdown),
            "http://article.localhost:8080/sites/5/1",
        );

        assert!(!report.ok);
        assert_eq!(report.format_mismatches.len(), 5);
        assert_eq!(report.verified_pages, 0);
        assert_eq!(report.content_failures, Vec::<String>::new());
    }
}
