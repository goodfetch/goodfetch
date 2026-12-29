//! End-to-end in-process RPC integration tests for Spec #4756 (#4861–#4863):
//!
//! - `#4861` optional expanded 2D table grids on `page.formats` (`tables.expand_grid`),
//!   preserving ordinary rows and Markdown when off, cell identity and ordered
//!   headers across spanning rows/columns, nested table distinction, holes,
//!   overlaps, pre-allocation refusal, explicit bounded truncation, Main-content
//!   independence, and zero extra parses/decodes.
//! - `#4862` read-only `page.locate_text` with deepest literal/regex matching,
//!   independent same-snapshot round-trip selector verification, distinct
//!   `NotUnique`/`SearchTruncation`/`text_pattern_invalid`/`selector_invalid`/`snapshot_stale`
//!   outcomes, `KeptTree` zero-parse reuse, and cancellation.
//! - `#4863` read-only `page.suggest_related` chained from `page.locate_text`
//!   over repeated cards with an unrelated footer, strict `subtree_scope`,
//!   exact same-snapshot reproduction, ambiguity/limits reporting, distinct
//!   `snapshot_stale`/`suggestion_example_invalid`/`selector_invalid` errors,
//!   and zero input or Guard escalation.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Entropy (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use bytestring::ByteString;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::{EndedBy, Ending, RunEnd, Start, Started};
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity, ParsedUrl,
};
use goodfetch_page::kept_tree::{KeptFrom, KeptTree};
use goodfetch_page::page_value::{
    HandlerPages, Observer, PageOpening, PageValue, RemovedFieldsSlot, ServedDocument,
};
use goodfetch_page::{BrowserRun, Launcher};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::read::{PageRead, UnreadReason};
use goodfetch_protocol::page::selectors::{
    AmbiguityReason, ExampleLocator, ExampleTarget, LocateTextResult, MatchSelector,
    SearchTruncation, SnapshotStaleDetails, SuggestRelatedResult, SuggestTruncation,
    SuggestionExampleInvalidDetails, SuggestionExampleInvalidReason, TextPatternInvalidDetails,
    UniqueSelectorFailureReason,
};
use goodfetch_protocol::page::tables::{
    TableAnomaly, TableGridOutcome, TableGridRefusal, TableGridSlot, TableSectionKind,
    TableTruncationReason,
};
use goodfetch_protocol::page::{PageFormats, PageId, SessionId};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_sync::{AtomicBool, AtomicUsize, Mutex, Ordering};
use goodfetch_test_support::{
    CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand, TestEnv,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::Notify;

use crate::handler_page::NoBlocks;

const SERVED_PAGE: &str = "served-4756";

const INSTALL_SERVED: Operation = Operation {
    name: "test.install_served",
    description: "Installs or replaces a served HTML document on the test page.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const FINISH_SERVED: Operation = Operation {
    name: "test.finish_served",
    description: "Ends the test Run started for served HTML documents.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

struct ServedSlot {
    run: Option<Arc<BrowserRun>>,
    end: Option<RunEnd>,
    document: Option<Arc<ServedDocument>>,
}

struct ServedPages {
    slot: Arc<Mutex<ServedSlot>>,
}

impl HandlerPages for ServedPages {
    fn value(&self, _run: &RunId, _session: &SessionId, _opening: PageOpening<'_>) -> PageValue {
        PageValue::empty()
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: PageOpening<'_>,
    ) -> Option<Observer> {
        None
    }

    fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        if page_id.0 != SERVED_PAGE {
            return None;
        }
        self.slot.lock().document.clone()
    }
}

fn dependencies(env: &TestEnv) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

async fn install_served(
    slot: &Arc<Mutex<ServedSlot>>,
    params: Value,
    context: &CallContext,
) -> Result<Value, CallError> {
    let html = params["html"]
        .as_str()
        .expect("invariant: test passes html")
        .to_owned();
    let url_str = params["url"]
        .as_str()
        .unwrap_or("https://example.test/page")
        .to_owned();
    let parsed_url = ParsedUrl::parse(&url_str).expect("invariant: valid test url");

    let run = {
        let existing = slot.lock().run.clone();
        if let Some(run) = existing {
            run
        } else {
            let started = context
                .runs()
                .start(Start {
                    run_id: None,
                    tags: Tags::default(),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    inputs: BTreeMap::new(),
                    ended_by: EndedBy::Driver,
                    initialize: None,
                    initialize_sealed: None,
                    policy_version: None,
                    weakened: Vec::new(),
                    binding: None,
                    clean_up_digest: None,
                    checkpoint_interval: None,
                    timeout: None,
                    settings: None,
                    detached: false,
                })
                .await
                .expect("invariant: test run starts");
            let Started::New(parts) = started else {
                panic!("expected fresh test run");
            };
            let browser_run = BrowserRun::of(&parts, context.engine());
            let mut guard = slot.lock();
            guard.run = Some(Arc::clone(&browser_run));
            guard.end = Some(parts.end);
            browser_run
        }
    };

    let bytes = ByteString::from(html);
    let tree = KeptTree::keep(&run.identity, KeptFrom::Html(bytes.clone()));
    let doc = Arc::new(ServedDocument {
        run,
        url: parsed_url.clone(),
        base_url: parsed_url,
        html: bytes,
        extractor: None,
        tree: Some(tree),
        formats: None,
        removed_fields: Arc::new(RemovedFieldsSlot::new()),
    });
    slot.lock().document = Some(doc);
    Ok(json!({ "page_id": SERVED_PAGE }))
}

async fn finish_served(slot: &Arc<Mutex<ServedSlot>>) -> Result<Value, CallError> {
    let end = {
        let mut guard = slot.lock();
        guard.document = None;
        guard.run = None;
        guard.end.take()
    };
    if let Some(end) = end {
        end.end(Ending::Finished(Vec::new())).await;
    }
    Ok(json!({}))
}

struct TestClient {
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
    next_id: i64,
    work: CountedWork,
}

impl TestClient {
    async fn send_request(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .expect("invariant: JSON");
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
        id
    }

    async fn send_cancel(&mut self, id: i64) {
        let mut line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        }))
        .expect("invariant: JSON");
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
    }

    async fn recv_reply(&mut self, id: i64) -> Value {
        loop {
            let raw = self.lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send_request(method, params).await;
        self.recv_reply(id).await
    }

    async fn install_html(&mut self, html: &str) {
        self.install_html_at(html, "https://example.test/page")
            .await;
    }

    async fn install_html_at(&mut self, html: &str, url: &str) {
        let reply = self
            .call(INSTALL_SERVED.name, &json!({ "html": html, "url": url }))
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
    }

    fn work(&self) -> &CountedWork {
        &self.work
    }
}

fn header_texts(slot: &TableGridSlot) -> Vec<&str> {
    match slot {
        TableGridSlot::Occupied { headers, .. } => {
            headers.iter().map(|h| h.text.as_str()).collect()
        }
        TableGridSlot::Hole => panic!("expected occupied slot"),
    }
}

fn run_in_process<F, Fut>(body: F)
where
    F: FnOnce(TestClient) -> Fut,
    Fut: Future<Output = TestClient>,
{
    run_in_process_with_launcher(Launcher::Executable, body);
}

fn run_in_process_with_launcher<F, Fut>(launcher: Launcher, body: F)
where
    F: FnOnce(TestClient) -> Fut,
    Fut: Future<Output = TestClient>,
{
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let slot = Arc::new(Mutex::new(ServedSlot {
        run: None,
        end: None,
        document: None,
    }));
    let install_slot = Arc::clone(&slot);
    let finish_slot = Arc::clone(&slot);
    let use_system_clock = !matches!(launcher, Launcher::Executable);
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), launcher),
            ServedPages { slot },
            Arc::new(NoBlocks),
        ))
        .with(
            Contribution::new("test-served-4756")
                .with_handler(Handler::new(
                    &INSTALL_SERVED,
                    move |params: Value, context: CallContext| {
                        let slot = Arc::clone(&install_slot);
                        async move { install_served(&slot, params, &context).await }
                    },
                ))
                .with_handler(Handler::new(
                    &FINISH_SERVED,
                    move |_params: Value, _context: CallContext| {
                        let slot = Arc::clone(&finish_slot);
                        async move { finish_served(&slot).await }
                    },
                )),
        );
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(metrics);

    let rt = if use_system_clock {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts")
    } else {
        goodfetch_test_support::runtime()
    };

    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let client_fut = async move {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = TestClient {
                lines: BufReader::new(reader).lines(),
                writer,
                next_id: 1,
                work,
            };
            let hello = client
                .call(
                    "hello",
                    &json!({
                        "protocol_version": "0.1",
                        "surface": "rust",
                        "needs": "collie",
                        "product_version": env!("CARGO_PKG_VERSION"),
                    }),
                )
                .await;
            assert_eq!(hello["result"]["product"], "collie", "{hello}");

            let mut client = body(client).await;
            let _ = client.call(FINISH_SERVED.name, &json!({})).await;
            client.writer.shutdown().await.unwrap();
        };
        let mut deps = dependencies(&env);
        if use_system_clock {
            deps.clock = Clock::system();
        }
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client_fut
        );
        served.unwrap();
    });
}

