//! Unified served `Page formats` orchestration for both read-ahead
//! ([`ServedFormatsReader`], invoked during Page analysis on a copy of the
//! untouched tree, issue 2189) and on-demand (`Pages::served_formats`) reads.
//! Both paths share one preparation, document assembly, `Extractor` selection,
//! `ShareMeasure` Provenance gating, Clean-up execution, `removed_fields`
//! recording, and Provenance publication policy behind the [`ServedFormatsAhead`]
//! and [`FormatsReadAhead`] seams `page_value` names (ADR 0126).

use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, ParsedHtml};
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_extractor::{BuiltIn, Chosen, Serialization};
use goodfetch_protocol::page::{
    FormatsRequest, PageFormats, PageId, PassageInvalidDetails, PassageRef, PassageSelection,
};
use serde_json::Value;

use super::clean_up::{self, FormatsRead, ReadRequest, ShareMeasure};
use crate::browser_run::BrowserRun;
use crate::cdp::SerializedDocument;
use crate::extractor;
use crate::interception::{Cosmetic, Interception};
use crate::page_value::{
    FormatsReadAhead, RemovedFields, ServedDocument, ServedDocumentSlice, ServedFormatsAhead,
};
use crate::sessions::{self, interception_run};
use crate::trace;

/// How the formats of a Run's served documents are read, both ahead during
/// Page analysis and on demand: the request, the main-content step, the
/// share's measure (when `provenance.log` is on) and the cosmetic rules.
pub(crate) struct ServedFormatsReader {
    request: FormatsRequest,
    extractor: Chosen,
    measure: Option<ShareMeasure>,
    cosmetic: Option<Cosmetic>,
}

/// The formats a [`ServedFormatsReader`] read of one served document, and
/// what its rules did, which `page.formats` answers a call asking for the
/// same request with.
pub(crate) struct ServedFormats {
    request: FormatsRequest,
    formats: PageFormats,
    read: Option<FormatsRead>,
}

impl ServedFormatsReader {
    /// Prepares a read-ahead [`ServedFormatsReader`] for `run`'s served
    /// documents, loading cosmetic rules once unless `request` reads nothing
    /// of the page (#2573).
    pub(crate) async fn prepare_ahead(
        interception: &Interception,
        run: &BrowserRun,
        request: FormatsRequest,
        label: Option<BuiltIn>,
    ) -> Self {
        Self::prepare(
            interception,
            run,
            request,
            label,
            clean_up::reads_nothing(&request),
        )
        .await
    }

    /// Prepares a [`ServedFormatsReader`] for `run`, skipping Filter list
    /// loading when `skip_cosmetic` holds (`reads_nothing` with no passage
    /// resolution or selection).
    async fn prepare(
        interception: &Interception,
        run: &BrowserRun,
        request: FormatsRequest,
        label: Option<BuiltIn>,
        skip_cosmetic: bool,
    ) -> Self {
        let cosmetic = if skip_cosmetic {
            None
        } else {
            interception.served_cosmetic(&interception_run(run)).await
        };
        Self::of(
            &run.identity,
            run.trace.logs_provenance(),
            request,
            label,
            cosmetic,
        )
    }

    /// The reader of the formats `request` names of `run`'s served
    /// documents, read with `label`, their Label's `content.extractor`, and
    /// `cosmetic`, the Run's cosmetic rules for them. When `logs_provenance`
    /// is false, share measurement and Provenance capture are skipped while
    /// cosmetic removal and `removed_fields` tracking stay active.
    fn of(
        run: &RunIdentity,
        logs_provenance: bool,
        request: FormatsRequest,
        label: Option<BuiltIn>,
        cosmetic: Option<Cosmetic>,
    ) -> Self {
        let resolved = run.settings().map(RunSettings::resolved);
        Self {
            request,
            extractor: extractor::served(resolved, label),
            measure: logs_provenance.then(|| ShareMeasure::of(resolved)),
            cosmetic,
        }
    }

