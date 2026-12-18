//! Explicit crawl Dataset staging for CSV/TSV rows and selected XML feed nodes
//! (spec #4755, #4857; ADR 0103).
//!
//! When a Run or Label sets `crawl.feed_dataset`, each successfully handled
//! response whose media type is a supported delimited or XML feed stages one
//! Record per logical row or selected XML node into that declared Dataset,
//! committing atomically with the attempt under its lease while keeping the
//! ordinary URL-keyed `pages` Dataset intact.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use goodfetch_dataset::Datasets;
use goodfetch_engine::CallError;
use goodfetch_engine::settings::Resolved;
use goodfetch_extractor::ConvertError;
use goodfetch_extractor::bounded_io::ExpansionBudget;
use goodfetch_extractor::feeds::{
    FeedKind, FeedNodeSelector, FeedParseOptions, default_feed_limits, parse_feed,
};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::convert::{
    CONVERT_ENCODING_UNRESOLVED, CONVERT_FORMAT_UNSUPPORTED, CONVERT_INPUT_INVALID,
    ConvertEncodingUnresolvedDetails, ConvertFormatUnsupportedDetails, ConvertInputInvalidDetails,
};
use goodfetch_protocol::foxhound::crawl::{
    CODE_FREE_DATASET, CRAWL_FEED_DATASET, CRAWL_FEED_NODE_SELECTOR, LabelDeclaration,
};
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails, RecordData};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{PASSAGE_INVALID, PageId};
use goodfetch_protocol::response_limits::{
    LimitSetting, RESPONSE_LIMIT_EXCEEDED, ResponseLimitExceededDetails,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};
use serde::Serialize;
use serde_json::{Map, Value};

#[cfg(test)]
mod tests;

/// Subkey of `crawl.feed_dataset` inside a nested `crawl` settings object.
const FEED_DATASET_LEAF: &str = "feed_dataset";
/// Subkey of `crawl.feed_node_selector` inside a nested `crawl` settings object.
const FEED_NODE_SELECTOR_LEAF: &str = "feed_node_selector";
/// Prefix object key for nested `crawl.*` settings in a Label or Run settings map.
const CRAWL_PREFIX: &str = "crawl";

/// One logical CSV/TSV row or selected XML feed node ready to be staged into
/// a crawl's declared feed Dataset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedRowInput {
    /// 1-based logical occurrence identity in source order (`1..=N`).
    pub occurrence_index: u64,
    /// 0-based committed source order position (`0..N`).
    pub source_order: u64,
    /// Slash-separated XML element path from root (for example `"catalog/products/product"`),
    /// or `None` for delimited CSV/TSV rows.
    pub node_path: Option<String>,
    /// Structured key-value payload in deterministic key order.
    pub fields: BTreeMap<String, Value>,
}

/// Validated target Dataset and optional XML node selector for feed staging.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedStagingTarget {
    /// Name of the crawl's declared Dataset receiving staged feed Records.
    pub dataset: String,
    /// Optional validated XML element name or root-to-node path selector.
    pub node_selector: Option<String>,
}

/// Attempt context handed to a [`FeedRowSource`] when staging feed rows for a
/// handled feed response.
#[derive(Clone, Debug)]
pub struct FeedStageRequest<'a> {
    /// The crawl Run ID.
    pub run_id: &'a RunId,
    /// The crawl request ID of the handled attempt.
    pub crawl_request_id: &'a str,
    /// The attempt's lease epoch.
    pub lease_epoch: u64,
    /// The Label of the handled crawl request.
    pub label: &'a str,
    /// The served Page ID whose response bytes hold the feed payload.
    pub page_id: &'a PageId,
    /// The final response URL recorded as `parent_url` on each staged Record.
    pub parent_url: &'a str,
    /// The response's raw `Content-Type` header value (including any `charset` parameter).
    pub content_type: &'a str,
    /// Optional encoding label reported on the response.
    pub encoding: Option<&'a str>,
    /// The resolved feed staging target (`dataset` and optional `node_selector`).
    pub target: &'a FeedStagingTarget,
}

