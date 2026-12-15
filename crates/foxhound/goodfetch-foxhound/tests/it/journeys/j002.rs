//! J-002, "Crawl a site over HTTP to Markdown and export its Dataset as
//! JSON, CSV and Parquet", on the `cli`, `sdk-rust`, `mcp-stdio` and
//! `mcp-http` surfaces (ADRs 0063, 0070, 0099 and 0104; tickets #1512 and
//! #1513): a person runs Foxhound's shipped executable, starts a code-free
//! crawl of the Proving ground's catalog, reading each page's Markdown and
//! each product's `id`, `name` and `price`, reads its Records as they arrive,
//! and exports its Dataset as JSON, CSV and Parquet.
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write settings, read Export files, spawn the MCP server and build the loopback Streamable HTTP client"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::tls::{CertificateExceptions, SharedTrust, Trust};
use goodfetch_foxhound::settings::{Settings, egress, fetch, network, politeness};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlExtraction, ExportFormat, Foxhound, RunId, Seed,
};
use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    JourneyRun, Process, StrictStdout, TestEnv, cli as command_line, real_time_runtime,
};
use rmcp::ServiceExt as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ReadResourceRequestParams,
    ResourceContents,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::task::TaskTracker;

use crate::crawl_commands::{settings_file, short_idle};
use crate::export_formats::parquet_rows;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The crawl's Run.
const RUN: &str = "catalog";

/// The fields each product's Record holds, read from its product page.
const PRODUCT_FIELDS: [&str; 3] = ["id", "name", "price"];

/// The named fields the crawl reads from each page beside its Markdown,
/// as `--fields` takes them: each product's, by CSS selector, the price
/// from its machine-readable attribute.
fn fields_read() -> Value {
    json!({
        "id": { "locator": { "kind": "css", "selector": "article.product .id" } },
        "name": { "locator": { "kind": "css", "selector": "article.product .name" } },
        "price": {
            "locator": { "kind": "css", "selector": "article.product .price" },
            "attribute": "data-price",
        },
    })
}

/// The file `run export --out` writes the Export of `format` to, in the
/// person's folder.
fn export_file(folder: &Path, format: &str) -> PathBuf {
    folder.join(format!("catalog.{format}"))
}