/// Fixture for `#4861`: article main content separate from `<aside>` table so
/// Main-content independence is verified, plus France spanning 2 rows under
/// shared `Price` + `Before Tax`/`After Tax`, caption, nested breakdown table,
/// and a second malformed table containing both a hole and an overlapping span.
const TABLES_FIXTURE: &str = r#"<!doctype html>
<html>
<head><title>EU Pricing</title></head>
<body>
  <article>
    <h1>Regional Pricing Overview</h1>
    <p>This main article explains European pricing policies in detail so Readability selects only this narrative section and excludes the sidebar tables below.</p>
    <p>Additional context paragraph ensuring the article carries substantial body text for main content extraction while pricing tables live in a separate aside container.</p>
  </article>
  <aside id="pricing-tables">
    <table id="eu-prices">
      <caption>European Prices</caption>
      <thead>
        <tr><th rowspan="2">Country</th><th colspan="2">Price</th></tr>
        <tr><th>Before Tax</th><th>After Tax</th></tr>
      </thead>
      <tbody>
        <tr>
          <th scope="rowgroup" rowspan="2">France</th>
          <td>100 EUR</td>
          <td>120 EUR</td>
        </tr>
        <tr>
          <td>200 EUR <table><tr><th>Tier</th><td>Pro</td></tr></table></td>
          <td>240 EUR</td>
        </tr>
      </tbody>
    </table>
    <table id="malformed">
      <tbody>
        <tr><td>A</td><td rowspan="2">B</td><td>C</td></tr>
        <tr><td colspan="2">D</td></tr>
        <tr><td>E</td></tr>
      </tbody>
    </table>
  </aside>
</body>
</html>"#;

/// Fixture for `#4862` and `#4863`: repeated product cards inside `#catalog`,
/// an unrelated `<footer>` carrying similarly styled spans, and identical
/// unidentifiable items inside `#duplicates` to trigger `NotUnique`.
const SELECTORS_FIXTURE: &str = r#"<!doctype html>
<html>
<head><title>Storefront</title></head>
<body>
  <main>
    <section id="catalog">
      <article class="card" data-sku="sku-1">
        <h2 class="title">Alpha Router</h2>
        <span class="price">$19.99</span>
      </article>
      <article class="card" data-sku="sku-2">
        <h2 class="title">Beta Switch</h2>
        <span class="price">$29.50</span>
      </article>
      <article class="card" data-sku="sku-3">
        <h2 class="title">Gamma Hub</h2>
        <span class="price">$42.00</span>
      </article>
    </section>
    <div id="duplicates">
      <p><span>Repeat Token</span></p>
      <p><span>Repeat Token</span></p>
    </div>
  </main>
  <footer id="site-footer">
    <div class="legal">
      <span class="price">$0.00 promo</span>
      <span class="note">Footer Notice</span>
    </div>
  </footer>
</body>
</html>"#;