    /// Executes this prepared reader against `document` (using `kept` when
    /// available so no re-parse runs), optionally resolving a [`PassageRef`]
    /// or applying [`PassageSelection`].
    fn execute(
        &self,
        document: &SerializedDocument,
        kept: Option<&ParsedHtml>,
        work: &CountedWork,
        resolve: Option<&PassageRef>,
        selection: Option<&PassageSelection>,
    ) -> Result<ServedFormats, PassageInvalidDetails> {
        let (formats, read) = clean_up::read_with_options(
            ReadRequest {
                document,
                kept,
                serialization: Serialization::Served,
                request: self.request,
                extractor: self.extractor.extractor(),
                measure: self.measure,
                cosmetic: self.cosmetic.as_ref(),
                hidden: &[],
                work,
            },
            resolve,
            selection,
        )?;
        Ok(ServedFormats {
            request: self.request,
            formats,
            read,
        })
    }
}

/// Assembles the [`SerializedDocument`] passed to `clean_up` from a borrowed
/// served-document slice.
fn assemble_document(slice: ServedDocumentSlice<'_>) -> SerializedDocument {
    SerializedDocument {
        html: slice.html.clone(),
        url: slice.url.as_str().to_owned(),
        base_url: slice.base_url.as_str().to_owned(),
    }
}

/// Records `removed_fields` on `served` and, when `provenance.log` is enabled,
/// writes the read's `formats` Provenance entry. Shared by read-ahead hits and
/// on-demand reads so publication behavior cannot diverge.
async fn publish(served: &ServedDocument, page_id: &PageId, outcome: &dyn FormatsReadAhead) {
    served.removed_fields.record(outcome.removed_fields());
    if served.run.trace.logs_provenance()
        && let Some(entry) = outcome.entry(page_id)
    {
        trace::provenance(&served.run.trace, entry).await;
    }
}

/// Reads `request` from a fetch-tier `served` document, answering from
/// read-ahead formats when they match (with `resolve` and `selection` absent),
/// or executing on demand through the same [`ServedFormatsReader`] policy and
/// recording `removed_fields` and Provenance through [`publish`].
pub(crate) async fn read(
    interception: &Interception,
    page_id: &PageId,
    request: FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    served: &ServedDocument,
) -> Result<PageFormats, CallError> {
    // Formats read ahead in the document's hand-off answer a call asking for
    // them (issue 2189).
    if resolve.is_none()
        && selection.is_none()
        && let Some(ahead) = &served.formats
        && let Some(formats) = ahead.answers(request)
    {
        publish(served, page_id, ahead.as_ref()).await;
        return Ok(formats.clone());
    }
    let reads_nothing =
        clean_up::reads_nothing(&request) && resolve.is_none() && selection.is_none();
    let reader = ServedFormatsReader::prepare(
        interception,
        &served.run,
        request,
        served.extractor,
        reads_nothing,
    )
    .await;
    let document = assemble_document(ServedDocumentSlice {
        html: &served.html,
        url: &served.url,
        base_url: &served.base_url,
    });
    let identity = &served.run.identity;
    let work = identity.metrics().counted_work().clone();
    let resolve_owned = resolve.cloned();
    let selection_owned = selection.cloned();
    let run_read = move |kept: Option<&ParsedHtml>| {
        reader.execute(
            &document,
            kept,
            &work,
            resolve_owned.as_ref(),
            selection_owned.as_ref(),
        )
    };
    // A page whose handler's reads keep its untouched tree reads a copy of it,
    // on its owner (ADR 0138); any other parses it.
    let read_result = match &served.tree {
        // A request that reads nothing of the page needs no tree and no
        // blocking thread (issue 2189).
        _ if reads_nothing => run_read(None),
        // Its tree is gone only as its Run stops, or after a read of it
        // panicked.
        Some(tree) => tree
            .read(move |kept| run_read(Some(kept)))
            .await
            .ok_or_else(|| sessions::page_closed(page_id))?,
        None => {
            let counted = identity.metrics().counted_work();
            identity
                .owner()
                .analysis(counted, move || run_read(None))
                .await
        }
    };
    let outcome = read_result.map_err(|details| super::passage_invalid_error(&details))?;
    publish(served, page_id, &outcome).await;
    Ok(outcome.formats)
}

impl ServedFormatsAhead for ServedFormatsReader {
    fn read(
        &self,
        slice: ServedDocumentSlice<'_>,
        kept: Option<&ParsedHtml>,
        work: &CountedWork,
    ) -> Arc<dyn FormatsReadAhead> {
        let document = assemble_document(slice);
        let outcome = self
            .execute(&document, kept, work, None, None)
            .expect("invariant: read-ahead without resolve cannot fail passage resolution");
        Arc::new(outcome)
    }
}