/// Callback seam producing logical [`FeedRowInput`] entries for a handled feed
/// response.
pub type FeedRowSource =
    Arc<dyn Fn(&FeedStageRequest<'_>) -> Result<Vec<FeedRowInput>, CallError> + Send + Sync>;

/// Default [`FeedRowSource`] used by `CrawlRuntime::new`: reads raw response
/// bytes from `tiers` for `request.page_id`, parses CSV/TSV/XML feeds once via
/// `goodfetch_extractor::feeds::parse_feed` (`Row::PageDocumentParses == 1`,
/// `Row::PageParses == 0`), and maps each [`goodfetch_extractor::feeds::FeedRowRecord`]
/// to a [`FeedRowInput`].
#[must_use]
pub fn default_feed_row_source(tiers: FetchTiers) -> FeedRowSource {
    Arc::new(move |request: &FeedStageRequest<'_>| {
        let Some((body, forced_encoding, work)) = tiers.own_response_bytes(request.page_id) else {
            return Ok(Vec::new());
        };
        let essence = content_type_essence(request.content_type);
        let header_charset = content_type_charset(request.content_type);
        let declared_charset = header_charset.as_deref().or(request.encoding);
        let xml_selector = match request.target.node_selector.as_deref() {
            Some(raw) => FeedNodeSelector::parse(raw)
                .map_err(|err| map_feed_convert_error(err, request.parent_url))?,
            None => FeedNodeSelector::default(),
        };
        let options = FeedParseOptions {
            xml_selector,
            forced_encoding,
            declared_charset,
            ..FeedParseOptions::default()
        };
        let mut budget = ExpansionBudget::new(default_feed_limits(), body.len());
        let document = parse_feed(&body, &essence, &options, &mut budget, &work)
            .map_err(|err| map_feed_convert_error(err, request.parent_url))?;
        Ok(document
            .records
            .into_iter()
            .map(|row| FeedRowInput {
                occurrence_index: row.occurrence_index,
                source_order: row.source_order,
                node_path: row.node_path,
                fields: row.fields,
            })
            .collect())
    })
}

/// Extracts the lowercase MIME essence (`type/subtype`) from a `Content-Type` header.
fn content_type_essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Extracts an optional `charset=...` parameter from a `Content-Type` header.
fn content_type_charset(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let cleaned = value.trim().trim_matches('"').trim();
        (!cleaned.is_empty()).then(|| cleaned.to_owned())
    })
}

/// Maps a feed parser [`ConvertError`] into a protocol [`CallError`].
fn map_feed_convert_error(error: ConvertError, url: &str) -> CallError {
    match error {
        ConvertError::LimitExceeded { limit, .. } => CallError::new(
            &RESPONSE_LIMIT_EXCEEDED,
            format!("Feed response exceeded the {limit}-byte conversion limit."),
            &ResponseLimitExceededDetails {
                url: url.to_owned(),
                limit,
                setting: LimitSetting::MaxBodySize,
            },
        ),
        ConvertError::EncodingUnresolved { content_type } => CallError::new(
            &CONVERT_ENCODING_UNRESOLVED,
            format!(
                "Could not determine the character encoding of `{content_type}` without guessing."
            ),
            &ConvertEncodingUnresolvedDetails {
                content_type,
                fix: "Set `fetch.encoding` or declare a `charset` parameter on `Content-Type`."
                    .to_owned(),
            },
        ),
        ConvertError::Unsupported {
            content_type,
            reason,
            fix,
        } => CallError::new(
            &CONVERT_FORMAT_UNSUPPORTED,
            fix.clone(),
            &ConvertFormatUnsupportedDetails {
                content_type,
                reason,
                fix,
            },
        ),
        ConvertError::Invalid {
            reason,
            detail,
            fix,
        } => CallError::new(
            &CONVERT_INPUT_INVALID,
            detail.clone(),
            &ConvertInputInvalidDetails {
                reason,
                detail,
                fix,
            },
        ),
        ConvertError::PassageInvalid(details) => {
            CallError::new(&PASSAGE_INVALID, details.message.clone(), &details)
        }
    }
}