/// `#4861`: `page.formats` with `tables.expand_grid` resolves France across 2
/// rows under shared `Price` + `Before Tax`/`After Tax`, preserves cell
/// identity, keeps nested tables distinct, flags holes/overlaps, refuses
/// oversized area before allocation, supports explicit truncation, matches
/// ordinary rows/Markdown byte-for-byte when off, stays independent of Main
/// content, and adds zero extra parses or readability runs.
/// Covers: `operation:page.formats`
#[test]
fn page_formats_expanded_table_grid_and_grid_off_parity() {
    run_in_process(|mut client| async move {
        client.install_html(TABLES_FIXTURE).await;

        // 1. Grid-off baseline (`tables: true` + `markdown: true`).
        let off_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": { "tables": true, "markdown": true }
                }),
            )
            .await;
        assert!(off_reply.get("result").is_some(), "{off_reply}");
        let off_raw_tables = off_reply["result"]["tables"].as_array().unwrap();
        assert_eq!(off_raw_tables.len(), 3, "outer + nested + malformed");
        for raw_table in off_raw_tables {
            assert!(raw_table.get("table_index").is_none(), "{raw_table}");
            assert!(raw_table.get("parent_table_index").is_none(), "{raw_table}");
            assert!(raw_table.get("grid").is_none(), "{raw_table}");
        }
        let off_formats: PageFormats = serde_json::from_value(off_reply["result"].clone()).unwrap();

        // Explicit `expand_grid: false` matches `tables: true` byte-for-byte.
        let false_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": {
                        "tables": { "expand_grid": false },
                        "markdown": true
                    }
                }),
            )
            .await;
        assert_eq!(false_reply["result"], off_reply["result"]);

        // 2. Expanded grid ONLY (`tables: { expand_grid: true }`) — zero extra
        // HTML parses (KeptTree already parsed), zero readability runs, single decode.
        let parses_before = client.work().read(Row::PageParses);
        let readability_before = client.work().read(Row::PageReadabilityRuns);
        let decodes_before = client.work().read(Row::MessageDecodes);

        let expanded_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": { "tables": { "expand_grid": true } }
                }),
            )
            .await;
        assert!(expanded_reply.get("result").is_some(), "{expanded_reply}");
        assert_eq!(
            client.work().read(Row::PageParses) - parses_before,
            0,
            "KeptTree must be reused with zero extra HTML parses"
        );
        assert_eq!(
            client.work().read(Row::PageReadabilityRuns) - readability_before,
            0,
            "tables-only read must run zero readability passes"
        );
        assert_eq!(
            client.work().read(Row::MessageDecodes) - decodes_before,
            1,
            "E1: single params decode"
        );

        let expanded: PageFormats =
            serde_json::from_value(expanded_reply["result"].clone()).unwrap();
        let tables = expanded.tables.as_ref().unwrap();
        assert_eq!(tables.len(), 3);

        // Ordinary rows & captions remain identical with grid enabled.
        let off_tables = off_formats.tables.as_ref().unwrap();
        for (a, b) in tables.iter().zip(off_tables.iter()) {
            assert_eq!(a.caption, b.caption);
            assert_eq!(a.header_rows, b.header_rows);
            assert_eq!(a.body_rows, b.body_rows);
        }

        // Table 0 (European Prices): France spans rows 2..=3 under Price -> Before/After Tax.
        let eu = &tables[0];
        assert_eq!(eu.table_index, Some(0));
        assert_eq!(eu.parent_table_index, None);
        assert_eq!(eu.caption.as_deref(), Some("European Prices"));
        let Some(TableGridOutcome::Expanded { grid }) = &eu.grid else {
            panic!("expected expanded grid for EU table: {:?}", eu.grid);
        };
        assert_eq!((grid.row_count, grid.col_count), (4, 3));
        assert_eq!(grid.sections[0].kind, TableSectionKind::Head);
        assert_eq!(grid.sections[1].kind, TableSectionKind::Body);

        // Verify France source cell identity across both body rows (no double-count).
        let (france_id_r2, origin_r2, row_off_r2) = match &grid.rows[2][0] {
            TableGridSlot::Occupied {
                cell_id,
                is_origin,
                row_offset,
                ..
            } => (*cell_id, *is_origin, *row_offset),
            TableGridSlot::Hole => panic!("expected France at (2, 0)"),
        };
        let (france_id_r3, origin_r3, row_off_r3) = match &grid.rows[3][0] {
            TableGridSlot::Occupied {
                cell_id,
                is_origin,
                row_offset,
                ..
            } => (*cell_id, *is_origin, *row_offset),
            TableGridSlot::Hole => panic!("expected France at (3, 0)"),
        };
        assert_eq!(france_id_r2, france_id_r3);
        assert!((origin_r2 && row_off_r2 == 0) && (!origin_r3 && row_off_r3 == 1));
        assert_eq!(grid.cells[france_id_r2 as usize].text, "France");

        // Verify ordered headers on row 3 prices (`200 EUR` and `240 EUR`).
        assert_eq!(
            header_texts(&grid.rows[2][1]),
            vec!["Price", "Before Tax", "France"]
        );
        assert_eq!(
            header_texts(&grid.rows[2][2]),
            vec!["Price", "After Tax", "France"]
        );
        assert_eq!(
            header_texts(&grid.rows[3][1]),
            vec!["Price", "Before Tax", "France"]
        );
        assert_eq!(
            header_texts(&grid.rows[3][2]),
            vec!["Price", "After Tax", "France"]
        );

        // Nested table kept distinct with `parent_table_index == Some(0)` and
        // referenced from its enclosing source cell (`nested_table_indices`).
        let nested = &tables[1];
        assert_eq!(nested.table_index, Some(1));
        assert_eq!(nested.parent_table_index, Some(0));
        let r3c1_cell_id = match &grid.rows[3][1] {
            TableGridSlot::Occupied { cell_id, .. } => *cell_id,
            TableGridSlot::Hole => panic!("expected occupied slot at (3, 1)"),
        };
        assert_eq!(
            grid.cells[r3c1_cell_id as usize].nested_table_indices,
            vec![1]
        );

        // Table 2 (malformed): contains BOTH an explicit overlap anomaly (plus
        // non-empty `overlapping_cells`) AND an explicit hole anomaly.
        let malformed = &tables[2];
        let Some(TableGridOutcome::Expanded { grid: mal_grid }) = &malformed.grid else {
            panic!("expected expanded malformed grid");
        };
        assert!(
            mal_grid
                .anomalies
                .iter()
                .any(|a| matches!(a, TableAnomaly::Overlap { .. })),
            "expected explicit overlap anomaly: {:?}",
            mal_grid.anomalies
        );
        assert!(
            mal_grid.rows.iter().flatten().any(|slot| matches!(
                slot,
                TableGridSlot::Occupied { overlapping_cells, .. } if !overlapping_cells.is_empty()
            )),
            "expected occupied slot with overlapping_cells: {:?}",
            mal_grid.rows
        );
        assert!(
            mal_grid
                .anomalies
                .iter()
                .any(|a| matches!(a, TableAnomaly::Hole { .. })),
            "expected explicit hole anomaly: {:?}",
            mal_grid.anomalies
        );

        // 3. Pre-allocation refusal when `max_area` is exceeded under `refuse`.
        let refused_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": {
                        "tables": {
                            "expand_grid": true,
                            "max_area": 4,
                            "overflow_policy": "refuse"
                        }
                    }
                }),
            )
            .await;
        let refused: PageFormats = serde_json::from_value(refused_reply["result"].clone()).unwrap();
        let eu_refused = &refused.tables.unwrap()[0];
        // Pre-allocation refusal fails fast during `<thead>` (2 rows x 3 cols = 6 > max_area 4)
        // before scanning `<tbody>`.
        assert!(
            matches!(
                eu_refused.grid,
                Some(TableGridOutcome::Refused {
                    refusal: TableGridRefusal::ExcessiveArea {
                        required_rows: 2,
                        required_cols: 3,
                        required_area: Some(6),
                        max_area: 4,
                        ..
                    }
                })
            ),
            "expected pre-allocation ExcessiveArea refusal: {:?}",
            eu_refused.grid
        );

        // 4. Explicit bounded truncation under `truncate`.
        let truncated_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": {
                        "tables": {
                            "expand_grid": true,
                            "max_rows": 2,
                            "overflow_policy": "truncate"
                        }
                    }
                }),
            )
            .await;
        let truncated: PageFormats =
            serde_json::from_value(truncated_reply["result"].clone()).unwrap();
        let Some(TableGridOutcome::Expanded { grid: trunc_grid }) =
            &truncated.tables.unwrap()[0].grid
        else {
            panic!("expected truncated expanded grid");
        };
        assert_eq!(trunc_grid.row_count, 2);
        let trunc = trunc_grid.truncated.expect("truncation metadata present");
        assert_eq!(trunc.reason, TableTruncationReason::MaxRows);
        assert_eq!((trunc.observed_rows, trunc.kept_rows), (4, 2));
        assert!(
            trunc_grid
                .anomalies
                .iter()
                .any(|a| matches!(a, TableAnomaly::Truncated { .. }))
        );

        // 5. Markdown remains byte-identical when `markdown` + `tables.expand_grid` are combined.
        let combined_reply = client
            .call(
                "page.formats",
                &json!({
                    "page_id": SERVED_PAGE,
                    "formats": {
                        "tables": { "expand_grid": true },
                        "markdown": true
                    }
                }),
            )
            .await;
        let combined: PageFormats =
            serde_json::from_value(combined_reply["result"].clone()).unwrap();
        assert_eq!(combined.markdown, off_formats.markdown);
        assert_eq!(combined.tables.unwrap().len(), 3);

        client
    });
}

/// `#4862`: `page.locate_text` returns deepest literal and regex matches in
/// document order with independently round-trip verified unique selectors,
/// distinguishes `NotUnique`, `SearchTruncation`, `text_pattern_invalid`,
/// `selector_invalid`, and `snapshot_stale`, and reuses `KeptTree` with zero
/// extra HTML parses or tree copies.
/// Covers: `operation:page.locate_text`, `error:text_pattern_invalid`, `error:selector_invalid`, `error:snapshot_stale`
#[test]
fn page_locate_text_round_trips_selectors_and_distinguishes_errors() {
    run_in_process(|mut client| async move {
        client.install_html(SELECTORS_FIXTURE).await;

        // 1. Regex match scoped to `#catalog` (excludes unrelated footer `$0.00`).
        let reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}" },
                    "scope": "#catalog"
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        let report: LocateTextResult = serde_json::from_value(reply["result"].clone()).unwrap();
        assert_ne!(report.revision, "");
        assert_eq!(report.truncation, None);
        let matched: Vec<&str> = report
            .matches
            .iter()
            .map(|m| m.matched_text.as_str())
            .collect();
        assert_eq!(matched, vec!["$19.99", "$29.50", "$42.00"]);

        // Independently round-trip verify EVERY returned unique selector against
        // the same HTML document (`ParsedHtml`).
        let verify_work = CountedWork::default();
        let dom = verify_work.parse_html(Row::PageParses, SELECTORS_FIXTURE);
        for item in &report.matches {
            match &item.selector {
                MatchSelector::Unique { selector } => {
                    let found = dom.select(selector);
                    assert_eq!(
                        found.length(),
                        1,
                        "selector `{selector}` must match exactly 1 element"
                    );
                    assert_eq!(found.text().trim(), item.text);
                }
                MatchSelector::NotUnique { .. } => {
                    panic!("expected unique selector for card price: {item:?}");
                }
            }
        }

        // 2. Second read reuses `KeptTree`: zero extra parses, zero tree copies,
        // zero readability passes, single decode (`E1`).
        let parses_before = client.work().read(Row::PageParses);
        let copies_before = client.work().read(Row::PageTreeCopies);
        let readability_before = client.work().read(Row::PageReadabilityRuns);
        let decodes_before = client.work().read(Row::MessageDecodes);

        let literal_reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "alpha router", "case_sensitive": false },
                    "expected_revision": report.revision
                }),
            )
            .await;
        assert!(literal_reply.get("result").is_some(), "{literal_reply}");
        assert_eq!(client.work().read(Row::PageParses) - parses_before, 0);
        assert_eq!(client.work().read(Row::PageTreeCopies) - copies_before, 0);
        assert_eq!(
            client.work().read(Row::PageReadabilityRuns) - readability_before,
            0
        );
        assert_eq!(client.work().read(Row::MessageDecodes) - decodes_before, 1);
        let literal_report: LocateTextResult =
            serde_json::from_value(literal_reply["result"].clone()).unwrap();
        assert_eq!(literal_report.matches.len(), 1);
        assert_eq!(literal_report.matches[0].tag, "h2");
        assert_eq!(literal_report.matches[0].matched_text, "Alpha Router");

        // 3. `NotUnique` reported explicitly when positional selectors are disabled.
        let dup_reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "Repeat Token" },
                    "scope": "#duplicates",
                    "allow_positional_selectors": false
                }),
            )
            .await;
        let dup_report: LocateTextResult =
            serde_json::from_value(dup_reply["result"].clone()).unwrap();
        assert_eq!(dup_report.matches.len(), 2);
        assert!(dup_report.matches.iter().all(|m| matches!(
            m.selector,
            MatchSelector::NotUnique {
                reason: UniqueSelectorFailureReason::AmbiguousWithinBounds,
                smallest_match_count: Some(2),
                ..
            }
        )));

        // 4. Truncation reported distinctly (`max_matches: 1`).
        let trunc_reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}" },
                    "scope": "#catalog",
                    "max_matches": 1
                }),
            )
            .await;
        let trunc_report: LocateTextResult =
            serde_json::from_value(trunc_reply["result"].clone()).unwrap();
        assert_eq!(trunc_report.matches.len(), 1);
        assert_eq!(
            trunc_report.truncation,
            Some(SearchTruncation::MaxMatches { limit: 1 })
        );

        // 5. Distinct typed error: `text_pattern_invalid` (invalid regex + empty literal).
        let bad_regex = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "regex", "pattern": "[unterminated" }
                }),
            )
            .await;
        assert_eq!(bad_regex["error"]["data"]["code"], "text_pattern_invalid");
        assert_eq!(bad_regex["error"]["data"]["retryable"], false);
        let pattern_details: TextPatternInvalidDetails =
            serde_json::from_value(bad_regex["error"]["data"].clone()).unwrap();
        assert_eq!(pattern_details.pattern, "[unterminated");

        // 6. Distinct typed error: `selector_invalid` (bad CSS scope).
        let bad_scope = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "Alpha" },
                    "scope": "div >> ???"
                }),
            )
            .await;
        assert_eq!(bad_scope["error"]["data"]["code"], "selector_invalid");

        // 7. Distinct typed error: `snapshot_stale` (wrong + blank revision).
        let stale = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "Alpha" },
                    "expected_revision": "rev-outdated"
                }),
            )
            .await;
        assert_eq!(stale["error"]["data"]["code"], "snapshot_stale");
        assert_eq!(stale["error"]["data"]["retryable"], true);
        let stale_details: SnapshotStaleDetails =
            serde_json::from_value(stale["error"]["data"].clone()).unwrap();
        assert_eq!(stale_details.expected, "rev-outdated");
        assert_eq!(stale_details.actual, report.revision);

        let blank_stale = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "Alpha" },
                    "expected_revision": "   "
                }),
            )
            .await;
        assert_eq!(blank_stale["error"]["data"]["code"], "snapshot_stale");

        client
    });
}