impl FormatsReadAhead for ServedFormats {
    fn answers(&self, request: FormatsRequest) -> Option<&PageFormats> {
        (self.request == request).then_some(&self.formats)
    }

    fn entry(&self, page_id: &PageId) -> Option<Value> {
        self.read
            .as_ref()
            .and_then(|read| read.entry(page_id, None))
    }

    fn removed_fields(&self) -> RemovedFields {
        self.read
            .as_ref()
            .map_or(RemovedFields::EMPTY, FormatsRead::removed_fields)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
    use goodfetch_engine::ParsedUrl;
    use goodfetch_engine::run_trace::RunTrace;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
    use goodfetch_protocol::page::{
        FormatsRequest, PASSAGE_INVALID, PageId, PassageRankMode, PassageSelection, TokenCountMode,
    };
    use goodfetch_test_support::TestEnv;
    use rstest::rstest;
    use serde_json::{Map, Value, json};

    use super::{ServedFormatsReader, read};
    use crate::browser_run::BrowserRun;
    use crate::interception::Interception;
    use crate::kept_tree::{KeptFrom, KeptTree};
    use crate::live_run::LiveRun;
    use crate::page_value::{
        FormatsReadAhead, RemovedFieldsSlot, ServedDocument, ServedDocumentSlice,
        ServedFormatsAhead,
    };

    /// Article containing an EasyList-matched cosmetic element (`id="ad_banner"`)
    /// so Filter-list removal is exercised end to end on served documents.
    const SERVED_ARTICLE: &str = "<!doctype html><html><head><title>Lines</title></head><body>\
        <article><h1>Choosing a kite line</h1>\
        <p>A kite line has to be strong enough for the pull of the kite in the strongest wind you fly in, and light enough that it does not sag between your hand and the kite on a calm day.</p>\
        <div id=\"ad_banner\" class=\"adsbox\"><p>Buy a reel today, at half its price, for one week only.</p></div>\
        <p>Braided polyester is the usual choice for single-line kites: it stretches a little, which softens gusts, and it is cheap enough to replace when it frays on a rough reel.</p>\
        </article></body></html>";

    const ARTICLE_URL: &str = "https://kites.test/journal/lines";

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test creates an isolated trace directory inside TestEnv"
    )]
    fn run_with_provenance(
        base: &BrowserRun,
        env: &TestEnv,
        logs_provenance: bool,
    ) -> (Arc<BrowserRun>, PathBuf) {
        let trace_dir = env.home().join(if logs_provenance {
            "trace-on"
        } else {
            "trace-off"
        });
        std::fs::create_dir_all(&trace_dir).expect("create test trace dir");
        let trace = RunTrace::new(
            Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
            &trace_dir,
            base.keys.secrets().mask().clone(),
            base.identity.metrics().counted_work().clone(),
            logs_provenance,
        );
        let run = Arc::new(BrowserRun {
            identity: base.identity.clone(),
            state: base.state.clone(),
            charging: base.charging.clone(),
            keys: base.keys.clone(),
            warnings: base.warnings.clone(),
            governor: base.governor.clone(),
            entropy: base.entropy.clone(),
            politeness: base.politeness.clone(),
            own_robots_txt: base.own_robots_txt.clone(),
            files: base.files.clone(),
            trace,
            progress: base.progress.clone(),
            send_window: base.send_window.clone(),
            plugins: Arc::clone(&base.plugins),
            walls: crate::wall_state::RunWalls::default(),
            navigation_provenance: crate::navigation_provenance::NavigationProvenance::new(),
            purpose: base.purpose,
            engine: base.engine.clone(),
        });
        (run, trace_dir.join(RUN_TRACE_PROVENANCE))
    }

    fn served_doc(
        run: Arc<BrowserRun>,
        tree: Option<KeptTree>,
        formats: Option<Arc<dyn FormatsReadAhead>>,
    ) -> ServedDocument {
        let url = ParsedUrl::parse(ARTICLE_URL).expect("valid article URL");
        ServedDocument {
            run,
            url: url.clone(),
            base_url: url,
            html: SERVED_ARTICLE.into(),
            extractor: None,
            tree,
            formats,
            removed_fields: Arc::new(RemovedFieldsSlot::new()),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test parses fixture HTML once to construct KeptTree and read-ahead inputs"
    )]
    fn parse_fixture_html(work: &CountedWork, html: &str) -> ParsedHtml {
        work.parse_html(Row::PageParses, html)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test reads trace/provenance.jsonl after the LiveRun finishes"
    )]
    fn read_provenance_entries(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("provenance.jsonl missing at {}: {err}", path.display()));
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    fn normalize_entry(entry: &Value) -> Value {
        let mut normalized = entry.clone();
        if let Some(obj) = normalized.as_object_mut() {
            obj.remove("page_id");
            obj.remove("at");
        }
        normalized
    }

    /// Read-ahead populated, read-ahead absent, and mismatched `FormatsRequest`
    /// produce identical `PageFormats`, `removed_fields`, and Provenance entries
    /// under `estimate` and `exact` share measures, and skip Provenance assembly
    /// and extra untouched-page readability runs when `provenance.log` is off.
    #[rstest]
    #[case::logging_on_estimate(true, "estimate")]
    #[case::logging_on_exact(true, "exact")]
    #[case::logging_off_exact(false, "exact")]
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun with test Clock/Entropy"
    )]
    #[tokio::test]
    async fn read_ahead_and_on_demand_match_across_provenance_and_share_measure(
        #[case] logs_provenance: bool,
        #[case] share_measure: &str,
    ) {
        let env = TestEnv::new();
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "extraction": { "removal_share": share_measure },
            "filter_lists": { "ads": true },
        }))
        .unwrap();
        let (live, engine) = LiveRun::start_with_settings(&env, settings).await;
        let (run, prov_path) = run_with_provenance(&live.run, &env, logs_provenance);
        let work = run.identity.metrics().counted_work().clone();
        let interception = Interception::default();

        let request: FormatsRequest = serde_json::from_value(json!({
            "markdown": true,
            "html": { "kind": "cleaned" },
            "text": true,
        }))
        .unwrap();
        let different_request: FormatsRequest =
            serde_json::from_value(json!({ "text": true })).unwrap();

        let (
            ahead_formats,
            on_demand_formats,
            mismatch_formats,
            ahead_removed,
            on_demand_removed,
            mismatch_removed,
            share_runs,
            formatting_off,
        ) = {
            let mut engine = engine;
            let body = async {
                let url = ParsedUrl::parse(ARTICLE_URL).unwrap();
                let html = bytestring::ByteString::from_static(SERVED_ARTICLE);
                let slice = ServedDocumentSlice {
                    html: &html,
                    url: &url,
                    base_url: &url,
                };
                let ahead_reader =
                    ServedFormatsReader::prepare_ahead(&interception, &run, request, None).await;
                let kept_for_ahead = parse_fixture_html(&work, SERVED_ARTICLE);
                let ahead = ahead_reader.read(slice, Some(&kept_for_ahead), &work);

                let mismatched_reader = ServedFormatsReader::prepare_ahead(
                    &interception,
                    &run,
                    different_request,
                    None,
                )
                .await;
                let mismatched = mismatched_reader.read(slice, None, &work);

                let doc_ahead = served_doc(Arc::clone(&run), None, Some(ahead));
                let doc_on_demand = served_doc(
                    Arc::clone(&run),
                    Some(KeptTree::keep(
                        &run.identity,
                        KeptFrom::Tree(parse_fixture_html(&work, SERVED_ARTICLE)),
                    )),
                    None,
                );
                let doc_mismatch = served_doc(Arc::clone(&run), None, Some(mismatched));

                let f_ahead = read(
                    &interception,
                    &PageId("page-ahead".to_owned()),
                    request,
                    None,
                    None,
                    &doc_ahead,
                )
                .await
                .expect("read-ahead hit succeeds");
                let f_on_demand = read(
                    &interception,
                    &PageId("page-on-demand".to_owned()),
                    request,
                    None,
                    None,
                    &doc_on_demand,
                )
                .await
                .expect("on-demand read succeeds");
                let f_mismatch = read(
                    &interception,
                    &PageId("page-mismatch".to_owned()),
                    request,
                    None,
                    None,
                    &doc_mismatch,
                )
                .await
                .expect("mismatched read-ahead falls back cleanly");

                (
                    f_ahead,
                    f_on_demand,
                    f_mismatch,
                    doc_ahead.removed_fields.load(),
                    doc_on_demand.removed_fields.load(),
                    doc_mismatch.removed_fields.load(),
                    work.read(Row::PageShareReadabilityRuns),
                    work.read(Row::RunTraceFormattingOff),
                )
            };
            let result = tokio::select! {
                res = body => res,
                () = &mut engine => panic!("engine ended unexpectedly"),
            };
            drop(live);
            engine.await;
            result
        };

        assert_eq!(ahead_formats, on_demand_formats);
        assert_eq!(ahead_formats, mismatch_formats);
        assert!(
            !ahead_formats
                .markdown
                .as_deref()
                .unwrap()
                .contains("Buy a reel today"),
            "cosmetic removal must strip .adsbox from markdown"
        );
        assert!(
            !ahead_formats.html.as_deref().unwrap().contains("adsbox"),
            "cosmetic removal must strip .adsbox from cleaned html"
        );
        assert_eq!(ahead_removed, on_demand_removed);
        assert_eq!(ahead_removed, mismatch_removed);
        let removed_names: Vec<&str> = ahead_removed.names().collect();
        assert_eq!(
            removed_names,
            vec!["main_content", "markdown", "html", "text"]
        );
        assert_eq!(formatting_off, 0);

        if logs_provenance {
            let entries: Vec<Value> = read_provenance_entries(&prov_path)
                .into_iter()
                .filter(|entry| entry["action"] == json!("formats"))
                .collect();
            assert_eq!(entries.len(), 3, "expected 3 formats entries: {entries:?}");
            assert_eq!(normalize_entry(&entries[0]), normalize_entry(&entries[1]));
            assert_eq!(normalize_entry(&entries[0]), normalize_entry(&entries[2]));
            assert_eq!(entries[0]["share_measure"], json!(share_measure));
            if share_measure == "exact" {
                assert!(
                    share_runs >= 3,
                    "exact share measure must run untouched readability per read (got {share_runs})"
                );
            } else {
                assert_eq!(share_runs, 0);
            }
        } else {
            assert!(
                !prov_path.exists(),
                "provenance.log: false must not write trace/provenance.jsonl"
            );
            assert_eq!(
                share_runs, 0,
                "provenance.log: false must skip ShareMeasure::Exact untouched readability runs"
            );
        }
    }

    /// `PassageRef` resolution and `PassageSelection` bypass populated read-ahead
    /// and match on-demand output, `removed_fields`, and Provenance entries,
    /// while invalid `PassageRef` returns `PASSAGE_INVALID` without publishing.
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun with test Clock/Entropy"
    )]
    #[tokio::test]
    async fn passage_ref_and_selection_bypass_read_ahead_and_match_on_demand() {
        let env = TestEnv::new();
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "filter_lists": { "ads": true },
        }))
        .unwrap();
        let (live, engine) = LiveRun::start_with_settings(&env, settings).await;
        let (run, prov_path) = run_with_provenance(&live.run, &env, true);
        let work = run.identity.metrics().counted_work().clone();
        let interception = Interception::default();

        let passages_request: FormatsRequest =
            serde_json::from_value(json!({ "passages": true })).unwrap();
        let selection = PassageSelection {
            query: Some("braided polyester gusts".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            max_tokens: Some(64),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: false,
        };

        let mut engine = engine;
        let (
            resolved_with_ahead,
            resolved_on_demand,
            selected_with_ahead,
            selected_on_demand,
            resolved_removed_ahead,
            resolved_removed_demand,
            selected_removed_ahead,
            selected_removed_demand,
            invalid_removed,
            invalid_code,
        ) = {
            let body = async {
                let url = ParsedUrl::parse(ARTICLE_URL).unwrap();
                let html = bytestring::ByteString::from_static(SERVED_ARTICLE);
                let slice = ServedDocumentSlice {
                    html: &html,
                    url: &url,
                    base_url: &url,
                };
                let ahead_reader =
                    ServedFormatsReader::prepare_ahead(&interception, &run, passages_request, None)
                        .await;
                let ahead = ahead_reader.read(slice, None, &work);
                let citation = ahead
                    .answers(passages_request)
                    .and_then(|f| f.passages.as_ref())
                    .expect("passages extracted in read-ahead")
                    .passages[0]
                    .citation
                    .clone();
                let mut bad_citation = citation.clone();
                bad_citation.source_sha256 = "0".repeat(64);

                let doc_res_ahead = served_doc(Arc::clone(&run), None, Some(Arc::clone(&ahead)));
                let doc_res_demand = served_doc(Arc::clone(&run), None, None);
                let doc_sel_ahead = served_doc(Arc::clone(&run), None, Some(Arc::clone(&ahead)));
                let doc_sel_demand = served_doc(Arc::clone(&run), None, None);
                let doc_invalid = served_doc(Arc::clone(&run), None, Some(ahead));

                let r_ahead = read(
                    &interception,
                    &PageId("res-ahead".to_owned()),
                    passages_request,
                    Some(&citation),
                    None,
                    &doc_res_ahead,
                )
                .await
                .expect("resolve with read-ahead succeeds");
                let r_demand = read(
                    &interception,
                    &PageId("res-demand".to_owned()),
                    passages_request,
                    Some(&citation),
                    None,
                    &doc_res_demand,
                )
                .await
                .expect("resolve on-demand succeeds");
                let s_ahead = read(
                    &interception,
                    &PageId("sel-ahead".to_owned()),
                    passages_request,
                    None,
                    Some(&selection),
                    &doc_sel_ahead,
                )
                .await
                .expect("selection with read-ahead succeeds");
                let s_demand = read(
                    &interception,
                    &PageId("sel-demand".to_owned()),
                    passages_request,
                    None,
                    Some(&selection),
                    &doc_sel_demand,
                )
                .await
                .expect("selection on-demand succeeds");
                let invalid_err = read(
                    &interception,
                    &PageId("res-invalid".to_owned()),
                    passages_request,
                    Some(&bad_citation),
                    None,
                    &doc_invalid,
                )
                .await
                .expect_err("bad citation must fail");

                (
                    r_ahead,
                    r_demand,
                    s_ahead,
                    s_demand,
                    doc_res_ahead.removed_fields.load(),
                    doc_res_demand.removed_fields.load(),
                    doc_sel_ahead.removed_fields.load(),
                    doc_sel_demand.removed_fields.load(),
                    doc_invalid.removed_fields.load(),
                    invalid_err.code().to_owned(),
                )
            };
            let result = tokio::select! {
                res = body => res,
                () = &mut engine => panic!("engine ended unexpectedly"),
            };
            drop(live);
            engine.await;
            result
        };

        assert_eq!(resolved_with_ahead, resolved_on_demand);
        assert!(resolved_with_ahead.resolved.is_some());
        assert_eq!(selected_with_ahead, selected_on_demand);
        assert!(
            selected_with_ahead
                .passages
                .as_ref()
                .unwrap()
                .budget
                .is_some()
        );
        assert_eq!(resolved_removed_ahead, resolved_removed_demand);
        assert_eq!(selected_removed_ahead, selected_removed_demand);
        assert!(!resolved_removed_ahead.is_empty());
        assert!(!selected_removed_ahead.is_empty());
        assert_eq!(invalid_code, PASSAGE_INVALID.name);
        assert!(invalid_removed.is_empty());

        let entries: Vec<Value> = read_provenance_entries(&prov_path)
            .into_iter()
            .filter(|entry| entry["action"] == json!("formats"))
            .collect();
        assert_eq!(entries.len(), 4, "invalid resolve must not emit Provenance");
        assert_eq!(normalize_entry(&entries[0]), normalize_entry(&entries[1]));
        assert_eq!(normalize_entry(&entries[2]), normalize_entry(&entries[3]));
    }

    /// Empty `FormatsRequest` (`reads_nothing`) skips Filter list loading,
    /// kept-tree access, HTML parsing, blocking-pool hand-offs, and Provenance.
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-process LiveRun with test Clock/Entropy"
    )]
    #[tokio::test]
    async fn reads_nothing_skips_filter_lists_tree_and_analysis_handoff() {
        let env = TestEnv::new();
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "filter_lists": { "ads": true },
        }))
        .unwrap();
        let (live, engine) = LiveRun::start_with_settings(&env, settings).await;
        let (run, prov_path) = run_with_provenance(&live.run, &env, true);
        let work = run.identity.metrics().counted_work().clone();
        let interception = Interception::default();

        let mut engine = engine;
        let (
            on_demand_formats,
            ahead_formats,
            on_demand_removed,
            ahead_removed,
            parses,
            tree_copies,
            handoffs,
            rule_builds,
            handler_handoffs,
        ) = {
            let body = async {
                let empty = FormatsRequest::default();
                let doc_with_tree = served_doc(
                    Arc::clone(&run),
                    Some(KeptTree::keep(
                        &run.identity,
                        KeptFrom::Html(SERVED_ARTICLE.into()),
                    )),
                    None,
                );
                let doc_without_tree = served_doc(Arc::clone(&run), None, None);

                let f_tree = read(
                    &interception,
                    &PageId("nothing-tree".to_owned()),
                    empty,
                    None,
                    None,
                    &doc_with_tree,
                )
                .await
                .expect("reads_nothing with tree succeeds");
                let f_no_tree = read(
                    &interception,
                    &PageId("nothing-plain".to_owned()),
                    empty,
                    None,
                    None,
                    &doc_without_tree,
                )
                .await
                .expect("reads_nothing without tree succeeds");
                assert_eq!(f_tree, f_no_tree);

                let url = ParsedUrl::parse(ARTICLE_URL).unwrap();
                let html = bytestring::ByteString::from_static(SERVED_ARTICLE);
                let slice = ServedDocumentSlice {
                    html: &html,
                    url: &url,
                    base_url: &url,
                };
                let ahead_reader =
                    ServedFormatsReader::prepare_ahead(&interception, &run, empty, None).await;
                let ahead = ahead_reader.read(slice, None, &work);
                let doc_ahead = served_doc(Arc::clone(&run), None, Some(ahead));
                let f_ahead = read(
                    &interception,
                    &PageId("nothing-ahead".to_owned()),
                    empty,
                    None,
                    None,
                    &doc_ahead,
                )
                .await
                .expect("reads_nothing read-ahead hit succeeds");

                (
                    f_tree,
                    f_ahead,
                    doc_with_tree.removed_fields.load(),
                    doc_ahead.removed_fields.load(),
                    work.read(Row::PageParses),
                    work.read(Row::PageTreeCopies),
                    work.read(Row::PageAnalysisHandoffs),
                    work.read(Row::PageRuleListBuilds),
                    work.read(Row::HandlerAnalysisHandoffs),
                )
            };
            let result = tokio::select! {
                res = body => res,
                () = &mut engine => panic!("engine ended unexpectedly"),
            };
            drop(live);
            engine.await;
            result
        };

        assert_eq!(on_demand_formats, ahead_formats);
        assert_eq!(on_demand_formats.url, ARTICLE_URL);
        assert_eq!(on_demand_formats.base_url, ARTICLE_URL);
        assert!(on_demand_formats.main_content.is_none());
        assert!(on_demand_formats.markdown.is_none());
        assert!(on_demand_formats.html.is_none());
        assert!(on_demand_formats.text.is_none());
        assert!(on_demand_formats.links.is_none());
        assert!(on_demand_formats.passages.is_none());
        assert!(on_demand_formats.resolved.is_none());
        assert!(on_demand_removed.is_empty());
        assert!(ahead_removed.is_empty());
        assert_eq!(parses, 0, "reads_nothing must parse no HTML");
        assert_eq!(tree_copies, 0, "reads_nothing must copy no kept tree");
        assert_eq!(
            handoffs, 0,
            "reads_nothing must perform no analysis handoff"
        );
        assert_eq!(
            handler_handoffs, 0,
            "reads_nothing must perform no kept-tree handler handoff"
        );
        assert_eq!(rule_builds, 0, "reads_nothing must build no Filter lists");
        if prov_path.exists() {
            let entries: Vec<Value> = read_provenance_entries(&prov_path)
                .into_iter()
                .filter(|entry| entry["action"] == json!("formats"))
                .collect();
            assert!(
                entries.is_empty(),
                "reads_nothing must emit no formats Provenance entries: {entries:?}"
            );
        }
    }
}