/// Covers: `story:6-276`, `story:11-1130`, `story:11-1132`, `row:SA-01`, `row:CO-18`, `row:CO-25`, `row:CO-27`, `row:CO-29`, `story:1-1`, `story:1-2`, `story:1-3`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-002", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-002's cli variant starts");
    let mut version = String::new();
    let mut followed: Vec<Value> = Vec::new();
    let mut committed: Vec<Value> = Vec::new();
    let mut outcomes: Vec<Value> = Vec::new();
    let mut exports: Vec<(String, Value)> = Vec::new();
    let mut compressed_exports: Vec<(String, Value)> = Vec::new();
    short_idle(run.env());

    run.step(
        "Install Foxhound into a fresh project from the commit's packages alone, with install scripts ignored: the surface's SDK package, or Foxhound's executable on the other surfaces",
        |run| {
            let output = run.command().arg("--version").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            version = String::from_utf8(output.stdout).unwrap();
        },
    );
    run.step(
        "Crawl the catalog over HTTP with no browser, from its first listing page, turning each page into Markdown",
        |run| {
            let proving_ground = run.proving_ground().expect("J-002 has a Proving ground");
            let settings = settings_file(run.env(), proving_ground);
            let start = proving_ground.start_url("catalog/1").unwrap();
            let fields = run.env().folder().join("fields.json");
            std::fs::write(&fields, fields_read().to_string()).unwrap();
            let started = command_line(run.env(), run.engine())
                .args(["crawl", "start", &start, "--run-id", RUN])
                .args(["--format", "markdown", "--links", "scope"])
                .args(["--fields", fields.to_str().unwrap()])
                .args(["--settings", settings.to_str().unwrap(), "--json"])
                .json("RunId")
                .unwrap();
            assert_eq!(started.documents[0], RUN, "{}", started.output);
        },
    );
    run.step("Read the crawl's Records as they arrive", |run| {
        let read = command_line(run.env(), run.engine())
            .args([
                "run",
                "records",
                RUN,
                "--dataset",
                "pages",
                "--follow",
                "--json",
            ])
            .json_lines("RecordRead")
            .unwrap();
        followed = read
            .documents
            .iter()
            .map(|read| read["record"].clone())
            .collect();
        let ended = command_line(run.env(), run.engine())
            .args(["run", "outcomes", RUN, "--follow", "--json"])
            .json_lines("CrawlRequestOutcome")
            .unwrap();
        outcomes = ended.documents;
    });
    run.step(
        "Export the crawl's Dataset as JSON, as CSV and as Parquet",
        |run| {
            for format in ["json", "csv", "parquet"] {
                let out = export_file(run.env().folder(), format);
                let export = command_line(run.env(), run.engine())
                    .args(["run", "export", RUN, "pages", "--format", format])
                    .args(["--out", out.to_str().unwrap(), "--json"])
                    .json("Export")
                    .unwrap();
                exports.push((format.to_owned(), export.documents[0].clone()));
            }
            for compression in ["gzip", "zstd"] {
                let out = run
                    .env()
                    .folder()
                    .join(format!("catalog.json.{compression}"));
                let export = command_line(run.env(), run.engine())
                    .args([
                        "run",
                        "export",
                        RUN,
                        "pages",
                        "--format",
                        "json",
                        "--compression",
                        compression,
                    ])
                    .args(["--out", out.to_str().unwrap(), "--json"])
                    .json("Export")
                    .unwrap();
                compressed_exports.push((compression.to_owned(), export.documents[0].clone()));
            }
            let read = command_line(run.env(), run.engine())
                .args(["run", "records", RUN, "--dataset", "pages", "--json"])
                .json_array("RecordRead")
                .unwrap();
            committed = read.documents[0]
                .as_array()
                .unwrap()
                .iter()
                .map(|read| read["record"].clone())
                .collect();
        },
    );

    run.check(
        "The installed package runs, and reports the commit's Product version, the one Foxhound's executable and every SDK package report",
        |_| {
            assert_eq!(
                version.trim(),
                format!("goodfetch-foxhound {}", env!("CARGO_PKG_VERSION"))
            );
        },
    );
    let products: Vec<Value> = committed
        .iter()
        .filter(|record| record["value"]["id"].is_string())
        .map(|record| {
            PRODUCT_FIELDS
                .iter()
                .map(|field| ((*field).to_owned(), record["value"][*field].clone()))
                .collect::<serde_json::Map<String, Value>>()
                .into()
        })
        .collect();
    run.expect_task(
        "The oracle verifies the crawl's Records",
        &json!({ "status": "success", "records": products }),
    );
    run.check(
        "The crawl fetched every page over HTTP and launched no browser",
        |_| {
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let tiers: BTreeSet<String> = committed
                .iter()
                .map(|record| text(&record["provenance"]["tier"]["tier"]))
                .collect();
            let kinds: BTreeSet<String> = outcomes
                .iter()
                .map(|outcome| text(&outcome["kind"]))
                .collect();
            assert_eq!(
                (tiers, kinds, committed.len() == outcomes.len()),
                (
                    BTreeSet::from(["http".to_owned()]),
                    BTreeSet::from(["succeeded".to_owned()]),
                    true,
                ),
                "{outcomes:?}"
            );
        },
    );
    run.check("Each Record holds its page's Markdown", |_| {
        assert!(
            !committed.is_empty()
                && committed.iter().all(|record| record["value"]["markdown"]
                    .as_str()
                    .is_some_and(|markdown| !markdown.is_empty())),
            "{committed:?}"
        );
    });
    run.check(
        "The Records read as they arrived are the Dataset's, in order from its first, each once",
        |_| {
            let numbers: Vec<Value> = followed
                .iter()
                .map(|record| record["number"].clone())
                .collect();
            let expected: Vec<Value> = (1..=committed.len()).map(|number| json!(number)).collect();
            assert_eq!((numbers, &followed), (expected, &committed));
        },
    );
    run.check(
        "The JSON, CSV and Parquet Exports each hold every Record of the Dataset, with every field",
        |run| {
            let values: Vec<Value> = committed
                .iter()
                .map(|record| record["value"].clone())
                .collect();
            let fields: BTreeSet<String> = values
                .iter()
                .flat_map(|value| value.as_object().unwrap().keys().cloned())
                .collect();
            let folder = run.env().folder();
            let mut held = Vec::new();
            for (format, export) in &exports {
                let bytes = std::fs::read(export_file(folder, format)).unwrap();
                assert_eq!(json!(bytes.len()), export["size"], "{format}");
                let (count, columns): (usize, BTreeSet<String>) = match format.as_str() {
                    "json" => {
                        let exported: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(exported, values);
                        (exported.len(), fields.clone())
                    }
                    "csv" => {
                        let mut reader = csv::Reader::from_reader(bytes.as_slice());
                        let columns = reader
                            .headers()
                            .unwrap()
                            .iter()
                            .map(str::to_owned)
                            .collect();
                        (reader.records().count(), columns)
                    }
                    _ => {
                        let (columns, rows) = parquet_rows(bytes);
                        (
                            rows.len(),
                            columns.into_iter().map(|(name, _)| name).collect(),
                        )
                    }
                };
                held.push((format.clone(), export["records"].clone(), count, columns));
            }
            let expected: Vec<_> = ["json", "csv", "parquet"]
                .iter()
                .map(|format| {
                    (
                        (*format).to_owned(),
                        json!(values.len()),
                        values.len(),
                        fields.clone(),
                    )
                })
                .collect();
            assert_eq!(held, expected);
        },
    );
    run.check(
        "Compressed JSON Exports (`gzip` and `zstd`) report their compression and decompress to the plain JSON Export's exact bytes",
        |run| {
            let folder = run.env().folder();
            let plain_bytes = std::fs::read(export_file(folder, "json")).unwrap();
            for (compression, export) in &compressed_exports {
                let packed = std::fs::read(folder.join(format!("catalog.json.{compression}"))).unwrap();
                assert_eq!(json!(packed.len()), export["size"], "{compression}");
                assert_eq!(export["compression"], json!(compression), "{export}");
                let decoded = match compression.as_str() {
                    "gzip" => {
                        let mut out = Vec::new();
                        std::io::Read::read_to_end(
                            &mut flate2::read::GzDecoder::new(packed.as_slice()),
                            &mut out,
                        )
                        .unwrap();
                        out
                    }
                    "zstd" => zstd::decode_all(packed.as_slice()).unwrap(),
                    other => panic!("unexpected compression: {other}"),
                };
                assert_eq!(decoded, plain_bytes, "{compression}");
            }
        },
    );
    // The Daemon the commands started stops before the home goes.
    let _ = command_line(run.env(), FOXHOUND)
        .args(["daemon", "stop"])
        .run();
    run.finish()
        .expect("J-002's document is written")
        .assert_proved();
}