/// Returns `true` when `content_type` names a supported CSV, TSV, RSS, Atom, or
/// XML feed media type.
///
/// Delegates directly to `goodfetch_extractor::feeds::FeedKind::from_content_type`
/// so HTML, XHTML, FB2 e-books, and other non-feed responses never invoke the
/// [`FeedRowSource`].
#[must_use]
pub(crate) fn is_feed_content_type(content_type: &str) -> bool {
    let essence = content_type_essence(content_type);
    FeedKind::from_content_type(&essence).is_some()
}

/// Resolved Run-level and per-Label feed staging configuration, validated once
/// when a crawl starts or resumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FeedStagingConfig {
    run_target: Option<FeedStagingTarget>,
    label_targets: BTreeMap<String, Option<FeedStagingTarget>>,
    /// Distinct Dataset names referenced by the Run or any Label (for start-time
    /// `dataset_unknown` validation), recorded with their scope description.
    referenced_datasets: Vec<(String, String)>,
}

impl FeedStagingConfig {
    /// Reads and validates `crawl.feed_dataset` and `crawl.feed_node_selector`
    /// from the Run's resolved settings and each declared Label's settings.
    ///
    /// # Errors
    ///
    /// Returns `setting_invalid` when `crawl.feed_dataset` is not `null` or a
    /// non-empty string, when `crawl.feed_dataset` names `pages`, or when
    /// `crawl.feed_node_selector` is not `null` or a valid XML element name or
    /// slash-separated path.
    pub(crate) fn of(
        labels: &BTreeMap<String, LabelDeclaration>,
        settings: &Resolved,
    ) -> Result<Self, CallError> {
        let run_dataset = parse_feed_dataset(settings.value(&CRAWL_FEED_DATASET), "the Run")?;
        let run_selector =
            parse_feed_node_selector(settings.value(&CRAWL_FEED_NODE_SELECTOR), "the Run")?;

        let mut referenced_datasets = Vec::new();
        if let Some(dataset) = &run_dataset {
            referenced_datasets.push(("the Run".to_owned(), dataset.clone()));
        }

        let run_target = run_dataset.as_ref().map(|dataset| FeedStagingTarget {
            dataset: dataset.clone(),
            node_selector: run_selector.clone(),
        });

        let mut label_targets = BTreeMap::new();
        for (name, declaration) in labels {
            let (raw_dataset, raw_selector) = extract_feed_settings(&declaration.settings);
            if raw_dataset.is_none() && raw_selector.is_none() {
                continue;
            }
            let scope = format!("the Label `{name}`");
            let label_dataset = match raw_dataset {
                Some(value) => Some(parse_feed_dataset(value, &scope)?),
                None => None,
            };
            let label_selector = match raw_selector {
                Some(value) => Some(parse_feed_node_selector(value, &scope)?),
                None => None,
            };
            if let Some(Some(dataset)) = &label_dataset {
                referenced_datasets.push((scope, dataset.clone()));
            }
            let effective_dataset = match label_dataset {
                Some(explicit) => explicit,
                None => run_dataset.clone(),
            };
            let effective_selector = match label_selector {
                Some(explicit) => explicit,
                None => run_selector.clone(),
            };
            let target = effective_dataset.map(|dataset| FeedStagingTarget {
                dataset,
                node_selector: effective_selector,
            });
            label_targets.insert(name.clone(), target);
        }

        Ok(Self {
            run_target,
            label_targets,
            referenced_datasets,
        })
    }

    /// Returns the feed staging target configured for `label`, falling back to
    /// the Run-level target when `label` declares no override.
    pub(crate) fn target_for(&self, label: &str) -> Option<&FeedStagingTarget> {
        match self.label_targets.get(label) {
            Some(target) => target.as_ref(),
            None => self.run_target.as_ref(),
        }
    }

    /// Ensures every Dataset referenced by `crawl.feed_dataset` at the Run or
    /// any Label exists in the crawl's declared `datasets`.
    ///
    /// # Errors
    ///
    /// Returns `dataset_unknown` naming the missing Dataset and the crawl's
    /// declared Datasets.
    pub(crate) fn validate_datasets(&self, datasets: &Datasets) -> Result<(), CallError> {
        if self.referenced_datasets.is_empty() {
            return Ok(());
        }
        let declared: Vec<String> = datasets
            .declarations()
            .iter()
            .map(|declaration| declaration.name.clone())
            .collect();
        for (scope, dataset) in &self.referenced_datasets {
            if !declared.iter().any(|known| known == dataset) {
                return Err(CallError::new(
                    &DATASET_UNKNOWN,
                    format!(
                        "{scope} sets `{}` to `{dataset}`, which this crawl does not declare: declare `{dataset}` in `datasets`, or point `{}` at a declared Dataset.",
                        CRAWL_FEED_DATASET.name, CRAWL_FEED_DATASET.name
                    ),
                    &DatasetUnknownDetails {
                        dataset: dataset.clone(),
                        declared: declared.clone(),
                    },
                ));
            }
        }
        Ok(())
    }
}

