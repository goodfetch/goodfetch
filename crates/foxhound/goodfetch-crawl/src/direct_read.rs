//! Direct read (`crawl.read`, spec #4753, #4816): runs one URL as a
//! single-seed code-free crawl with [`ExtractionFollow::None`], refusing
//! `dataset.records: false` before any Run or network traffic begins, then
//! reads the committed `pages` Record and request outcome once without copying
//! format payloads.

use std::collections::BTreeMap;

use goodfetch_engine::run::run_error;
use goodfetch_engine::runs::RunError;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::sqlite_store::has_table;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::foxhound::crawl::{
    CODE_FREE_DATASET, CODE_FREE_LABEL, CrawlExtraction, CrawlStartParams, CrawlStarted,
    ExtractionFollow, RequestSeed, Seed, Seeds,
};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpMethod, NotAddedReason};
use goodfetch_protocol::foxhound::outcomes::CrawlRequestOutcome;
use goodfetch_protocol::foxhound::read::{CrawlReadParams, CrawlReadResult};
use goodfetch_protocol::foxhound::settings::DATASET_RECORDS;
use goodfetch_protocol::page::{
    Asked, Contacts, FormatsRequest, Image, Link, MainContent, MarkdownFormat, Media, Metadata,
    Passages, Table,
};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::settings::{
    SETTING_NOT_APPLICABLE, SettingNotApplicableDetails, SettingsLayer,
};
use rusqlite::{Connection, OptionalExtension as _};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// What `crawl.read` prepared before calling `start_with_options`, carried into
/// [`finish`] once the single-seed Run ends.
pub(crate) struct PreparedRead {
    pub(crate) source_url: String,
    requested_formats: FormatsRequest,
    effective_formats: FormatsRequest,
}