/// J-002 on `sdk-rust`: installs/verifies the commit's Rust crate with no
/// install script, crawls `catalog/1` over HTTP to Markdown via
/// `CrawlExtraction`, streams Records as they arrive, and exports JSON, CSV
/// and Parquet.
///
/// Covers: `story:11-1130`, `story:11-1132`, `row:SA-01`, `row:CO-18`, `row:CO-25`, `row:CO-27`, `row:CO-29`, `story:1-1`, `story:1-2`, `story:1-3`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-002",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-002's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let mut version = String::new();
    let mut manifest_text = String::new();
    let mut followed: Vec<(u64, Value, String)> = Vec::new();
    let mut committed: Vec<(u64, Value, String)> = Vec::new();
    let mut outcomes: Vec<Value> = Vec::new();
    let mut exports: Vec<(String, u64, u64)> = Vec::new();
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut daemon_handle: Option<goodfetch_test_support::Daemon> = None;
    let mut crawl_run: Option<goodfetch_foxhound::CrawlRun> = None;
    let mut dummy_crawl = Crawl::new();
    let pages = dummy_crawl.dataset::<Value>(CODE_FREE_DATASET).unwrap();
    let runtime = real_time_runtime();

    run.step(
        "Install Foxhound into a fresh project from the commit's packages alone, with install scripts ignored: the surface's SDK package, or Foxhound's executable on the other surfaces",
        |run| {
            let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
            manifest_text = std::fs::read_to_string(&manifest_path).unwrap();
            let output = run.command().arg("--version").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            version = String::from_utf8(output.stdout).unwrap();
        },
    );
    run.step(
        "Crawl the catalog over HTTP with no browser, from its first listing page, turning each page into Markdown",
        |run| {
            let proving_ground = run.proving_ground().expect("J-002 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let resolve: BTreeMap<String, Vec<String>> = proving_ground
                .description()
                .resolve
                .iter()
                .map(|(host, address)| (host.clone(), vec![address.clone()]))
                .collect();
            let hosts: Vec<String> = resolve.keys().cloned().collect();
            let settings = Settings::new()
                .set(network::RESOLVE, resolve)
                .set(egress::PRIVATE_RANGES, hosts)
                .set(fetch::TIER, fetch::Tier::Http)
                .set(politeness::domain::DELAY, Some(std::time::Duration::ZERO));
            // Start the shipped Foxhound executable as a Daemon in this
            // Journey's Goodfetch home so `sdk-rust` drives the shipped
            // executable through the client, never the linked engine
            // (docs/testing/journeys.md, ADR 0069).
            let started_daemon = goodfetch_test_support::Daemon::start_program(
                run.env(),
                run.engine(),
                goodfetch_test_support::DAEMON_DEADLINE,
            )
            .expect("J-002's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);
            let options = ConnectOptions::default()
                .engine(goodfetch_foxhound::EngineChoice::Daemon)
                .environment(run.env().env_os());
            let extraction: CrawlExtraction = serde_json::from_value(json!({
                "formats": { "markdown": true },
                "follow": "scope",
                "fields": fields_read(),
            }))
            .unwrap();
            let (foxhound, started) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(extraction, [Seed::named(&start, CODE_FREE_LABEL)])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                (foxhound, started)
            });
            foxhound_handle = Some(foxhound);
            crawl_run = Some(started);
        },
    );
    run.step("Read the crawl's Records as they arrive", |_| {
        let started = crawl_run.as_ref().expect("crawl started");
        let (streamed, ended_outcomes, lifecycle) = runtime.block_on(async {
            let records_fut = async {
                let mut stream = started.records(&pages);
                let mut items = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    let tier = serde_json::to_value(&record.provenance)
                        .ok()
                        .and_then(|v| v["tier"]["tier"].as_str().map(str::to_owned))
                        .unwrap_or_default();
                    items.push((record.number, record.value, tier));
                }
                items
            };
            let outcomes_fut = async {
                let mut stream = started.outcomes();
                let mut items = Vec::new();
                while let Some(outcome) = stream.try_next().await.unwrap() {
                    items.push(serde_json::to_value(&outcome).unwrap());
                }
                items
            };
            let finish_fut = async {
                started
                    .finish()
                    .await
                    .unwrap()
                    .into_inner()
                    .report
                    .lifecycle
            };
            tokio::join!(records_fut, outcomes_fut, finish_fut)
        });
        assert_eq!(lifecycle, Lifecycle::Finished);
        followed = streamed;
        outcomes = ended_outcomes;
    });
    run.step(
        "Export the crawl's Dataset as JSON, as CSV and as Parquet",
        |run| {
            let started = crawl_run.as_ref().expect("crawl started");
            let folder = run.env().folder().to_path_buf();
            let (exported_meta, all_committed) = runtime.block_on(async {
                let mut meta = Vec::new();
                for (name, format) in [
                    ("json", ExportFormat::Json),
                    ("csv", ExportFormat::Csv),
                    ("parquet", ExportFormat::Parquet),
                ] {
                    let export = started.export(&pages, format).await.unwrap();
                    let out = export_file(&folder, name);
                    export.save_as(&out).await.unwrap();
                    meta.push((name.to_owned(), export.size(), export.records()));
                }
                let mut stream = started.records(&pages);
                let mut items = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    let tier = serde_json::to_value(&record.provenance)
                        .ok()
                        .and_then(|v| v["tier"]["tier"].as_str().map(str::to_owned))
                        .unwrap_or_default();
                    items.push((record.number, record.value, tier));
                }
                (meta, items)
            });
            exports = exported_meta;
            committed = all_committed;
        },
    );
    if let Some(foxhound) = foxhound_handle.take() {
        let _ = runtime.block_on(foxhound.close());
    }

    run.check(
        "The installed package runs, and reports the commit's Product version, the one Foxhound's executable and every SDK package report",
        |_| {
            assert_eq!(
                version.trim(),
                format!("goodfetch-foxhound {}", env!("CARGO_PKG_VERSION"))
            );
        },
    );
    run.check(
        "The install ran no install script and reached no registry beyond the commit's packages",
        |_| {
            assert!(
                !manifest_text.contains("\nbuild ="),
                "goodfetch-foxhound Cargo.toml must not declare a custom build/install script"
            );
        },
    );
    run.check(
        "The installed package is the one platform package of its language for every runtime version Foxhound supports, such as one `py3-none` platform wheel for every supported CPython",
        |_| {
            assert!(
                manifest_text.contains("rust-version.workspace = true"),
                "goodfetch-foxhound pins its supported Rust MSRV from the workspace"
            );
        },
    );
    let products: Vec<Value> = committed
        .iter()
        .filter(|(_, value, _)| value["id"].is_string())
        .map(|(_, value, _)| {
            PRODUCT_FIELDS
                .iter()
                .map(|field| ((*field).to_owned(), value[*field].clone()))
                .collect::<serde_json::Map<String, Value>>()
                .into()
        })
        .collect();
    run.expect_task(
        "The oracle verifies the crawl's Records",
        &json!({ "status": "success", "records": products }),
    );
    run.check(
        "The crawl fetched every page over HTTP and launched no browser",
        |_| {
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let tiers: BTreeSet<String> =
                committed.iter().map(|(_, _, tier)| tier.clone()).collect();
            let kinds: BTreeSet<String> = outcomes
                .iter()
                .map(|outcome| text(&outcome["kind"]))
                .collect();
            assert_eq!(
                (tiers, kinds, committed.len() == outcomes.len()),
                (
                    BTreeSet::from(["http".to_owned()]),
                    BTreeSet::from(["succeeded".to_owned()]),
                    true,
                ),
                "{outcomes:?}"
            );
        },
    );
    run.check("Each Record holds its page's Markdown", |_| {
        assert!(
            !committed.is_empty()
                && committed.iter().all(|(_, value, _)| value["markdown"]
                    .as_str()
                    .is_some_and(|markdown| !markdown.is_empty())),
            "{committed:?}"
        );
    });
    run.check(
        "The Records read as they arrived are the Dataset's, in order from its first, each once",
        |_| {
            let numbers: Vec<u64> = followed.iter().map(|(number, _, _)| *number).collect();
            let expected: Vec<u64> = (1..=committed.len() as u64).collect();
            assert_eq!((numbers, &followed), (expected, &committed));
        },
    );
    run.check(
        "The JSON, CSV and Parquet Exports each hold every Record of the Dataset, with every field",
        |run| {
            let values: Vec<Value> = committed
                .iter()
                .map(|(_, value, _)| value.clone())
                .collect();
            let fields: BTreeSet<String> = values
                .iter()
                .flat_map(|value| value.as_object().unwrap().keys().cloned())
                .collect();
            let folder = run.env().folder();
            let mut held = Vec::new();
            for (format, size, record_count) in &exports {
                let bytes = std::fs::read(export_file(folder, format)).unwrap();
                assert_eq!(bytes.len() as u64, *size, "{format}");
                let (count, columns): (usize, BTreeSet<String>) = match format.as_str() {
                    "json" => {
                        let exported: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(exported, values);
                        (exported.len(), fields.clone())
                    }
                    "csv" => {
                        let mut reader = csv::Reader::from_reader(bytes.as_slice());
                        let columns = reader
                            .headers()
                            .unwrap()
                            .iter()
                            .map(str::to_owned)
                            .collect();
                        (reader.records().count(), columns)
                    }
                    _ => {
                        let (columns, rows) = parquet_rows(bytes);
                        (
                            rows.len(),
                            columns.into_iter().map(|(name, _)| name).collect(),
                        )
                    }
                };
                held.push((format.clone(), *record_count, count, columns));
            }
            let expected: Vec<_> = ["json", "csv", "parquet"]
                .iter()
                .map(|format| {
                    (
                        (*format).to_owned(),
                        values.len() as u64,
                        values.len(),
                        fields.clone(),
                    )
                })
                .collect();
            assert_eq!(held, expected);
        },
    );
    drop(crawl_run);
    if let Some(foxhound) = foxhound_handle.take() {
        runtime.block_on(foxhound.close()).unwrap();
    }
    if let Some(daemon) = daemon_handle.take() {
        daemon
            .stop(run.env())
            .expect("J-002's Foxhound Daemon stops");
    }
    run.finish()
        .expect("J-002's sdk-rust document is written")
        .assert_proved();
}