/// Collects valid non-`pages` Dataset names referenced by `crawl.feed_dataset`
/// in raw Run `settings` and Label `labels` maps.
///
/// Used by code-free `extraction` starts so user-declared feed Datasets are
/// permitted alongside the auto-declared `pages` Dataset while unrelated
/// Datasets and `"pages"` remain refused with `invalid_params`.
pub(crate) fn referenced_feed_datasets(
    settings: &Map<String, Value>,
    labels: &BTreeMap<String, LabelDeclaration>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut collect = |map: &Map<String, Value>| {
        if let (Some(Value::String(raw)), _) = extract_feed_settings(map) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed != CODE_FREE_DATASET {
                names.insert(trimmed.to_owned());
            }
        }
    };
    collect(settings);
    for declaration in labels.values() {
        collect(&declaration.settings);
    }
    names
}

/// Materializes logical [`FeedRowInput`] rows for `parent_url` into canonical
/// [`RecordData`] entries ready for `crate::push::stage`.
///
/// Each Record carries `parent_url`, `occurrence_index`, `source_order`,
/// optional `node_path` (present for XML nodes, omitted for CSV/TSV rows), and
/// `fields`, preserving adjacent identical rows as distinct occurrences.
///
/// # Errors
///
/// Returns `internal_error` if JSON serialization unexpectedly fails.
pub(crate) fn build_feed_records(
    parent_url: &str,
    rows: &[FeedRowInput],
) -> Result<Vec<RecordData>, CallError> {
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let record = RecordData::of(&FeedStagedRecord {
            parent_url,
            occurrence_index: row.occurrence_index,
            source_order: row.source_order,
            node_path: row.node_path.as_deref(),
            fields: &row.fields,
        })
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("Failed to encode feed staging Record for `{parent_url}`: {error}"),
            )
        })?;
        records.push(record);
    }
    Ok(records)
}

/// Runs `source` for `request`, builds the feed [`RecordData`] entries, and
/// stages them via `stage` (`crate::push::stage`) in one batch under the
/// attempt's lease.
///
/// When `source` produces zero rows, `stage` is skipped completely so no empty
/// push occurs and zero extra work is performed.
///
/// # Errors
///
/// Propagates any [`CallError`] returned by `source`, [`build_feed_records`],
/// or `stage`.
pub(crate) async fn stage_feed_rows<F, Fut>(
    source: &FeedRowSource,
    request: &FeedStageRequest<'_>,
    stage: F,
) -> Result<usize, CallError>
where
    F: FnOnce(String, Vec<RecordData>) -> Fut,
    Fut: Future<Output = Result<(), CallError>>,
{
    let rows = source(request)?;
    if rows.is_empty() {
        return Ok(0);
    }
    let records = build_feed_records(request.parent_url, &rows)?;
    let count = records.len();
    stage(request.target.dataset.clone(), records).await?;
    Ok(count)
}

#[derive(Serialize)]
struct FeedStagedRecord<'a> {
    parent_url: &'a str,
    occurrence_index: u64,
    source_order: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_path: Option<&'a str>,
    fields: &'a BTreeMap<String, Value>,
}

fn extract_feed_settings(map: &Map<String, Value>) -> (Option<&Value>, Option<&Value>) {
    let mut dataset = None;
    let mut selector = None;
    if let Some(crawl) = map.get(CRAWL_PREFIX).and_then(Value::as_object) {
        if let Some(value) = crawl.get(FEED_DATASET_LEAF) {
            dataset = Some(value);
        }
        if let Some(value) = crawl.get(FEED_NODE_SELECTOR_LEAF) {
            selector = Some(value);
        }
    }
    if let Some(value) = map.get(CRAWL_FEED_DATASET.name) {
        dataset = Some(value);
    }
    if let Some(value) = map.get(CRAWL_FEED_NODE_SELECTOR.name) {
        selector = Some(value);
    }
    (dataset, selector)
}