/// `#4863`: `page.suggest_related` chains from `page.locate_text` on repeated
/// cards with an unrelated footer, respects `subtree_scope`, independently
/// verifies exact group reproduction, reports ambiguity and limits, and
/// refuses stale, missing, ambiguous, outside-subtree, and malformed inputs
/// distinctly with zero extra parses or browser escalation.
/// Covers: `operation:page.suggest_related`, `error:snapshot_stale`, `error:suggestion_example_invalid`, `error:selector_invalid`
#[test]
fn page_suggest_related_verifies_groups_bounds_and_distinct_errors() {
    run_in_process(|mut client| async move {
        client.install_html(SELECTORS_FIXTURE).await;

        // 1. Pin one example card price via `page.locate_text`.
        let located_reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "$19.99" },
                    "scope": "#catalog"
                }),
            )
            .await;
        let located: LocateTextResult =
            serde_json::from_value(located_reply["result"].clone()).unwrap();
        assert_eq!(located.matches.len(), 1);
        let example_match = &located.matches[0];
        let MatchSelector::Unique {
            selector: example_selector,
        } = &example_match.selector
        else {
            panic!("expected unique selector for $19.99");
        };

        // 2. Suggest related nodes within `#catalog` (must exclude footer `$0.00 promo`).
        let parses_before = client.work().read(Row::PageParses);
        let decodes_before = client.work().read(Row::MessageDecodes);
        let suggest_reply = client
            .call(
                "page.suggest_related",
                &json!({
                    "page_id": SERVED_PAGE,
                    "example": ExampleTarget {
                        revision: located.revision.clone(),
                        locator: ExampleLocator::Selector {
                            selector: example_selector.clone(),
                        },
                    },
                    "subtree_scope": "#catalog"
                }),
            )
            .await;
        assert!(suggest_reply.get("result").is_some(), "{suggest_reply}");
        assert_eq!(client.work().read(Row::PageParses) - parses_before, 0);
        assert_eq!(client.work().read(Row::MessageDecodes) - decodes_before, 1);

        let report: SuggestRelatedResult =
            serde_json::from_value(suggest_reply["result"].clone()).unwrap();
        assert_eq!(report.revision, located.revision);
        assert!(report.example.is_example);
        assert_eq!(report.example.text, "$19.99");
        assert!(
            !report.suggestions.is_empty(),
            "expected verified related suggestions: {report:?}"
        );

        // Independently verify EVERY returned suggestion selector reproduces
        // its exact member texts inside `#catalog` and NEVER leaks footer text.
        let verify_work = CountedWork::default();
        let dom = verify_work.parse_html(Row::PageParses, SELECTORS_FIXTURE);
        for suggestion in &report.suggestions {
            assert_eq!(suggestion.total_matched, 3, "{suggestion:?}");
            let member_texts: Vec<&str> =
                suggestion.members.iter().map(|m| m.text.as_str()).collect();
            assert_eq!(member_texts, vec!["$19.99", "$29.50", "$42.00"]);
            assert!(
                !member_texts.contains(&"$0.00 promo"),
                "unrelated footer must never enter #catalog suggestions"
            );
            let matched = dom.select(&suggestion.selector);
            let actual_texts: Vec<String> = matched
                .iter()
                .map(|node| node.text().trim().to_owned())
                .collect();
            assert_eq!(
                actual_texts,
                vec!["$19.99", "$29.50", "$42.00"],
                "selector `{}` must reproduce the exact group on the snapshot",
                suggestion.selector
            );
        }

        // 3. Also works by `Element` locator + explicit `max_members_per_suggestion` truncation.
        let by_element = client
            .call(
                "page.suggest_related",
                &json!({
                    "page_id": SERVED_PAGE,
                    "example": ExampleTarget {
                        revision: located.revision.clone(),
                        locator: ExampleLocator::Element {
                            element_index: example_match.element_index,
                        },
                    },
                    "subtree_scope": "#catalog",
                    "max_members_per_suggestion": 2
                }),
            )
            .await;
        let elem_report: SuggestRelatedResult =
            serde_json::from_value(by_element["result"].clone()).unwrap();
        assert_eq!(elem_report.suggestions[0].members.len(), 2);
        assert!(elem_report.suggestions[0].members_truncated);
        assert_eq!(
            elem_report.truncation,
            Some(SuggestTruncation::MaxMembersPerSuggestion { limit: 2 })
        );

        // 4. Distinct error: `suggestion_example_invalid` for all 4 reasons.
        let check_invalid = |reply: Value, expected_reason: SuggestionExampleInvalidReason| {
            assert_eq!(
                reply["error"]["data"]["code"], "suggestion_example_invalid",
                "{reply}"
            );
            assert_eq!(reply["error"]["data"]["retryable"], false);
            let details: SuggestionExampleInvalidDetails =
                serde_json::from_value(reply["error"]["data"].clone()).unwrap();
            assert_eq!(details.reason, expected_reason, "{details:?}");
        };

        // 4a. AmbiguousExample (`span.price` matches 4 nodes).
        check_invalid(
            client
                .call(
                    "page.suggest_related",
                    &json!({
                        "page_id": SERVED_PAGE,
                        "example": {
                            "revision": located.revision,
                            "locator": { "kind": "selector", "selector": "span.price" }
                        }
                    }),
                )
                .await,
            SuggestionExampleInvalidReason::AmbiguousExample,
        );

        // 4b. ExampleNotFound.
        check_invalid(
            client
                .call(
                    "page.suggest_related",
                    &json!({
                        "page_id": SERVED_PAGE,
                        "example": {
                            "revision": located.revision,
                            "locator": { "kind": "selector", "selector": ".does-not-exist" }
                        }
                    }),
                )
                .await,
            SuggestionExampleInvalidReason::ExampleNotFound,
        );

        // 4c. ScopeNotFound.
        check_invalid(
            client
                .call(
                    "page.suggest_related",
                    &json!({
                        "page_id": SERVED_PAGE,
                        "example": {
                            "revision": located.revision,
                            "locator": { "kind": "selector", "selector": example_selector }
                        },
                        "subtree_scope": "#missing-scope"
                    }),
                )
                .await,
            SuggestionExampleInvalidReason::ScopeNotFound,
        );

        // 4d. ExampleOutsideSubtree (example is in `#catalog`, scope is `#site-footer`).
        check_invalid(
            client
                .call(
                    "page.suggest_related",
                    &json!({
                        "page_id": SERVED_PAGE,
                        "example": {
                            "revision": located.revision,
                            "locator": { "kind": "selector", "selector": example_selector }
                        },
                        "subtree_scope": "#site-footer"
                    }),
                )
                .await,
            SuggestionExampleInvalidReason::ExampleOutsideSubtree,
        );

        // 5. Distinct error: `selector_invalid` (invalid example selector).
        let bad_sel = client
            .call(
                "page.suggest_related",
                &json!({
                    "page_id": SERVED_PAGE,
                    "example": {
                        "revision": located.revision,
                        "locator": { "kind": "selector", "selector": "span >>>" }
                    }
                }),
            )
            .await;
        assert_eq!(bad_sel["error"]["data"]["code"], "selector_invalid");

        // 6. Mutate served document -> previous revision is refused with `snapshot_stale`.
        client
            .install_html("<html><body><p>Updated page</p></body></html>")
            .await;
        let stale = client
            .call(
                "page.suggest_related",
                &json!({
                    "page_id": SERVED_PAGE,
                    "example": {
                        "revision": located.revision,
                        "locator": { "kind": "selector", "selector": example_selector }
                    }
                }),
            )
            .await;
        assert_eq!(stale["error"]["data"]["code"], "snapshot_stale");
        assert_eq!(stale["error"]["data"]["retryable"], true);
        let stale_details: SnapshotStaleDetails =
            serde_json::from_value(stale["error"]["data"].clone()).unwrap();
        assert_eq!(stale_details.expected, located.revision);
        assert_ne!(stale_details.actual, located.revision);

        client
    });
}