#[derive(Clone, Copy, Debug)]
enum McpTransport {
    Stdio,
    Http,
}

impl McpTransport {
    fn surface(self) -> &'static str {
        match self {
            Self::Stdio => "mcp-stdio",
            Self::Http => "mcp-http",
        }
    }
}

/// Ensures a spawned MCP child process is stopped and reaped on unwind or
/// early error so `TestEnv::drop` never observes leaked child processes.
struct ReapOnDrop(Option<Process>);

impl ReapOnDrop {
    fn new(process: Process) -> Self {
        Self(Some(process))
    }

    fn as_process(&self) -> &Process {
        self.0.as_ref().expect("process still owned")
    }

    fn into_inner(mut self) -> Process {
        self.0.take().expect("process still owned")
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(process) = self.0.take() {
            let _ = process.interrupt_and_wait(Duration::from_secs(2));
        }
    }
}

enum McpChild {
    Stdio {
        process: ReapOnDrop,
        tasks: TaskTracker,
        strict_error: Arc<goodfetch_engine::sync::Mutex<Option<String>>>,
    },
    Http {
        process: ReapOnDrop,
        stdout_reader: BufReader<std::process::ChildStdout>,
    },
}

struct McpSession {
    client: Option<RunningService<RoleClient, ()>>,
    child: Option<McpChild>,
    server_name: String,
    server_version: String,
}