fn parse_feed_dataset(value: &Value, scope: &str) -> Result<Option<String>, CallError> {
    match value {
        Value::Null => Ok(None),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(invalid_setting(
                    CRAWL_FEED_DATASET.name,
                    format!(
                        "{scope} sets `{}` to an empty string.",
                        CRAWL_FEED_DATASET.name
                    ),
                    "must be a non-empty declared Dataset name or `null`".to_owned(),
                    "Supply a declared Dataset name other than `pages`, or `null` to disable feed staging.",
                ));
            }
            if trimmed == CODE_FREE_DATASET {
                return Err(invalid_setting(
                    CRAWL_FEED_DATASET.name,
                    format!(
                        "{scope} sets `{}` to `{CODE_FREE_DATASET}`, which is reserved for the ordinary URL-keyed `{CODE_FREE_DATASET}` Dataset.",
                        CRAWL_FEED_DATASET.name
                    ),
                    format!(
                        "`{CODE_FREE_DATASET}` cannot be used as `{}`",
                        CRAWL_FEED_DATASET.name
                    ),
                    "Declare a dedicated Dataset for staged feed items (for example `feed_items`) and point `crawl.feed_dataset` at it.",
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        other => Err(invalid_setting(
            CRAWL_FEED_DATASET.name,
            format!(
                "{scope} sets `{}` to {other}, which is not a Dataset name string or `null`.",
                CRAWL_FEED_DATASET.name
            ),
            format!("{other} is not a string or `null`"),
            "Supply a declared Dataset name other than `pages`, or `null` to disable feed staging.",
        )),
    }
}

fn parse_feed_node_selector(value: &Value, scope: &str) -> Result<Option<String>, CallError> {
    match value {
        Value::Null => Ok(None),
        Value::String(raw) => validate_xml_node_selector(raw, scope).map(Some),
        other => Err(invalid_setting(
            CRAWL_FEED_NODE_SELECTOR.name,
            format!(
                "{scope} sets `{}` to {other}, which is not an XML selector string or `null`.",
                CRAWL_FEED_NODE_SELECTOR.name
            ),
            format!("{other} is not a string or `null`"),
            "Supply an XML element name such as `item` or a slash-separated path such as `/catalog/product`, or `null`.",
        )),
    }
}

/// Validates an XML feed node selector matching `goodfetch_extractor::feeds::FeedNodeSelector::parse`.
fn validate_xml_node_selector(raw: &str, scope: &str) -> Result<String, CallError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_selector(
            scope,
            "XML feed node selector must not be empty".to_owned(),
        ));
    }
    let body = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if body.is_empty() {
        return Err(invalid_selector(
            scope,
            format!("XML feed node selector `{raw}` contains no element name"),
        ));
    }
    for segment in body.split('/') {
        if segment.is_empty() {
            return Err(invalid_selector(
                scope,
                format!("XML feed node selector `{raw}` contains an empty path segment"),
            ));
        }
        let valid = segment
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
            && !segment.starts_with(':')
            && !segment.ends_with(':')
            && segment.chars().filter(|&ch| ch == ':').count() <= 1;
        if !valid {
            return Err(invalid_selector(
                scope,
                format!("XML feed node selector `{raw}` contains invalid element name `{segment}`"),
            ));
        }
    }
    Ok(trimmed.to_owned())
}

fn invalid_selector(scope: &str, reason: String) -> CallError {
    invalid_setting(
        CRAWL_FEED_NODE_SELECTOR.name,
        format!(
            "{scope} sets invalid `{}`: {reason}.",
            CRAWL_FEED_NODE_SELECTOR.name
        ),
        reason,
        "Supply an XML element name such as `item` or a slash-separated path such as `/catalog/product`.",
    )
}

fn invalid_setting(key: &str, message: String, reason: String, fix: &str) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        message,
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason,
            limit: None,
            fix: Some(fix.to_owned()),
        },
    )
}