/// Converts [`CrawlReadParams`] into a single-seed code-free
/// [`CrawlStartParams`] with [`ExtractionFollow::None`] and the state needed
/// by [`finish`].
///
/// Requests `metadata` internally so `CrawlReadResult::title` is populated
/// separately from raw `markdown` bytes unless the caller already declared a
/// custom field named `"metadata"`.
pub(crate) fn prepare(params: CrawlReadParams) -> (CrawlStartParams, PreparedRead) {
    let requested_formats = params.formats.unwrap_or_else(|| {
        if params.fields.is_empty() {
            FormatsRequest {
                markdown: Some(MarkdownFormat::Asked(Asked)),
                ..FormatsRequest::default()
            }
        } else {
            FormatsRequest::default()
        }
    });
    let mut effective_formats = requested_formats;
    if effective_formats.metadata.is_none() && !params.fields.by_name().contains_key("metadata") {
        effective_formats.metadata = Some(Asked);
    }
    let source_url = params.url;
    let seed = Seed::Request(RequestSeed {
        url: source_url.clone(),
        label: CODE_FREE_LABEL.to_owned(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::default(),
        headers: BTreeMap::new(),
        secret_headers: BTreeMap::new(),
        body: None,
        key: None,
    });
    let start_params = CrawlStartParams {
        run_id: params.run_id,
        checkpoint: None,
        tags: params.tags,
        seeds: Seeds::new(vec![seed]).expect("invariant: direct read always passes one seed"),
        labels: BTreeMap::new(),
        datasets: Vec::new(),
        extraction: Some(CrawlExtraction {
            formats: effective_formats,
            follow: ExtractionFollow::None,
            fields: params.fields,
        }),
        declaration: None,
        hooks: Vec::new(),
        settings: params.settings,
        project: params.project,
        limits: params.limits,
        timeout: params.timeout,
        recording: params.recording,
        recording_bytes: params.recording_bytes,
        detached: false,
        group_member: None,
        partitions: None,
    };
    (
        start_params,
        PreparedRead {
            source_url,
            requested_formats,
            effective_formats,
        },
    )
}

/// Refuses `crawl.read` before any Run opens or any network request is made
/// when resolved `dataset.records` is `false` (spec #4753, #4816).
///
/// # Errors
///
/// `setting_not_applicable` naming `dataset.records`.
pub(crate) fn require_records_enabled(resolved: &Resolved) -> Result<(), CallError> {
    if resolved.get::<bool>(&DATASET_RECORDS) {
        return Ok(());
    }
    let layer = resolved
        .effective(&DATASET_RECORDS)
        .map_or(SettingsLayer::Run, |effective| effective.layer);
    Err(CallError::new(
        &SETTING_NOT_APPLICABLE,
        format!(
            "`crawl.read` requires `{}` to be enabled so it can commit and return the page's Record in `pages`: enable `{}` or leave it at its default `true`.",
            DATASET_RECORDS.name, DATASET_RECORDS.name
        ),
        &SettingNotApplicableDetails {
            key: DATASET_RECORDS.name.to_owned(),
            layer,
            fix: format!("`{}: true`", DATASET_RECORDS.name),
        },
    ))
}

/// Waits for the single-seed Run `started` to end, reads its committed `pages`
/// Record and outcome in one read transaction, and assembles the flat
/// [`CrawlReadResult`] without cloning large format payloads.
///
/// # Errors
///
/// The engine's Run errors if waiting for or reading the Run fails.
pub(crate) async fn finish(
    prepared: PreparedRead,
    started: CrawlStarted,
    context: &CallContext,
) -> Result<CrawlReadResult, CallError> {
    let run_id = started.started.run_id;
    let seed = started
        .seeds
        .into_iter()
        .next()
        .unwrap_or(Enqueued::NotAdded {
            reason: NotAddedReason::InvalidUrl,
            url: prepared.source_url.clone(),
        });
    let failed = |error: RunError| run_error(error, context);
    let _report = context.runs().ended(run_id.clone()).await.map_err(failed)?;
    let mut reader = context
        .runs()
        .reader(run_id.clone())
        .await
        .map_err(failed)?;
    let (outcome, record_json) = reader.read(read_outcome_and_record).await.map_err(failed)?;
    Ok(assemble(
        run_id,
        prepared.source_url,
        seed,
        outcome,
        record_json,
        prepared.requested_formats,
        prepared.effective_formats,
    ))
}

/// Reads the single crawl request outcome and the committed `pages` Record
/// JSON text in one SQLite read transaction.
fn read_outcome_and_record(
    connection: &Connection,
) -> rusqlite::Result<(Option<CrawlRequestOutcome>, Option<String>)> {
    let transaction = connection.unchecked_transaction()?;
    let outcome = if has_table(&transaction, "outcomes")? {
        let raw: Option<String> = transaction
            .prepare_cached("SELECT outcome FROM outcomes ORDER BY position DESC LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()?;
        raw.map(|text| {
            serde_json::from_str::<CrawlRequestOutcome>(&text).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?
    } else {
        None
    };
    let record_json = if has_table(&transaction, "records")? {
        transaction
            .prepare_cached(
                "SELECT data FROM records WHERE dataset = ?1 ORDER BY number DESC LIMIT 1",
            )?
            .query_row([CODE_FREE_DATASET], |row| row.get::<_, String>(0))
            .optional()?
    } else {
        None
    };
    transaction.finish()?;
    Ok((outcome, record_json))
}

/// Assembles [`CrawlReadResult`] from the single committed `pages` Record JSON
/// (parsed once into a map and moved field-by-field with zero clones of
/// `markdown`/`html`/`text`) and the request outcome.
fn assemble(
    run_id: goodfetch_protocol::run::RunId,
    source_url: String,
    seed: Enqueued,
    outcome: Option<CrawlRequestOutcome>,
    record_json: Option<String>,
    requested: FormatsRequest,
    effective: FormatsRequest,
) -> CrawlReadResult {
    let mut map = record_json
        .and_then(|raw| serde_json::from_str::<Map<String, Value>>(&raw).ok())
        .unwrap_or_default();

    let final_url = take_string(&mut map, "url");
    let base_url = take_string(&mut map, "base_url");
    let status = map
        .remove("status")
        .and_then(|value| value.as_u64())
        .and_then(|code| u16::try_from(code).ok())
        .or_else(|| status_from_outcome(outcome.as_ref()));
    let fetched_at = take_string(&mut map, "fetched_at")
        .and_then(|text| point_in_time::from_rfc3339(&text).ok());

    let main_content = if effective.reads_main_content() {
        take_typed::<MainContent>(&mut map, "main_content")
    } else {
        None
    };
    let markdown = if requested.markdown.is_some() {
        take_string(&mut map, "markdown")
    } else {
        None
    };
    let html = if requested.html.is_some() {
        take_string(&mut map, "html")
    } else {
        None
    };
    let text = if requested.text.is_some() {
        take_string(&mut map, "text")
    } else {
        None
    };
    let links = if requested.links.is_some() {
        take_typed::<Vec<Link>>(&mut map, "links")
    } else {
        None
    };
    let images = if requested.images.is_some() {
        take_typed::<Vec<Image>>(&mut map, "images")
    } else {
        None
    };
    let media = if requested.media.is_some() {
        take_typed::<Vec<Media>>(&mut map, "media")
    } else {
        None
    };
    let tables = if requested.tables.is_some() {
        take_typed::<Vec<Table>>(&mut map, "tables")
    } else {
        None
    };
    let contacts = if requested.contacts.is_some() {
        take_typed::<Contacts>(&mut map, "contacts")
    } else {
        None
    };
    let passages = if requested.passages.is_some() {
        take_typed::<Passages>(&mut map, "passages")
    } else {
        None
    };

    let (title, metadata) = if effective.metadata.is_some() {
        match take_typed::<Metadata>(&mut map, "metadata") {
            Some(meta) if requested.metadata.is_some() => (meta.title.clone(), Some(meta)),
            Some(meta) => (meta.title, None),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    CrawlReadResult {
        run_id,
        source_url,
        final_url,
        base_url,
        status,
        fetched_at,
        title,
        main_content,
        markdown,
        html,
        text,
        links,
        images,
        media,
        tables,
        metadata,
        contacts,
        passages,
        fields: map,
        seed,
        outcome,
    }
}

fn take_string(map: &mut Map<String, Value>, key: &str) -> Option<String> {
    match map.remove(key)? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn take_typed<T: DeserializeOwned>(map: &mut Map<String, Value>, key: &str) -> Option<T> {
    let value = map.remove(key)?;
    if value.is_null() {
        return None;
    }
    serde_json::from_value(value).ok()
}

fn status_from_outcome(outcome: Option<&CrawlRequestOutcome>) -> Option<u16> {
    outcome?
        .errors
        .last()?
        .details
        .get("status")?
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::foxhound::crawl::ExtractionFields;
    use goodfetch_protocol::page::MarkdownContent;
    use goodfetch_protocol::page::passages::{
        ExtractionIdentity, MainContentSource, Passage, PassageKind, PassageRef, RangeUnit,
    };
    use goodfetch_protocol::run::{RunId, Tags};
    use serde_json::json;

    use super::*;

    fn sample_passages() -> Passages {
        let digest = "c".repeat(64);
        let extraction_id = "dom_smoothie@0.15.0:main:retry:v1".to_owned();
        Passages {
            source_sha256: digest.clone(),
            extraction: ExtractionIdentity {
                id: extraction_id.clone(),
                extractor: "dom_smoothie".to_owned(),
                extractor_version: "0.15.0".to_owned(),
                content: MarkdownContent::Main,
                readability: "retry".to_owned(),
                rules_version: "v1".to_owned(),
                clean_up_version: None,
                main_content_source: MainContentSource::Extractor,
            },
            passages: vec![Passage {
                citation: PassageRef {
                    source_sha256: digest,
                    extraction: extraction_id,
                    start: 0,
                    end: 12,
                    unit: RangeUnit::Utf8Bytes,
                    page: None,
                    excerpt: Some("Direct read!".to_owned()),
                },
                kind: PassageKind::Paragraph,
                heading_path: vec!["Docs".to_owned()],
                page: None,
                excerpt: "Direct read!".to_owned(),
                score: None,
            }],
            unavailable_ranges: Vec::new(),
            chunks: Vec::new(),
            budget: None,
        }
    }

    fn direct_read_params(url: &str, formats: FormatsRequest) -> CrawlReadParams {
        CrawlReadParams {
            url: url.to_owned(),
            formats: Some(formats),
            fields: ExtractionFields::default(),
            run_id: None,
            tags: Tags::default(),
            settings: Map::new(),
            project: None,
            limits: Vec::new(),
            timeout: None,
            recording: None,
            recording_bytes: None,
        }
    }

    #[test]
    fn direct_read_prepare_and_assemble_carries_passages_when_requested() {
        let params = direct_read_params(
            "https://example.test/docs",
            FormatsRequest {
                passages: Some(Asked),
                ..FormatsRequest::default()
            },
        );

        let (start, prepared) = prepare(params);
        let extraction = start
            .extraction
            .expect("direct read always configures code-free extraction");
        assert_eq!(extraction.follow, ExtractionFollow::None);
        assert_eq!(extraction.formats.passages, Some(Asked));
        assert_eq!(extraction.formats.metadata, Some(Asked));
        assert_eq!(prepared.requested_formats.passages, Some(Asked));
        assert!(prepared.effective_formats.reads_main_content());

        let expected = sample_passages();
        let metadata = Metadata {
            title: Some("Docs Title".to_owned()),
            description: None,
            canonical: None,
            lang: None,
            open_graph: Vec::new(),
            twitter: Vec::new(),
            json_ld: Vec::new(),
            microdata: Vec::new(),
            meta: BTreeMap::new(),
        };
        let record_json = serde_json::to_string(&json!({
            "url": "https://example.test/docs",
            "base_url": "https://example.test/docs",
            "status": 200,
            "main_content": "found",
            "metadata": metadata,
            "passages": expected,
        }))
        .unwrap();

        let result = assemble(
            RunId::parse("read-passages").unwrap(),
            prepared.source_url,
            Enqueued::Added {
                id: "req-1".to_owned(),
                url: "https://example.test/docs".to_owned(),
            },
            None,
            Some(record_json),
            prepared.requested_formats,
            prepared.effective_formats,
        );

        assert_eq!(result.status, Some(200));
        assert_eq!(result.title.as_deref(), Some("Docs Title"));
        assert_eq!(result.main_content, Some(MainContent::Found));
        assert_eq!(result.passages, Some(expected));
        assert!(result.metadata.is_none());
        assert!(!result.fields.contains_key("passages"));
    }

    #[test]
    fn direct_read_assemble_omits_passages_when_not_requested() {
        let requested = FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            ..FormatsRequest::default()
        };
        let record_json = serde_json::to_string(&json!({
            "url": "https://example.test/docs",
            "markdown": "# Hello",
            "passages": sample_passages(),
        }))
        .unwrap();

        let result = assemble(
            RunId::parse("read-no-passages").unwrap(),
            "https://example.test/docs".to_owned(),
            Enqueued::Added {
                id: "req-1".to_owned(),
                url: "https://example.test/docs".to_owned(),
            },
            None,
            Some(record_json),
            requested,
            requested,
        );

        assert_eq!(result.markdown.as_deref(), Some("# Hello"));
        assert!(result.passages.is_none());
    }

    #[test]
    fn direct_read_prepare_and_assemble_carries_expanded_table_grids() {
        use goodfetch_protocol::page::tables::{
            GridOverflowPolicy, TableCellKind, TableGrid, TableGridOutcome, TableGridSlot,
            TableHeaderRef, TableSection, TableSectionKind, TableSourceCell, TablesFormat,
            TablesOptions,
        };

        let table_opts = TablesOptions {
            expand_grid: true,
            max_rows: Some(64),
            max_cols: Some(16),
            max_area: Some(1024),
            max_header_refs: None,
            max_overlaps: None,
            overflow_policy: Some(GridOverflowPolicy::Refuse),
        };
        let params = direct_read_params(
            "https://example.test/pricing",
            FormatsRequest {
                tables: Some(TablesFormat::Options(table_opts)),
                ..FormatsRequest::default()
            },
        );

        let (start, prepared) = prepare(params);
        let extraction = start
            .extraction
            .expect("direct read always configures code-free extraction");
        assert_eq!(
            extraction.formats.tables,
            Some(TablesFormat::Options(table_opts))
        );
        assert!(!prepared.effective_formats.reads_main_content());

        let expected_table = Table {
            caption: Some("EU Prices".to_owned()),
            header_rows: vec![vec!["Country".to_owned(), "Before Tax".to_owned()]],
            body_rows: vec![vec!["France".to_owned(), "100 EUR".to_owned()]],
            table_index: Some(0),
            parent_table_index: None,
            grid: Some(TableGridOutcome::Expanded {
                grid: TableGrid {
                    row_count: 1,
                    col_count: 1,
                    sections: vec![TableSection {
                        kind: TableSectionKind::Body,
                        start_row: 0,
                        row_count: 1,
                    }],
                    cells: vec![TableSourceCell {
                        id: 0,
                        section: TableSectionKind::Body,
                        section_row_index: 0,
                        source_row_index: 0,
                        source_cell_index: 0,
                        kind: TableCellKind::Data,
                        text: "100 EUR".to_owned(),
                        colspan: 1,
                        rowspan: 1,
                        scope: None,
                        html_id: None,
                        headers_attr: Vec::new(),
                        origin: None,
                        nested_table_indices: Vec::new(),
                    }],
                    rows: vec![vec![TableGridSlot::Occupied {
                        cell_id: 0,
                        is_origin: true,
                        row_offset: 0,
                        col_offset: 0,
                        overlapping_cells: Vec::new(),
                        headers: vec![TableHeaderRef {
                            cell_id: 0,
                            text: "Before Tax".to_owned(),
                        }],
                        column_headers: Vec::new(),
                        row_headers: Vec::new(),
                        explicit_headers: Vec::new(),
                    }]],
                    anomalies: Vec::new(),
                    truncated: None,
                },
            }),
        };

        let record_json = serde_json::to_string(&json!({
            "url": "https://example.test/pricing",
            "base_url": "https://example.test/pricing",
            "status": 200,
            "tables": [expected_table],
        }))
        .unwrap();

        let result = assemble(
            RunId::parse("read-tables").unwrap(),
            prepared.source_url,
            Enqueued::Added {
                id: "req-1".to_owned(),
                url: "https://example.test/pricing".to_owned(),
            },
            None,
            Some(record_json),
            prepared.requested_formats,
            prepared.effective_formats,
        );

        let tables = result.tables.expect("tables decoded");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].table_index, Some(0));
        assert!(matches!(
            tables[0].grid,
            Some(TableGridOutcome::Expanded { .. })
        ));
    }
}