impl McpSession {
    fn start(
        transport: McpTransport,
        env: &TestEnv,
        engine: &Path,
        runtime: &tokio::runtime::Runtime,
    ) -> Self {
        let (client, child) = match transport {
            McpTransport::Stdio => runtime.block_on(start_mcp_stdio(env, engine)),
            McpTransport::Http => start_mcp_http(env, engine, runtime),
        };
        let peer_info = client
            .peer_info()
            .expect("MCP initialize reports peer info");
        let server_info = peer_info
            .server_info
            .as_ref()
            .expect("MCP initialize reports serverInfo");
        let server_name = server_info.name.clone();
        let server_version = server_info.version.clone();
        Self {
            client: Some(client),
            child: Some(child),
            server_name,
            server_version,
        }
    }

    fn client(&self) -> &RunningService<RoleClient, ()> {
        self.client.as_ref().expect("MCP client open")
    }

    fn stop(mut self, runtime: &tokio::runtime::Runtime) -> Result<(), String> {
        let client = self.client.take();
        let child = self.child.take();
        runtime.block_on(async move {
            if let Some(client) = client {
                let _ = client.cancel().await;
            }
            match child {
                Some(McpChild::Stdio {
                    process,
                    tasks,
                    strict_error,
                }) => {
                    let process = process.into_inner();
                    if tokio::time::timeout(Duration::from_secs(5), tasks.wait())
                        .await
                        .is_err()
                    {
                        let _ = process.interrupt_and_wait(Duration::from_secs(2));
                        let _ = tokio::time::timeout(Duration::from_secs(3), tasks.wait()).await;
                    } else if !matches!(process.wait_within(Duration::from_secs(3)), Ok(Some(_))) {
                        let _ = process.stop();
                    }
                    if let Some(err) = strict_error.lock().take() {
                        return Err(format!("MCP stdio StrictStdout violation: {err}"));
                    }
                    Ok(())
                }
                Some(McpChild::Http {
                    process,
                    mut stdout_reader,
                }) => {
                    let process = process.into_inner();
                    let _ = process.interrupt_and_wait(Duration::from_secs(3));
                    let mut trailing = String::new();
                    let _ = stdout_reader.read_to_string(&mut trailing);
                    if !trailing.is_empty() {
                        return Err(format!(
                            "unexpected trailing bytes on MCP HTTP stdout: {trailing:?}"
                        ));
                    }
                    Ok(())
                }
                None => Ok(()),
            }
        })
    }
}