/// Fixture with repeated `li.card` items + a sibling `aside.promo` sharing
/// `span.price` inside `main#catalog`, plus an unrelated `footer#site-footer`
/// carrying `.card > span.price` so `page.suggest_related` exercises both
/// ambiguity (`MultipleCandidateGroups` + `MixedContainersInCandidate`) and
/// `omitted_unreproducible` over the real RPC handler.
const AMBIGUOUS_CARDS_FIXTURE: &str = r#"<!doctype html>
<html>
<body>
  <main id="catalog">
    <div class="group-a"><div><div><div><div><div><div>
      <ul class="cards">
        <li class="card" data-sku="sku-1">
          <h2 class="title">Alpha Pack</h2>
          <span class="price" data-testid="price-10">$10</span>
        </li>
        <li class="card" data-sku="sku-2">
          <h2 class="title">Beta Pack</h2>
          <span class="price">$20</span>
        </li>
      </ul>
    </div></div></div></div></div></div></div>
    <div class="group-b"><div><div><div><div><div><div>
      <ul class="cards">
        <li class="card" data-sku="sku-3">
          <h2 class="title">Gamma Pack</h2>
          <span class="price">$30</span>
        </li>
        <li class="card" data-sku="sku-4">
          <h2 class="title">Delta Pack</h2>
          <span class="price">$40</span>
        </li>
      </ul>
    </div></div></div></div></div></div></div>
    <aside class="promo">
      <span class="price">$99</span>
    </aside>
  </main>
  <footer id="site-footer">
    <div><div><div><div><div><div><div>
      <ul class="cards">
        <li class="card">
          <span class="price">$0</span>
        </li>
      </ul>
    </div></div></div></div></div></div></div>
  </footer>
</body>
</html>"#;