async fn start_mcp_stdio(
    env: &TestEnv,
    engine: &Path,
) -> (RunningService<RoleClient, ()>, McpChild) {
    let mut cmd = env.process_command(engine);
    cmd.args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = ReapOnDrop::new(env.spawn(&mut cmd).expect("spawn goodfetch-foxhound mcp"));
    let mut strict = StrictStdout::of(process.as_process())
        .expect("MCP stdio stdout and stderr are piped")
        .within(Duration::from_secs(60));
    let mut child_stdin = process
        .as_process()
        .child()
        .stdin
        .take()
        .expect("MCP stdio stdin piped");

    let (client_read, mut proxy_write) = tokio::io::duplex(64 * 1024);
    let (mut proxy_read, client_write) = tokio::io::duplex(64 * 1024);
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (stdin_tx, stdin_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let strict_error: Arc<goodfetch_engine::sync::Mutex<Option<String>>> =
        Arc::new(goodfetch_engine::sync::Mutex::new(None));
    let strict_error_reader = Arc::clone(&strict_error);

    let tasks = TaskTracker::new();
    tasks.spawn_blocking(move || {
        loop {
            if strict.is_quiet_for(Duration::from_millis(250)) {
                continue;
            }
            match strict.try_next() {
                Ok(Some(value)) => {
                    let mut line = serde_json::to_string(&value)
                        .expect("StrictStdout JSON-RPC value serializes");
                    line.push('\n');
                    let _ = line_tx.send(line);
                }
                Ok(None) => break,
                Err(err) => {
                    *strict_error_reader.lock() = Some(err.to_string());
                    break;
                }
            }
        }
    });
    tasks.spawn(async move {
        while let Some(line) = line_rx.recv().await {
            if proxy_write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    tasks.spawn(async move {
        let mut buf = [0_u8; 8192];
        loop {
            match proxy_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    tasks.spawn_blocking(move || {
        while let Ok(chunk) = stdin_rx.recv() {
            if child_stdin.write_all(&chunk).is_err() || child_stdin.flush().is_err() {
                break;
            }
        }
    });
    tasks.close();

    match ().serve((client_read, client_write)).await {
        Ok(client) => (
            client,
            McpChild::Stdio {
                process,
                tasks,
                strict_error,
            },
        ),
        Err(serve_err) => {
            let process = process.into_inner();
            let _ = process.interrupt_and_wait(Duration::from_secs(2));
            let _ = tokio::time::timeout(Duration::from_secs(5), tasks.wait()).await;
            if let Some(strict_msg) = strict_error.lock().take() {
                panic!(
                    "MCP stdio StrictStdout violation during initialize ({serve_err}): {strict_msg}"
                );
            }
            panic!("rmcp stdio client initialized: {serve_err}");
        }
    }
}

fn start_mcp_http(
    env: &TestEnv,
    engine: &Path,
    runtime: &tokio::runtime::Runtime,
) -> (RunningService<RoleClient, ()>, McpChild) {
    let mut cmd = env.process_command(engine);
    cmd.args(["mcp", "--http", "127.0.0.1:0", "--attached"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = ReapOnDrop::new(env.spawn(&mut cmd).unwrap());
    let mut stdout_reader = BufReader::new(process.as_process().child().stdout.take().unwrap());
    let mut first_line = String::new();
    let read = stdout_reader.read_line(&mut first_line).unwrap();
    assert!(read > 0, "mcp --http must print startup record on stdout");
    let startup: Value = serde_json::from_str(first_line.trim()).unwrap_or_else(|err| {
        panic!("invalid MCP HTTP startup JSON ({err}): {first_line:?}");
    });
    let url = startup["address"].as_str().expect("address").to_owned();
    let token = startup["token"].as_str().expect("token").to_owned();
    assert!(
        url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"),
        "unexpected MCP HTTP address: {url}"
    );
    assert!(
        !token.is_empty(),
        "MCP HTTP startup token must be non-empty"
    );

    let client = runtime.block_on(async {
        let tls = SharedTrust::new(
            Trust::default(),
            CertificateExceptions::default(),
            Clock::system(),
        )
        .client_config(None);
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let transport = StreamableHttpClientTransport::with_client(
            http,
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        ().serve(transport)
            .await
            .expect("rmcp Streamable HTTP client initialized")
    });
    (
        client,
        McpChild::Http {
            process,
            stdout_reader,
        },
    )
}

async fn mcp_call_tool(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    arguments: Value,
) -> CallToolResult {
    let args = arguments.as_object().cloned().unwrap_or_else(Map::new);
    let result = client
        .call_tool(CallToolRequestParams::new(name).with_arguments(args))
        .await
        .unwrap_or_else(|err| panic!("MCP tool `{name}` call failed: {err}"));
    assert_ne!(
        result.is_error,
        Some(true),
        "MCP tool `{name}` returned error: {result:?}"
    );
    result
}

async fn mcp_read_all_records(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
    dataset: &str,
) -> Vec<Value> {
    let mut records = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let mut args = json!({ "run_id": run_id, "dataset": dataset });
        if let Some(cursor) = after {
            args["after"] = json!(cursor);
        }
        let reply = mcp_call_tool(client, "run_records", args).await;
        let payload = reply
            .structured_content
            .as_ref()
            .expect("run_records returns structuredContent");
        let page = payload["records"]
            .as_array()
            .expect("run_records structuredContent.records");
        records.extend(page.iter().cloned());
        if payload.get("truncated").and_then(Value::as_bool) == Some(true) {
            let last = payload["last"]
                .as_u64()
                .expect("truncated run_records includes last");
            assert!(
                after.is_none_or(|prev| last > prev),
                "run_records cursor did not advance: {payload}"
            );
            after = Some(last);
        } else {
            break;
        }
    }
    records
}

async fn mcp_read_all_outcomes(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
) -> Vec<Value> {
    let mut outcomes = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let mut args = json!({ "run_id": run_id });
        if let Some(cursor) = after {
            args["after"] = json!(cursor);
        }
        let reply = mcp_call_tool(client, "run_outcomes", args).await;
        let payload = reply
            .structured_content
            .as_ref()
            .expect("run_outcomes returns structuredContent");
        let page = payload["outcomes"]
            .as_array()
            .expect("run_outcomes structuredContent.outcomes");
        outcomes.extend(page.iter().cloned());
        if payload["ended"].as_bool() == Some(true) {
            break;
        }
        let next = payload["next"]
            .as_u64()
            .expect("run_outcomes includes next cursor");
        after = Some(next);
    }
    outcomes
}

async fn mcp_export_bytes(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
    dataset: &str,
    format: &str,
) -> (Value, Vec<u8>) {
    let reply = mcp_call_tool(
        client,
        "run_export",
        json!({ "run_id": run_id, "dataset": dataset, "format": format }),
    )
    .await;
    let descriptor = reply
        .structured_content
        .clone()
        .expect("run_export returns structuredContent");
    let link = reply
        .content
        .iter()
        .find_map(ContentBlock::as_resource_link)
        .unwrap_or_else(|| panic!("run_export `{format}` missing resource_link: {reply:?}"));
    assert!(
        link.uri.starts_with("goodfetch://exports/"),
        "unexpected export resource URI: {}",
        link.uri
    );
    let read = client
        .read_resource(ReadResourceRequestParams::new(link.uri.clone()))
        .await
        .unwrap_or_else(|err| panic!("resources/read `{}` failed: {err}", link.uri));
    let bytes = match read
        .contents
        .into_iter()
        .next()
        .expect("export resource has contents")
    {
        ResourceContents::TextResourceContents { text, .. } => text.into_bytes(),
        ResourceContents::BlobResourceContents { blob, .. } => {
            data_encoding::BASE64.decode(blob.as_bytes()).unwrap()
        }
        other => panic!("unexpected export resource contents: {other:?}"),
    };
    (descriptor, bytes)
}

fn verify_mcp_exports(committed: &[Value], exports: &[(String, Value, Vec<u8>)]) {
    let values: Vec<Value> = committed
        .iter()
        .map(|record| record["value"].clone())
        .collect();
    let fields: BTreeSet<String> = values
        .iter()
        .flat_map(|value| value.as_object().unwrap().keys().cloned())
        .collect();
    let mut held = Vec::new();
    for (format, descriptor, bytes) in exports {
        assert_eq!(json!(bytes.len()), descriptor["size"], "{format}");
        let (count, columns): (usize, BTreeSet<String>) = match format.as_str() {
            "json" => {
                let exported: Vec<Value> = serde_json::from_slice(bytes).unwrap();
                assert_eq!(exported, values);
                (exported.len(), fields.clone())
            }
            "csv" => {
                let mut reader = csv::Reader::from_reader(bytes.as_slice());
                let columns = reader
                    .headers()
                    .unwrap()
                    .iter()
                    .map(str::to_owned)
                    .collect();
                (reader.records().map(Result::unwrap).count(), columns)
            }
            _ => {
                let (columns, rows) = parquet_rows(bytes.clone());
                (
                    rows.len(),
                    columns.into_iter().map(|(name, _)| name).collect(),
                )
            }
        };
        held.push((
            format.clone(),
            descriptor["records"].clone(),
            count,
            columns,
        ));
    }
    let expected: Vec<_> = ["json", "csv", "parquet"]
        .iter()
        .map(|format| {
            (
                (*format).to_owned(),
                json!(values.len()),
                values.len(),
                fields.clone(),
            )
        })
        .collect();
    assert_eq!(held, expected);
}

fn run_mcp_journey(transport: McpTransport) {
    let surface = transport.surface();
    let mut run = JourneyRun::start(
        "J-002",
        surface,
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .unwrap_or_else(|err| panic!("J-002's {surface} variant starts: {err}"));
    let runtime = real_time_runtime();
    let mut version = String::new();
    let mut server_name = String::new();
    let mut server_version = String::new();
    let mut session: Option<McpSession> = None;
    let mut followed: Vec<Value> = Vec::new();
    let mut committed: Vec<Value> = Vec::new();
    let mut outcomes: Vec<Value> = Vec::new();
    let mut exports: Vec<(String, Value, Vec<u8>)> = Vec::new();

    run.step(
        "Install Foxhound into a fresh project from the commit's packages alone, with install scripts ignored: the surface's SDK package, or Foxhound's executable on the other surfaces",
        |run| {
            let proving_ground = run.proving_ground().expect("J-002 has a Proving ground");
            run.env().user_configuration(&format!(
                "{}politeness.domain.delay = 0\n",
                proving_ground.description().reaching()
            ));
            run.env().log_level("trace");
            let output = run.command().arg("--version").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            version = String::from_utf8(output.stdout).unwrap();
            let started = McpSession::start(transport, run.env(), run.engine(), &runtime);
            server_name.clone_from(&started.server_name);
            server_version.clone_from(&started.server_version);
            session = Some(started);
        },
    );
    run.step(
        "Crawl the catalog over HTTP with no browser, from its first listing page, turning each page into Markdown",
        |run| {
            let proving_ground = run.proving_ground().expect("J-002 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let client = session.as_ref().expect("MCP session started").client();
            let started = runtime.block_on(mcp_call_tool(
                client,
                "crawl_start",
                json!({
                    "run_id": RUN,
                    "seeds": [{ "url": start, "label": CODE_FREE_LABEL }],
                    "extraction": {
                        "formats": { "markdown": true },
                        "follow": "scope",
                        "fields": fields_read(),
                    },
                    "settings": {
                        "fetch": { "tier": "http" },
                    },
                }),
            ));
            let run_id = started
                .structured_content
                .as_ref()
                .and_then(|v| v["run_id"].as_str())
                .expect("crawl_start returns run_id");
            assert_eq!(run_id, RUN, "{started:?}");
        },
    );
    run.step("Read the crawl's Records as they arrive", |_| {
        let client = session.as_ref().expect("MCP session started").client();
        let (streamed, ended_outcomes) = runtime.block_on(async {
            let records = mcp_read_all_records(client, RUN, CODE_FREE_DATASET).await;
            let outcomes = mcp_read_all_outcomes(client, RUN).await;
            (records, outcomes)
        });
        followed = streamed;
        outcomes = ended_outcomes;
    });
    run.step(
        "Export the crawl's Dataset as JSON, as CSV and as Parquet",
        |_| {
            let active = session.take().expect("MCP session started");
            let client = active.client();
            let (exported, all_committed) = runtime.block_on(async {
                let mut exported = Vec::new();
                for format in ["json", "csv", "parquet"] {
                    let (descriptor, bytes) =
                        mcp_export_bytes(client, RUN, CODE_FREE_DATASET, format).await;
                    exported.push((format.to_owned(), descriptor, bytes));
                }
                let records = mcp_read_all_records(client, RUN, CODE_FREE_DATASET).await;
                (exported, records)
            });
            active
                .stop(&runtime)
                .unwrap_or_else(|err| panic!("MCP session teardown failed: {err}"));
            exports = exported;
            committed = all_committed;
        },
    );

    // If an earlier step failed before Step 4 took ownership, stop and reap the
    // MCP server here so `run.finish()` writes the failed result document
    // cleanly without leaving a live child process behind.
    if let Some(active) = session.take() {
        let _ = active.stop(&runtime);
    }

    run.check(
        "The installed package runs, and reports the commit's Product version, the one Foxhound's executable and every SDK package report",
        |_| {
            assert_eq!(
                version.trim(),
                format!("goodfetch-foxhound {}", env!("CARGO_PKG_VERSION"))
            );
            assert_eq!(server_name, "goodfetch-foxhound");
            assert_eq!(server_version, env!("CARGO_PKG_VERSION"));
        },
    );
    let products: Vec<Value> = committed
        .iter()
        .filter(|record| record["value"]["id"].is_string())
        .map(|record| {
            PRODUCT_FIELDS
                .iter()
                .map(|field| ((*field).to_owned(), record["value"][*field].clone()))
                .collect::<Map<String, Value>>()
                .into()
        })
        .collect();
    run.expect_task(
        "The oracle verifies the crawl's Records",
        &json!({ "status": "success", "records": products }),
    );
    run.check(
        "The crawl fetched every page over HTTP and launched no browser",
        |_| {
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let tiers: BTreeSet<String> = committed
                .iter()
                .map(|record| text(&record["provenance"]["tier"]["tier"]))
                .collect();
            let kinds: BTreeSet<String> = outcomes
                .iter()
                .map(|outcome| text(&outcome["kind"]))
                .collect();
            assert_eq!(
                (tiers, kinds, committed.len() == outcomes.len()),
                (
                    BTreeSet::from(["http".to_owned()]),
                    BTreeSet::from(["succeeded".to_owned()]),
                    true,
                ),
                "{outcomes:?}"
            );
        },
    );
    run.check("Each Record holds its page's Markdown", |_| {
        assert!(
            !committed.is_empty()
                && committed.iter().all(|record| record["value"]["markdown"]
                    .as_str()
                    .is_some_and(|markdown| !markdown.is_empty())),
            "{committed:?}"
        );
    });
    run.check(
        "The Records read as they arrived are the Dataset's, in order from its first, each once",
        |_| {
            let numbers: Vec<Value> = followed
                .iter()
                .map(|record| record["number"].clone())
                .collect();
            let expected: Vec<Value> = (1..=committed.len()).map(|number| json!(number)).collect();
            assert_eq!((numbers, &followed), (expected, &committed));
        },
    );
    run.check(
        "The JSON, CSV and Parquet Exports each hold every Record of the Dataset, with every field",
        |_| verify_mcp_exports(&committed, &exports),
    );
    run.finish()
        .unwrap_or_else(|err| panic!("J-002's {surface} document is written: {err}"))
        .assert_proved();
}

/// J-002 on `mcp-stdio`: drives `goodfetch-foxhound mcp` over stdio to crawl
/// `catalog/1` over HTTP to Markdown with fields, reads Records as they arrive
/// via `run_records`, and exports JSON, CSV and Parquet via `run_export` and
/// `resources/read`.
///
/// Covers: `story:6-276`, `row:SA-01`, `row:CO-18`, `row:CO-25`, `row:CO-27`, `row:CO-29`, `mcp-profile:crawl`
#[test]
fn mcp_stdio() {
    run_mcp_journey(McpTransport::Stdio);
}

/// J-002 on `mcp-http`: drives `goodfetch-foxhound mcp --http` over Streamable
/// HTTP to crawl `catalog/1` over HTTP to Markdown with fields, reads Records
/// as they arrive via `run_records`, and exports JSON, CSV and Parquet via
/// `run_export` and `resources/read`.
///
/// Covers: `story:6-276`, `row:SA-01`, `row:CO-18`, `row:CO-25`, `row:CO-27`, `row:CO-29`, `mcp-profile:crawl`
#[test]
fn mcp_http() {
    run_mcp_journey(McpTransport::Http);
}