/// `#4863`: `page.suggest_related` over RPC surfaces ambiguity evidence
/// (`is_ambiguous`, `MultipleCandidateGroups`, `MixedContainersInCandidate`),
/// applied `limits`, and `omitted_unreproducible` while keeping the unrelated
/// footer out of every returned suggestion.
/// Covers: `operation:page.suggest_related`
#[test]
fn page_suggest_related_reports_ambiguity_mixed_containers_and_limits_over_rpc() {
    run_in_process(|mut client| async move {
        client.install_html(AMBIGUOUS_CARDS_FIXTURE).await;

        let located_reply = client
            .call(
                "page.locate_text",
                &json!({
                    "page_id": SERVED_PAGE,
                    "query": { "kind": "literal", "needle": "$10" },
                    "scope": "main#catalog"
                }),
            )
            .await;
        let located: LocateTextResult =
            serde_json::from_value(located_reply["result"].clone()).unwrap();
        let MatchSelector::Unique {
            selector: example_selector,
        } = &located.matches[0].selector
        else {
            panic!("expected unique selector for $10");
        };

        let reply = client
            .call(
                "page.suggest_related",
                &json!({
                    "page_id": SERVED_PAGE,
                    "example": {
                        "revision": located.revision,
                        "locator": { "kind": "selector", "selector": example_selector }
                    },
                    "subtree_scope": "main#catalog",
                    "max_suggestions": 4,
                    "max_members_per_suggestion": 10
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        let report: SuggestRelatedResult = serde_json::from_value(reply["result"].clone()).unwrap();

        assert!(
            report.ambiguity.is_ambiguous,
            "expected ambiguous report for cards + sibling promo: {report:?}"
        );
        assert!(report.ambiguity.distinct_group_count >= 2);
        assert!(report.ambiguity.reasons.iter().any(|r| matches!(
            r,
            AmbiguityReason::MultipleCandidateGroups {
                distinct_group_count
            } if *distinct_group_count >= 2
        )));
        assert!(report.ambiguity.reasons.iter().any(|r| matches!(
            r,
            AmbiguityReason::MixedContainersInCandidate {
                container_signatures,
                ..
            } if container_signatures.len() >= 2
        )));
        assert_eq!(report.limits.max_suggestions, 4);
        assert_eq!(report.limits.max_members_per_suggestion, 10);
        assert!(
            report.omitted_unreproducible > 0,
            "candidates crossing main#catalog into footer must increment omitted_unreproducible: {report:?}"
        );
        for suggestion in &report.suggestions {
            assert!(
                suggestion.members.iter().all(|m| m.text != "$0"),
                "unrelated footer must never enter main#catalog suggestions: {suggestion:?}"
            );
        }

        client
    });
}

/// `#4862` + `#4863`: sending `$/cancel` to the real engine while
/// `page.locate_text` or `page.suggest_related` is in flight on a browser
/// `OpenPage` aborts the handler and answers `call_cancelled`.
/// Covers: `operation:page.locate_text`, `operation:page.suggest_related`
#[test]
fn page_locate_text_and_suggest_related_honor_engine_cancel_rpc() {
    let dom_arrived = Arc::new(Notify::new());
    let dom_seen = Arc::new(AtomicUsize::new(0));
    let hook_notify = Arc::clone(&dom_arrived);
    let hook_seen = Arc::clone(&dom_seen);

    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(
            move |cmd: &RecordedCdpCommand, _cdp: &mut CertifiedFakeCdp| {
                if cmd.method == "DOM.getDocument" {
                    hook_seen.fetch_add(1, Ordering::SeqCst);
                    hook_notify.notify_waiters();
                    return CdpPipeAction::Withhold;
                }
                CdpPipeAction::Forward
            },
        ),
    )
    .expect("CertifiedFakeCdpWs starts");

    let ws_url = fake.url().to_owned();
    run_in_process_with_launcher(
        Launcher::cdp_endpoint(ws_url, None),
        move |mut client| async move {
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "run-cancel-4756",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let sess = client
                .call("run.new_session", &json!({ "run_id": "run-cancel-4756" }))
                .await;
            assert!(sess.get("result").is_some(), "{sess}");
            let session_id = sess["result"]["session_id"].as_str().unwrap().to_owned();
            let page = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            assert!(page.get("result").is_some(), "{page}");
            let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

            // 1. Cancel in-flight `page.locate_text`.
            let before = dom_seen.load(Ordering::SeqCst);
            let locate_id = client
                .send_request(
                    "page.locate_text",
                    &json!({
                        "page_id": page_id,
                        "query": { "kind": "literal", "needle": "Alpha" }
                    }),
                )
                .await;
            while dom_seen.load(Ordering::SeqCst) <= before {
                dom_arrived.notified().await;
            }
            client.send_cancel(locate_id).await;
            let locate_reply = client.recv_reply(locate_id).await;
            assert_eq!(
                locate_reply["error"]["data"]["code"], "call_cancelled",
                "{locate_reply}"
            );

            // 2. Cancel in-flight `page.suggest_related`.
            let before = dom_seen.load(Ordering::SeqCst);
            let suggest_id = client
                .send_request(
                    "page.suggest_related",
                    &json!({
                        "page_id": page_id,
                        "example": {
                            "revision": "rev-1",
                            "locator": { "kind": "element", "element_index": 0 }
                        }
                    }),
                )
                .await;
            while dom_seen.load(Ordering::SeqCst) <= before {
                dom_arrived.notified().await;
            }
            client.send_cancel(suggest_id).await;
            let suggest_reply = client.recv_reply(suggest_id).await;
            assert_eq!(
                suggest_reply["error"]["data"]["code"], "call_cancelled",
                "{suggest_reply}"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": "run-cancel-4756" }))
                .await;
            client
        },
    );

    fake.shutdown();
}

const MATRIX_URL: &str = "http://shop.test/hardware/matrix";

/// Extended matrix fixture shared between document tier and browser tier:
/// 20-field `page.read` (including repeated cards keeping a partial row
/// intact), `#malformed` table with BOTH an overlap and a hole, and an
/// unrelated footer for `#4862`/`#4863`.
const BROWSER_MATRIX_HTML: &str = r#"<!doctype html>
<html>
<head>
  <title>Catalog Matrix</title>
  <meta name="description" content="European hardware catalog">
  <link rel="canonical" href="/hardware/matrix">
</head>
<body>
  <header>
    <h1 class="page-title">European Hardware Matrix</h1>
    <span class="sku" data-sku="HW-9000">SKU: HW-9000</span>
    <span class="brand">NordicNet</span>
    <span class="category">Networking</span>
    <data class="unit-price" value="149.50">$149.50</data>
    <span class="currency">EUR</span>
    <time class="updated" datetime="2026-11-15">November 15, 2026</time>
    <span class="stock" data-qty="42">In stock (42)</span>
    <span class="rating">4.8 / 5</span>
    <span class="warranty">24 months</span>
    <span class="origin">Finland</span>
    <span class="weight">320 g</span>
    <a class="spec-sheet" href="/docs/hw-9000.pdf">Datasheet</a>
    <img class="hero" src="/img/hw-9000.png" alt="Hardware hero">
    <span class="fallback-only">Fallback Value</span>
    <ul class="tags"><li>fiber</li><li>poe</li><li>rack</li></ul>
  </header>
  <main>
    <section id="catalog">
      <article class="card" data-sku="sku-1">
        <h2 class="title">Alpha Router</h2>
        <span class="price">$19.99</span>
        <span class="badge">New</span>
      </article>
      <article class="card" data-sku="sku-2">
        <h2 class="title">Beta Switch</h2>
        <span class="price">$29.50</span>
      </article>
      <article class="card" data-sku="sku-3">
        <h2 class="title">Gamma Hub</h2>
        <span class="price">$42.00</span>
        <span class="badge">Sale</span>
      </article>
    </section>
    <table id="malformed">
      <thead><tr><th colspan="2">Spec</th><th>Value</th></tr></thead>
      <tbody>
        <tr><td>A</td><td rowspan="2">B</td><td>C</td></tr>
        <tr><td colspan="2">D</td></tr>
        <tr><td>E</td></tr>
      </tbody>
    </table>
  </main>
  <footer id="site-footer">
    <span class="price">$0.00 promo</span>
  </footer>
</body>
</html>"#;

/// Evaluates `goodfetch_page::fields::READ` arguments against `BROWSER_MATRIX_HTML`
/// inside the hermetic `CertifiedFakeCdpWs` stand-in so browser-tier `page.read`
/// runs the real `goodfetch-page` field pipeline on real fixture elements.
fn fake_browser_read_fields(argument: &Value) -> Value {
    fn to_css(locator: &Value) -> &str {
        match (
            locator["kind"].as_str(),
            locator["selector"].as_str().unwrap_or_default(),
        ) {
            (Some("xpath"), "//span[@class='brand']") => "span.brand",
            (_, sel) => sel,
        }
    }

    let work = CountedWork::default();
    let dom = work.parse_html(Row::PageParses, BROWSER_MATRIX_HTML);

    let to_json_el = |selection: &goodfetch_counted_work::ParsedHtml, sel: &str| -> Vec<Value> {
        selection
            .select(sel)
            .nodes()
            .iter()
            .map(|node| {
                let tag = node
                    .node_name()
                    .map(|n| n.to_ascii_lowercase())
                    .unwrap_or_default();
                let attrs: Vec<Value> = node
                    .attrs()
                    .into_iter()
                    .map(|a| json!([a.name.local.as_ref(), a.value.as_ref()]))
                    .collect();
                json!({
                    "tag": tag,
                    "text": node.text().to_string(),
                    "attributes": attrs,
                })
            })
            .collect()
    };

    let found: Vec<Value> = argument["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|field| match field["kind"].as_str() {
            Some("one") => {
                let css = to_css(&field["locator"]);
                to_json_el(&dom, css)
                    .into_iter()
                    .next()
                    .unwrap_or(Value::Null)
            }
            Some("list") => {
                let css = to_css(&field["locator"]);
                Value::Array(to_json_el(&dom, css))
            }
            Some("rows") => {
                let row_css = to_css(&field["locator"]);
                let subfields = field["fields"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let rows: Vec<Value> = dom
                    .select(row_css)
                    .iter()
                    .map(|row_sel| {
                        let cells: Vec<Value> = subfields
                            .iter()
                            .map(|sub| {
                                let sub_css = to_css(&sub["locator"]);
                                row_sel.select(sub_css).nodes().first().map_or(
                                    Value::Null,
                                    |node| {
                                        let tag = node
                                            .node_name()
                                            .map(|n| n.to_ascii_lowercase())
                                            .unwrap_or_default();
                                        let attrs: Vec<Value> = node
                                            .attrs()
                                            .into_iter()
                                            .map(|a| {
                                                json!([a.name.local.as_ref(), a.value.as_ref()])
                                            })
                                            .collect();
                                        json!({
                                            "tag": tag,
                                            "text": node.text().to_string(),
                                            "attributes": attrs,
                                        })
                                    },
                                )
                            })
                            .collect();
                        Value::Array(cells)
                    })
                    .collect();
                Value::Array(rows)
            }
            _ => Value::Null,
        })
        .collect();

    json!({ "baseUrl": MATRIX_URL, "found": found })
}

/// `#4756` (`#4861`–`#4863`) browser-tier parity, input-absence, and `C2`
/// register verification: runs the 1/20-field `page.read` matrix (with repeated
/// cards keeping partial rows intact), `page.formats` (`tables.expand_grid` on
/// `#malformed` with overlap + hole), `page.locate_text`, and
/// `page.suggest_related` on a hermetic browser `OpenPage` (`CertifiedFakeCdpWs`),
/// asserting exact parity with the served document tier, zero browser input /
/// gesture / navigation CDP commands, bounded `C2.serialization_commands` (2 per
/// observation, 0 marginal per match/suggestion), and constant `C2.read_commands`
/// / `C2.document_worlds` between 1-field and 20-field reads.
/// Covers: `operation:page.formats`, `operation:page.locate_text`, `operation:page.suggest_related`
#[test]
fn browser_tier_matrix_matches_document_tier_with_zero_input_and_bounded_c2() {
    let saw_read_fields = Arc::new(AtomicBool::new(false));
    let saw_read_fields_hook = Arc::clone(&saw_read_fields);

    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(
            move |cmd: &RecordedCdpCommand, _cdp: &mut CertifiedFakeCdp| {
                let Some(id) = cmd.id else {
                    return CdpPipeAction::Forward;
                };
                match cmd.method.as_str() {
                    "DOM.getDocument" => CdpPipeAction::Respond {
                        messages: vec![json!({
                            "id": id,
                            "sessionId": cmd.session_id,
                            "result": {
                                "root": {
                                    "nodeId": 1,
                                    "backendNodeId": 1,
                                    "nodeType": 9,
                                    "nodeName": "#document",
                                    "localName": "",
                                    "nodeValue": "",
                                    "documentURL": MATRIX_URL,
                                    "baseURL": MATRIX_URL,
                                }
                            }
                        })],
                        close_transport: false,
                    },
                    "DOM.getOuterHTML" => CdpPipeAction::Respond {
                        messages: vec![json!({
                            "id": id,
                            "sessionId": cmd.session_id,
                            "result": { "outerHTML": BROWSER_MATRIX_HTML }
                        })],
                        close_transport: false,
                    },
                    "Runtime.callFunctionOn" => {
                        let decl = cmd
                            .params
                            .get("functionDeclaration")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if decl == goodfetch_page::fields::READ {
                            saw_read_fields_hook.store(true, Ordering::SeqCst);
                            let arg = cmd
                                .params
                                .get("arguments")
                                .and_then(Value::as_array)
                                .and_then(|args| args.first())
                                .and_then(|first| first.get("value"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let payload = fake_browser_read_fields(&arg);
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": {
                                        "result": { "type": "object", "value": payload }
                                    }
                                })],
                                close_transport: false,
                            };
                        }
                        CdpPipeAction::Forward
                    }
                    _ => CdpPipeAction::Forward,
                }
            },
        ),
    )
    .expect("CertifiedFakeCdpWs starts");

    let fake = Arc::new(fake);
    let fake_check = Arc::clone(&fake);
    let ws_url = fake.url().to_owned();

    run_in_process_with_launcher(
        Launcher::cdp_endpoint(ws_url, None),
        move |mut client| async move {
            // Install identical HTML as served document (document-tier baseline).
            client
                .install_html_at(BROWSER_MATRIX_HTML, MATRIX_URL)
                .await;

            let served_formats: PageFormats = serde_json::from_value(
                client
                    .call(
                        "page.formats",
                        &json!({
                            "page_id": SERVED_PAGE,
                            "formats": { "tables": { "expand_grid": true } }
                        }),
                    )
                    .await["result"]
                    .clone(),
            )
            .unwrap();
            let served_locate: LocateTextResult = serde_json::from_value(
                client
                    .call(
                        "page.locate_text",
                        &json!({
                            "page_id": SERVED_PAGE,
                            "query": { "kind": "literal", "needle": "$19.99" },
                            "scope": "#catalog"
                        }),
                    )
                    .await["result"]
                    .clone(),
            )
            .unwrap();
            let MatchSelector::Unique {
                selector: served_sel,
            } = &served_locate.matches[0].selector
            else {
                panic!("expected unique selector on served document");
            };
            let served_suggest: SuggestRelatedResult = serde_json::from_value(
                client
                    .call(
                        "page.suggest_related",
                        &json!({
                            "page_id": SERVED_PAGE,
                            "example": {
                                "revision": served_locate.revision,
                                "locator": { "kind": "selector", "selector": served_sel }
                            },
                            "subtree_scope": "#catalog"
                        }),
                    )
                    .await["result"]
                    .clone(),
            )
            .unwrap();

            // Open a real browser `OpenPage` over loopback CDP WebSocket.
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "run-browser-matrix",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let sess = client
                .call(
                    "run.new_session",
                    &json!({ "run_id": "run-browser-matrix" }),
                )
                .await;
            assert!(sess.get("result").is_some(), "{sess}");
            let session_id = sess["result"]["session_id"].as_str().unwrap().to_owned();
            let opened = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            assert!(opened.get("result").is_some(), "{opened}");
            let browser_page = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let cdp_before_reads = fake_check.received().len();

            // 1. Browser `page.formats` (`tables.expand_grid: true`): 2 serialization
            // commands, 0 isolated worlds, exact parity with served document tier.
            let ser_before = client.work().read(Row::PageSerializationCommands);
            let worlds_before = client.work().read(Row::PageReadDocumentWorlds);
            let browser_formats_reply = client
                .call(
                    "page.formats",
                    &json!({
                        "page_id": browser_page,
                        "formats": { "tables": { "expand_grid": true } }
                    }),
                )
                .await;
            assert!(
                browser_formats_reply.get("result").is_some(),
                "{browser_formats_reply}"
            );
            assert_eq!(
                client.work().read(Row::PageSerializationCommands) - ser_before,
                2,
                "browser page.formats must send exactly 2 C2.serialization_commands"
            );
            assert_eq!(
                client.work().read(Row::PageReadDocumentWorlds) - worlds_before,
                0
            );
            let browser_formats: PageFormats =
                serde_json::from_value(browser_formats_reply["result"].clone()).unwrap();
            assert_eq!(
                browser_formats.tables, served_formats.tables,
                "browser expanded table grid must match document tier exactly"
            );
            let Some(TableGridOutcome::Expanded { grid: browser_grid }) =
                &browser_formats.tables.as_ref().unwrap()[0].grid
            else {
                panic!("expected expanded malformed grid on browser tier");
            };
            assert!(
                browser_grid
                    .anomalies
                    .iter()
                    .any(|a| matches!(a, TableAnomaly::Overlap { .. }))
            );
            assert!(
                browser_grid
                    .anomalies
                    .iter()
                    .any(|a| matches!(a, TableAnomaly::Hole { .. }))
            );

            // 2. Browser `page.locate_text`: 2 serialization commands (0 marginal
            // per match), 0 isolated worlds, exact parity with served document tier.
            let ser_before = client.work().read(Row::PageSerializationCommands);
            let worlds_before = client.work().read(Row::PageReadDocumentWorlds);
            let browser_locate_reply = client
                .call(
                    "page.locate_text",
                    &json!({
                        "page_id": browser_page,
                        "query": { "kind": "literal", "needle": "$19.99" },
                        "scope": "#catalog"
                    }),
                )
                .await;
            assert!(
                browser_locate_reply.get("result").is_some(),
                "{browser_locate_reply}"
            );
            assert_eq!(
                client.work().read(Row::PageSerializationCommands) - ser_before,
                2,
                "browser page.locate_text must send exactly 2 C2.serialization_commands"
            );
            assert_eq!(
                client.work().read(Row::PageReadDocumentWorlds) - worlds_before,
                0
            );
            let browser_locate: LocateTextResult =
                serde_json::from_value(browser_locate_reply["result"].clone()).unwrap();
            assert_eq!(
                browser_locate, served_locate,
                "browser page.locate_text must match document tier exactly"
            );

            // 3. Browser `page.suggest_related`: 2 serialization commands (0 marginal
            // per suggestion), 0 isolated worlds, exact parity with served document tier.
            let ser_before = client.work().read(Row::PageSerializationCommands);
            let worlds_before = client.work().read(Row::PageReadDocumentWorlds);
            let MatchSelector::Unique {
                selector: browser_sel,
            } = &browser_locate.matches[0].selector
            else {
                panic!("expected unique selector on browser tier");
            };
            let browser_suggest_reply = client
                .call(
                    "page.suggest_related",
                    &json!({
                        "page_id": browser_page,
                        "example": {
                            "revision": browser_locate.revision,
                            "locator": { "kind": "selector", "selector": browser_sel }
                        },
                        "subtree_scope": "#catalog"
                    }),
                )
                .await;
            assert!(
                browser_suggest_reply.get("result").is_some(),
                "{browser_suggest_reply}"
            );
            assert_eq!(
                client.work().read(Row::PageSerializationCommands) - ser_before,
                2,
                "browser page.suggest_related must send exactly 2 C2.serialization_commands"
            );
            assert_eq!(
                client.work().read(Row::PageReadDocumentWorlds) - worlds_before,
                0
            );
            let browser_suggest: SuggestRelatedResult =
                serde_json::from_value(browser_suggest_reply["result"].clone()).unwrap();
            assert_eq!(
                browser_suggest, served_suggest,
                "browser page.suggest_related must match document tier exactly"
            );

            // 4. Browser 1-field and 20-field `page.read` matrix (with repeated
            // cards keeping partial row intact): constant `C2.read_commands` and
            // `C2.document_worlds` between 1-field and 20-field reads.
            let worlds_before_1 = client.work().read(Row::PageReadDocumentWorlds);
            let one_reply = client
                .call(
                    "page.read",
                    &json!({
                        "page_id": browser_page,
                        "fields": {
                            "title": { "locator": { "kind": "css", "selector": "h1.page-title" } }
                        }
                    }),
                )
                .await;
            assert!(one_reply.get("result").is_some(), "{one_reply}");
            let one_read: PageRead = serde_json::from_value(one_reply["result"].clone()).unwrap();
            assert_eq!(one_read.values["title"], json!("European Hardware Matrix"));
            assert_eq!(one_read.unread, []);
            assert_eq!(
                client.work().read(Row::PageReadDocumentWorlds) - worlds_before_1,
                1,
                "first browser page.read creates one guard isolated world"
            );

            let twenty_fields = json!({
                "f01_title": { "locator": { "kind": "css", "selector": "h1.page-title" } },
                "f02_meta_desc": { "locator": { "kind": "css", "selector": "meta[name='description']" }, "attribute": "content" },
                "f03_canonical": { "locator": { "kind": "css", "selector": "link[rel='canonical']" }, "attribute": "href" },
                "f04_sku_attr": { "locator": { "kind": "css", "selector": ".sku" }, "attribute": "data-sku" },
                "f05_sku_regex": { "locator": { "kind": "css", "selector": ".sku" }, "match": { "pattern": "HW-([0-9]+)", "group": 1 } },
                "f06_brand_xpath": { "locator": { "kind": "xpath", "selector": "//span[@class='brand']" } },
                "f07_category": { "locator": { "kind": "css", "selector": ".category" } },
                "f08_price_num": { "locator": { "kind": "css", "selector": "data.unit-price" }, "transform": { "kind": "number", "locale": "en-US" } },
                "f09_currency": { "locator": { "kind": "css", "selector": ".currency" } },
                "f10_updated_date": { "locator": { "kind": "css", "selector": "time.updated" }, "transform": { "kind": "date", "locale": "en-US" } },
                "f11_stock_qty": { "locator": { "kind": "css", "selector": ".stock" }, "attribute": "data-qty", "transform": { "kind": "number", "locale": "en-US" } },
                "f12_rating": { "locator": { "kind": "css", "selector": ".rating" }, "match": { "pattern": "([0-9]+\\.[0-9]+)", "group": 1 } },
                "f13_warranty": { "locator": { "kind": "css", "selector": ".warranty" } },
                "f14_origin": { "locator": { "kind": "css", "selector": ".origin" } },
                "f15_weight": { "locator": { "kind": "css", "selector": ".weight" } },
                "f16_datasheet": { "locator": { "kind": "css", "selector": "a.spec-sheet" }, "attribute": "href" },
                "f17_hero_img": { "locator": { "kind": "css", "selector": "img.hero" }, "attribute": "src" },
                "f18_fallback": {
                    "locator": { "kind": "css", "selector": ".does-not-exist" },
                    "fallbacks": [{ "kind": "css", "selector": ".fallback-only" }]
                },
                "f19_tags": { "list": { "locator": { "kind": "css", "selector": "ul.tags > li" } } },
                "f20_cards": {
                    "rows": { "kind": "css", "selector": "#catalog > article.card" },
                    "fields": {
                        "title": { "locator": { "kind": "css", "selector": ".title" } },
                        "price": { "locator": { "kind": "css", "selector": ".price" } },
                        "badge": { "locator": { "kind": "css", "selector": ".badge" } }
                    }
                }
            });
            assert_eq!(twenty_fields.as_object().unwrap().len(), 20);

            let worlds_before_20 = client.work().read(Row::PageReadDocumentWorlds);
            let field_cmds_before_20 = client.work().read(Row::PageFieldReadCommands);
            let twenty_reply = client
                .call(
                    "page.read",
                    &json!({
                        "page_id": browser_page,
                        "fields": twenty_fields
                    }),
                )
                .await;
            assert!(twenty_reply.get("result").is_some(), "{twenty_reply}");
            assert_eq!(
                client.work().read(Row::PageReadDocumentWorlds) - worlds_before_20,
                0,
                "20-field read must reuse the kept guard world (0 new worlds)"
            );
            assert_eq!(
                client.work().read(Row::PageFieldReadCommands) - field_cmds_before_20,
                1,
                "20-field read must send exactly 1 C2.read_commands call"
            );
            assert!(saw_read_fields.load(Ordering::SeqCst));

            let twenty_read: PageRead =
                serde_json::from_value(twenty_reply["result"].clone()).unwrap();
            assert_eq!(twenty_read.values.len(), 20);
            assert_eq!(
                twenty_read.values["f01_title"],
                json!("European Hardware Matrix")
            );
            assert_eq!(
                twenty_read.values["f02_meta_desc"],
                json!("European hardware catalog")
            );
            assert_eq!(
                twenty_read.values["f03_canonical"],
                json!("http://shop.test/hardware/matrix")
            );
            assert_eq!(twenty_read.values["f04_sku_attr"], json!("HW-9000"));
            assert_eq!(twenty_read.values["f05_sku_regex"], json!("9000"));
            assert_eq!(twenty_read.values["f06_brand_xpath"], json!("NordicNet"));
            assert_eq!(twenty_read.values["f08_price_num"], json!(149.5));
            assert_eq!(twenty_read.values["f10_updated_date"], json!("2026-11-15"));
            assert_eq!(twenty_read.values["f11_stock_qty"], json!(42));
            assert_eq!(twenty_read.values["f12_rating"], json!("4.8"));
            assert_eq!(
                twenty_read.values["f16_datasheet"],
                json!("http://shop.test/docs/hw-9000.pdf")
            );
            assert_eq!(
                twenty_read.values["f17_hero_img"],
                json!("http://shop.test/img/hw-9000.png")
            );
            assert_eq!(twenty_read.values["f18_fallback"], json!("Fallback Value"));
            assert_eq!(
                twenty_read.values["f19_tags"],
                json!(["fiber", "poe", "rack"])
            );
            assert_eq!(
                twenty_read.values["f20_cards"],
                json!([
                    { "title": "Alpha Router", "price": "$19.99", "badge": "New" },
                    { "title": "Beta Switch", "price": "$29.50", "badge": null },
                    { "title": "Gamma Hub", "price": "$42.00", "badge": "Sale" }
                ])
            );
            assert!(
                twenty_read
                    .unread
                    .iter()
                    .any(|u| u.field.contains("badge") && u.reason == UnreadReason::NoElement),
                "partial row missing badge must be recorded in unread: {:?}",
                twenty_read.unread
            );

            // 5. Independently inspect every CDP command received during all 5 read
            // operations: ZERO Input.*, navigation, gesture, or dialog commands!
            let read_cmds: Vec<String> = fake_check
                .received()
                .into_iter()
                .skip(cdp_before_reads)
                .map(|c| c.method)
                .collect();
            for method in &read_cmds {
                assert!(
                    !method.starts_with("Input."),
                    "read-only operations must emit zero Input.* CDP commands, saw {method} in {read_cmds:?}"
                );
                assert!(
                    matches!(
                        method.as_str(),
                        "DOM.getDocument"
                            | "DOM.getOuterHTML"
                            | "Page.createIsolatedWorld"
                            | "Runtime.callFunctionOn"
                    ),
                    "unexpected CDP command during read-only matrix: {method} in {read_cmds:?}"
                );
            }
            assert_eq!(
                read_cmds
                    .iter()
                    .filter(|m| m.as_str() == "DOM.getDocument")
                    .count(),
                3,
                "1 DOM.getDocument each for page.formats, page.locate_text, page.suggest_related"
            );
            assert_eq!(
                read_cmds
                    .iter()
                    .filter(|m| m.as_str() == "DOM.getOuterHTML")
                    .count(),
                3,
                "1 DOM.getOuterHTML each for page.formats, page.locate_text, page.suggest_related"
            );
            assert_eq!(
                read_cmds
                    .iter()
                    .filter(|m| m.as_str() == "Page.createIsolatedWorld")
                    .count(),
                1,
                "only 1 isolated world created across 1-field and 20-field page.read"
            );
            assert_eq!(
                read_cmds
                    .iter()
                    .filter(|m| m.as_str() == "Runtime.callFunctionOn")
                    .count(),
                2,
                "1 Runtime.callFunctionOn each for 1-field and 20-field page.read"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": "run-browser-matrix" }))
                .await;
            client
        },
    );

    if let Ok(ws) = Arc::try_unwrap(fake) {
        ws.shutdown();
    }
}
