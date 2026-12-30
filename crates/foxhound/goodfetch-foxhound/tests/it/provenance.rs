//! Dataset and Record conformance cases of a Record's Provenance and of
//! Secret masking, on Foxhound's executable over stdio (spec #581's seam:
//! the protocol; ADRs 0045, 0047, 0052, 0092, 0103, 0119 and 0123): every
//! Record `run.records` reads names in its Provenance the crawl request
//! that produced it, the tier its document was fetched on and how that
//! tier was chosen, the encoding the document was read in and where it
//! came from, and the Clean-up rules the Run holds to; it names no Wall,
//! payment, Response cache or Response recording where none was met, and
//! no Value transform where the handler parsed its own values. A Record
//! pushed holding a value the Run resolved is kept as `%name%`, in the
//! Dataset and in its rejection table alike, and the Secret canary is
//! found nowhere in the Run's folder nor in an Export of the Dataset,
//! JSON, a gzip CSV or an XLSX workbook (ADR 0067).

use std::collections::BTreeSet;

use goodfetch_test_client::Attached;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv};
use serde_json::{Value, json};

use crate::attached_with;
use crate::exports::save_as;
use crate::fetch_tiers::{provenance, settings};
use crate::frontier::{Inside, crawl_from};
use crate::run_file;
use crate::site::Site;

/// The Proving ground's seed.
const SEED: u64 = 972;

/// The `encodings` family's host.
const ENCODINGS: &str = "encodings.test";

/// The variable the Run's key-encryption key is read from.
const KEY_VARIABLE: &str = "GF_TEST_RUN_KEY";

/// `ctx.push(dataset, record)` from the attempt `handle` gave: its reply.
pub(crate) fn push(inside: &mut Inside<'_>, handle: &Value, dataset: &str, data: &Value) -> Value {
    inside.call(
        "crawl_request.push",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": dataset,
            "records": [data],
        }),
    )
}

/// Every Record of `dataset` of the Run `run_id`, as `run.records` reads
/// them, granted credit for all at once.
pub(crate) fn records(engine: &mut Attached, run_id: &str, dataset: &str) -> Vec<Value> {
    read_records(engine, &json!({ "run_id": run_id, "dataset": dataset }))
}

/// The Records of `dataset` of the live Run `run_id` through the number
/// `through`, as `run.records` reads them once that many committed.
pub(crate) fn records_through(
    engine: &mut Attached,
    run_id: &str,
    dataset: &str,
    through: u64,
) -> Vec<Value> {
    read_records(
        engine,
        &json!({ "run_id": run_id, "dataset": dataset, "through": through }),
    )
}

/// The Records `run.records` reads with `params`, granted credit for all
/// at once.
fn read_records(engine: &mut Attached, params: &Value) -> Vec<Value> {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "records", "method": "run.records", "params": params,
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "records", "credits": 1000 },
    }));
    let mut read = Vec::new();
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the reader answered");
        if message["method"] == "$/record" {
            read.push(message["params"]["record"].clone());
        } else if message["id"] == "records" {
            assert!(message.get("result").is_some(), "{message}");
            return read;
        }
    }
}

/// Every Record of a crawl's Dataset names its crawl request, its tier
/// and how it was chosen, its document's encoding and where that came
/// from, and the Clean-up rules version the Run holds to, which its Run
/// trace names; with no Wall, payment, replayed response or Value
/// transform met, it names none.
///
/// Covers: `story:6-273`, `story:6-265`, `operation:run.records`, `setting:fetch.tier`
#[test]
fn every_record_names_its_request_tier_encoding_and_clean_up_rules_in_its_provenance() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let seeds: Vec<Value> = ["shift-jis", "utf-16-bom"]
        .iter()
        .map(|page| {
            json!({
                "url": proving_ground.url(ENCODINGS, &format!("/pages/{page}")),
                "label": "page",
            })
        })
        .collect();
    let settings = settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        }),
    );

    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "traced",
            "seeds": seeds,
            "settings": settings,
            "datasets": [{ "name": "pages" }],
            "labels": { "page": {} },
        }),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].clone();
            let pushed = push(inside, handle, "pages", &json!({ "url": url }));
            assert!(pushed.get("result").is_some(), "{pushed}");
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let read = records(&mut engine, "traced", "pages");
    assert!(engine.finished());

    let clean_up = provenance(&env, "traced", "clean_up_rules");
    let digest = &clean_up.first().expect("the Run names its Clean-up rules")["digest"];
    assert!(
        digest
            .as_str()
            .is_some_and(|digest| digest.starts_with("sha256:")),
        "{clean_up:?}"
    );
    let mut named: Vec<Value> = read
        .iter()
        .map(|record| {
            let url = record["value"]["url"].as_str().unwrap();
            json!({
                "page": url.rsplit('/').next(),
                "names_its_request": record["provenance"]["request_id"] == record["request_id"]
                    && record["request_id"].is_string(),
                "provenance": {
                    "tier": record["provenance"]["tier"],
                    "encoding": record["provenance"]["encoding"],
                    "clean_up_rules": record["provenance"]["clean_up_rules"],
                    "origin": record["provenance"].get("origin"),
                    "wall": record["provenance"].get("wall"),
                    "payment": record["provenance"].get("payment"),
                    "value_transforms": record["provenance"]["value_transforms"],
                },
            })
        })
        .collect();
    named.sort_by_key(|named| named["page"].as_str().unwrap_or_default().to_owned());
    let forced = json!({ "tier": "http", "chosen": "forced", "forced_by": "run" });
    assert_eq!(
        named,
        [
            (
                "shift-jis",
                json!({ "encoding": "Shift_JIS", "source": "header" })
            ),
            (
                "utf-16-bom",
                json!({ "encoding": "UTF-16LE", "source": "bom" })
            ),
        ]
        .map(|(page, encoding)| json!({
            "page": page,
            "names_its_request": true,
            "provenance": {
                "tier": forced,
                "encoding": encoding,
                "clean_up_rules": digest,
                "origin": null,
                "wall": null,
                "payment": null,
                "value_transforms": [],
            },
        }))
        .to_vec()
    );
}

/// The Export of `dataset` of `run_id` in `format`, compressed as
/// `compression` says, saved in the test's folder: its bytes.
fn saved_export(
    env: &TestEnv,
    engine: &mut Attached,
    (run_id, dataset): (&str, &str),
    format: &str,
    compression: &str,
) -> Vec<u8> {
    let exported = engine.call(
        "export",
        "run.export",
        &json!({ "run_id": run_id, "dataset": dataset, "format": format, "compression": compression }),
        &mut |_| None,
    );
    let path = env
        .folder()
        .join(format!("{dataset}.{format}.{compression}"));
    let saved = save_as(engine, &exported["result"]["export_id"], &path);
    assert!(saved.get("result").is_some(), "{exported}\n{saved}");
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads the Export the engine saved"
    )]
    std::fs::read(&path).unwrap()
}

/// The text of every part of the ZIP `bytes`, such as an XLSX workbook's
/// sheets and shared strings, decompressed, each named by its path.
fn zip_parts(bytes: Vec<u8>) -> Vec<(String, Vec<u8>)> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|index| {
            let mut part = archive.by_index(index).unwrap();
            let mut text = Vec::new();
            std::io::Read::read_to_end(&mut part, &mut text).unwrap();
            (part.name().unwrap().into_owned(), text)
        })
        .collect()
}

/// The Exports of `dataset` as JSON, as a CSV compressed with gzip and as
/// an XLSX workbook, read decompressed: the JSON file, the CSV text and
/// each part of the workbook, each named, with the format it came from.
fn decompressed_exports(
    env: &TestEnv,
    engine: &mut Attached,
    dataset: (&str, &str),
) -> Vec<(&'static str, String, Vec<u8>)> {
    let json_export = saved_export(env, engine, dataset, "json", "none");
    let csv_export = saved_export(env, engine, dataset, "csv", "gzip");
    let xlsx_export = saved_export(env, engine, dataset, "xlsx", "none");
    let mut csv_text = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(csv_export.as_slice()),
        &mut csv_text,
    )
    .unwrap();
    let mut exports = vec![
        ("json", format!("{}.json", dataset.1), json_export),
        ("csv", format!("{}.csv", dataset.1), csv_text),
    ];
    exports.extend(
        zip_parts(xlsx_export)
            .into_iter()
            .map(|(name, text)| ("xlsx", name, text)),
    );
    exports
}

/// A Record pushed holding a value the Run resolved, here its
/// key-encryption key, which `run_state.key_reference` names, is kept as
/// `%run_state.key_reference%` in its Dataset, as is one its schema
/// refused in the Dataset's rejection table; `run.records` reads it so,
/// and the canary is found
/// nowhere in the Run's folder nor in the Dataset's Exports: JSON, a CSV
/// compressed with gzip, and an XLSX workbook, each part of it read
/// decompressed, each holding the placeholder instead (ticket #972).
///
/// Covers: `story:6-275`, `operation:crawl_request.push`, `operation:run.records`, `operation:run.export`, `operation:export.save_as`
#[test]
fn a_record_holding_a_resolved_secret_value_is_kept_with_its_placeholder() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    env.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    let site = Site::start(&env);
    let mut engine = attached_with(&env, None, |command| {
        command.env(KEY_VARIABLE, &key);
    })
    .settings_by_default(&site.settings());
    let said = format!("the key is {key}");

    let finished = crawl_from(
        &mut engine,
        &json!({
            "labels": { "page": {} },
            "run_id": "reflected",
            "seeds": [{ "url": site.page("/"), "label": "page" }],
            "datasets": [{
                "name": "pages",
                "schema": { "type": "object", "properties": { "count": { "type": "number" } } },
            }],
        }),
        &mut |inside, handle| {
            for data in [json!({ "said": said }), json!({ "answered": said })] {
                let pushed = push(inside, handle, "pages", &data);
                assert!(pushed.get("result").is_some(), "{pushed}");
            }
            let refused = push(inside, handle, "pages", &json!({ "count": said }));
            assert_eq!(
                refused["error"]["data"]["code"], "record_invalid",
                "{refused}"
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let read: Vec<Value> = records(&mut engine, "reflected", "pages")
        .into_iter()
        .map(|record| record["value"].clone())
        .collect();
    let exports = decompressed_exports(&env, &mut engine, ("reflected", "pages"));
    assert!(engine.finished());
    let holding: BTreeSet<&str> = exports
        .iter()
        .filter(|(_, _, bytes)| {
            String::from_utf8_lossy(bytes).contains("%run_state.key_reference%")
        })
        .map(|(format, _, _)| *format)
        .collect();
    assert_eq!(holding, BTreeSet::from(["csv", "json", "xlsx"]));
    let exported: Vec<Output<'_>> = exports
        .iter()
        .map(|(_, name, bytes)| Output::Bytes { name, bytes })
        .collect();
    assert_eq!(canaries.leaks(&exported).unwrap(), Vec::new());

    let placeholder = "the key is %run_state.key_reference%";
    let data_of = |table: &str| -> Vec<String> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
        )]
        run_file(&env, "reflected")
            .prepare(&format!("SELECT data FROM {table} ORDER BY number"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let (kept, rejected) = (data_of("records"), data_of("rejected_records"));
    assert_eq!(
        (
            read,
            kept,
            rejected,
            canaries
                .leaks(&[Output::Path(&HomeLayout::of(env.home()).runs())])
                .unwrap()
        ),
        (
            vec![
                json!({ "said": placeholder }),
                json!({ "answered": placeholder })
            ],
            vec![
                json!({ "said": placeholder }).to_string(),
                json!({ "answered": placeholder }).to_string(),
            ],
            vec![json!({ "count": placeholder }).to_string()],
            Vec::new(),
        )
    );
}

/// What one in-memory code-free crawl run with `extraction.removal_share: "exact"`
/// produced: report, Audit JSONL, extracted Markdown by URL, per-Record Provenance,
/// trace Provenance lines, and F1 counted-work metrics (#4887).
struct CleanedCrawlOutcome {
    report: Value,
    audit_jsonl: String,
    markdown_by_url: std::collections::BTreeMap<String, String>,
    record_provenances: Vec<Value>,
    trace_provenance: Vec<Value>,
    parses: u64,
    readability_runs: u64,
    share_readability_runs: u64,
    tree_copies: u64,
    analysis_handoffs: u64,
}

fn cleaned_exact_tiers() -> goodfetch_fetch_tier::FetchTiers {
    use goodfetch_memory_site::{MemorySite, Page};

    let page_html = |title: &str, body: &str, next: Option<&str>| {
        let link = next
            .map(|href| format!(r#"<p><a href="{href}">Next article</a></p>"#))
            .unwrap_or_default();
        Page::html(format!(
            "<!doctype html><html><head><title>{title}</title></head><body>\
             <article><h1>{title}</h1>\
             <div class=\"ad--banner\"><p>Promotional banner text removed by EasyList cosmetic rules.</p></div>\
             <p>{body}</p>\
             <p>Second detailed paragraph with enough readable text so main content extraction stays non-empty and stable across every page.</p>\
             {link}</article></body></html>"
        ))
    };

    MemorySite::new(move |url| match url.path() {
        "/" => page_html(
            "Seed Article",
            "Seed article body describing coastal winds and braided lines in clear detail.",
            Some("/p1"),
        ),
        "/p1" => page_html(
            "Page One",
            "First page body discussing bridle knots, tension checks, and light air launch angles.",
            Some("/p2"),
        ),
        "/p2" => page_html(
            "Page Two",
            "Second page body covering reel selection, line wear, and steady ridge flying.",
            Some("/p3"),
        ),
        "/p3" => page_html(
            "Page Three",
            "Third page body summarizing storage care, salt rinses, and seasonal maintenance.",
            None,
        ),
        _ => Page::not_found(),
    })
    .tiers()
}

async fn drive_cleaned_exact_client(
    dialer: goodfetch_engine::transport::InMemoryDialer,
    version: goodfetch_protocol::connection::ProductVersion,
    run_id: &str,
    logs_provenance: bool,
    block_classification: bool,
) -> (Value, String) {
    use goodfetch_engine::transport;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::Surface;
    use goodfetch_test_client::Hello;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = BufReader::new(reader).lines();
    let send = async |writer: &mut transport::ConnectionWriter, message: &Value| {
        writer
            .write_all(message.to_string().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
    };
    send(
        &mut writer,
        &Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Rust)
            .with(|params| params.product_version = version.clone())
            .message(),
    )
    .await;
    send(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "crawl.start",
            "params": {
                "run_id": run_id,
                "seeds": [{ "url": "https://kites.test/", "label": "page" }],
                "datasets": [],
                "extraction": {
                    "formats": { "markdown": true },
                    "follow": "scope",
                },
                "settings": {
                    "dataset": { "records": true },
                    "extraction": { "removal_share": "exact" },
                    "provenance": { "log": logs_provenance },
                    "frontier": { "learning": false },
                    "fetch": {
                        "tier": "http",
                        "block_classification": block_classification,
                    },
                    "network": { "resolve": { "kites.test": ["127.0.0.1"] } },
                    "egress": { "private_ranges": ["kites.test"] },
                    "politeness": { "domain": { "delay": 0 } },
                    "crawl": { "handler": { "concurrency": 1 } },
                },
            },
        }),
    )
    .await;

    let mut report = Value::Null;
    let mut audit_jsonl = String::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        let message: Value = serde_json::from_str(&line).unwrap();
        let id = message["id"].as_str().unwrap_or_default();
        if id == "start" {
            assert!(message.get("result").is_some(), "{message}");
            send(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }),
            )
            .await;
        } else if id == "finish" {
            assert!(message.get("result").is_some(), "{message}");
            report = message["result"].clone();
            send(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "audit",
                    "method": "audit.export",
                    "params": {},
                }),
            )
            .await;
        } else if id == "audit" {
            assert!(message.get("result").is_some(), "{message}");
            audit_jsonl = serde_json::to_string(&message["result"]["entries"]).unwrap();
            break;
        }
    }
    writer.shutdown().await.unwrap();
    while let Ok(Some(_)) = lines.next_line().await {}
    (report, audit_jsonl)
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test reads its own run file and trace file after the engine exits (ADR 0140)"
)]
fn read_cleaned_records_and_trace(
    env: &TestEnv,
    run_id: &str,
) -> (
    std::collections::BTreeMap<String, String>,
    Vec<Value>,
    Vec<Value>,
) {
    let connection = run_file(env, run_id);
    let mut statement = connection
        .prepare("SELECT data, provenance FROM records WHERE dataset = 'pages' ORDER BY number")
        .unwrap();
    let mut markdown_by_url = std::collections::BTreeMap::new();
    let mut record_provenances = Vec::new();
    for row in statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
    {
        let (data_text, prov_text) = row.unwrap();
        let data: Value = serde_json::from_str(&data_text).unwrap();
        let prov: Value = serde_json::from_str(&prov_text).unwrap();
        let url = data["url"].as_str().unwrap().to_owned();
        let markdown = data["markdown"].as_str().unwrap().to_owned();
        markdown_by_url.insert(url, markdown);
        record_provenances.push(prov);
    }

    let trace_path = HomeLayout::of(env.home())
        .run_trace(run_id, goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let trace_provenance = std::fs::read_to_string(trace_path)
        .map(|text| {
            text.lines()
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        })
        .unwrap_or_default();

    (markdown_by_url, record_provenances, trace_provenance)
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test uses deterministic paused clock and seeded entropy (ADR 0059)"
)]
fn run_cleaned_exact_crawl(
    run_id: &str,
    logs_provenance: bool,
    block_classification: bool,
) -> CleanedCrawlOutcome {
    use goodfetch_counted_work::Row;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(cleaned_exact_tiers());
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(metrics);
    let (report, audit_jsonl) = goodfetch_test_support::runtime().block_on(async {
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let clock = Clock::paused(env.start_time());
        let _subscriber =
            tracing::subscriber::set_default(goodfetch_test_support::subscriber(move || {
                clock.wall()
            }));
        let (network, dialer) = transport::in_memory();
        let (served, done) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            drive_cleaned_exact_client(
                dialer,
                version,
                run_id,
                logs_provenance,
                block_classification,
            )
        );
        served.unwrap();
        done
    });

    let (markdown_by_url, record_provenances, trace_provenance) =
        read_cleaned_records_and_trace(&env, run_id);

    CleanedCrawlOutcome {
        report,
        audit_jsonl,
        markdown_by_url,
        record_provenances,
        trace_provenance,
        parses: work.read(Row::PageParses),
        readability_runs: work.read(Row::PageReadabilityRuns),
        share_readability_runs: work.read(Row::PageShareReadabilityRuns),
        tree_copies: work.read(Row::PageTreeCopies),
        analysis_handoffs: work.read(Row::PageAnalysisHandoffs),
    }
}

/// With `extraction.removal_share: "exact"`, `formats: { markdown: true }`, and
/// `dataset.records: true`, turning `provenance.log` off delivers identical
/// cleaned Markdown and retains per-Record Provenance while skipping the exact
/// untouched-page read (`F1.share_readability_runs == 0`) and `formats` trace
/// assembly, preserving Audit events, warnings, Verdict, and independent
/// `fetch.block_classification` behavior (#4887).
///
/// Covers: `setting:provenance.log`, `setting:extraction.removal_share`, `setting:dataset.records`, `setting:fetch.block_classification`
#[test]
fn provenance_log_off_skips_exact_share_and_trace_while_delivering_cleaned_markdown() {
    fn warning_codes(report: &Value) -> Vec<&str> {
        report["warnings"]
            .as_array()
            .map(|list| list.iter().filter_map(|w| w["code"].as_str()).collect())
            .unwrap_or_default()
    }
    fn weakened_keys(report: &Value) -> Vec<&str> {
        report["weakened"]
            .as_array()
            .map(|list| list.iter().filter_map(|s| s["key"].as_str()).collect())
            .unwrap_or_default()
    }
    fn verdict_reasons(report: &Value) -> Vec<&str> {
        report["verdict_reasons"]
            .as_array()
            .map(|list| list.iter().filter_map(|r| r["code"].as_str()).collect())
            .unwrap_or_default()
    }

    let log_on = run_cleaned_exact_crawl("exact-log-on", true, true);
    let log_off = run_cleaned_exact_crawl("exact-log-off", false, true);
    let log_and_block_off = run_cleaned_exact_crawl("exact-log-block-off", false, false);

    assert_eq!(log_on.report["requests"]["succeeded"], json!(4));
    assert_eq!(log_on.report["verdict"], json!("verified"));
    assert_eq!(log_on.markdown_by_url.len(), 4);
    assert_eq!(log_on.record_provenances.len(), 4);
    for (url, md) in &log_on.markdown_by_url {
        assert!(
            !md.trim().is_empty(),
            "expected non-empty markdown for {url}"
        );
        assert!(
            !md.contains("Promotional banner text"),
            "cosmetic rule must remove .ad--banner on {url}: {md}"
        );
    }
    let formats_entries: Vec<&Value> = log_on
        .trace_provenance
        .iter()
        .filter(|entry| entry["action"] == "formats")
        .collect();
    assert_eq!(
        formats_entries.len(),
        4,
        "logging on must emit 4 formats Provenance entries: {:?}",
        log_on.trace_provenance
    );
    for entry in &formats_entries {
        assert_eq!(entry["share_measure"], json!("exact"), "{entry}");
        assert!(
            entry["removed"]
                .as_array()
                .is_some_and(|removed| !removed.is_empty()),
            "expected cosmetic removal recorded in {entry}"
        );
    }
    assert_eq!(
        log_on.share_readability_runs, 4,
        "exact share with provenance.log=true must run 4 untouched-page readability reads"
    );

    // Logging off: identical cleaned Markdown and retained per-Record Provenance,
    // zero exact-share readability reads, zero trace provenance entries, fewer tree copies.
    assert_eq!(log_off.report["requests"]["succeeded"], json!(4));
    assert_eq!(log_off.report["verdict"], json!("verified"));
    assert_eq!(log_off.markdown_by_url, log_on.markdown_by_url);
    assert_eq!(log_off.record_provenances.len(), 4);
    assert!(
        log_off.trace_provenance.is_empty(),
        "provenance.log=false must emit no trace provenance lines: {:?}",
        log_off.trace_provenance
    );
    assert_eq!(
        log_off.share_readability_runs, 0,
        "provenance.log=false must skip ShareMeasure::Exact extra untouched-page reads"
    );
    assert_eq!(log_off.readability_runs, log_on.readability_runs);
    assert_eq!(log_off.analysis_handoffs, log_on.analysis_handoffs);
    assert!(
        log_off.parses + log_off.tree_copies < log_on.parses + log_on.tree_copies,
        "provenance.log=false must avoid exact-share extra parse/tree copy (off: parses={}, copies={}; on: parses={}, copies={})",
        log_off.parses,
        log_off.tree_copies,
        log_on.parses,
        log_on.tree_copies
    );
    assert!(warning_codes(&log_off.report).contains(&"provenance_off"));
    assert!(!warning_codes(&log_off.report).contains(&"records_off"));
    assert!(!warning_codes(&log_off.report).contains(&"block_classification_off"));
    assert!(weakened_keys(&log_off.report).contains(&"provenance.log"));
    assert!(log_off.audit_jsonl.contains("provenance.log"));

    // Independent block_classification=false flips Verdict to needs_review while
    // keeping provenance_off warning and cleaned Markdown delivery intact.
    assert_eq!(log_and_block_off.report["requests"]["succeeded"], json!(4));
    assert_eq!(log_and_block_off.report["verdict"], json!("needs_review"));
    assert!(verdict_reasons(&log_and_block_off.report).contains(&"fetch.block_classification"));
    assert!(warning_codes(&log_and_block_off.report).contains(&"provenance_off"));
    assert!(warning_codes(&log_and_block_off.report).contains(&"block_classification_off"));
    assert_eq!(log_and_block_off.markdown_by_url, log_on.markdown_by_url);
    assert_eq!(log_and_block_off.share_readability_runs, 0);
}

fn site_preferences_memory_tiers() -> goodfetch_fetch_tier::FetchTiers {
    use goodfetch_memory_site::{MemorySite, Page};

    let doc = |title: &str| {
        Page::html(format!(
            "<!doctype html><html><head><title>{title}</title></head><body>\
             <article><h1>{title}</h1>\
             <p>Detailed article body describing response-header Site preferences recording in Foxhound Provenance.</p>\
             </article></body></html>"
        ))
    };

    MemorySite::new(move |url| match url.path() {
        "/none" => doc("No Preference Headers")
            .with_header("Content-Usage", "Train-AI=n")
            .with_header("tdm-reservation", "maybe"),
        "/both" => doc("Both Headers")
            .with_header("Content-Usage", "ai-use=n, train-ai=n")
            .with_header("Content-Usage", "train-ai=y")
            .with_header("tdm-reservation", "1"),
        "/not-reserved" => doc("Not Reserved").with_header("tdm-reservation", "0"),
        _ => Page::not_found(),
    })
    .tiers()
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test uses deterministic paused clock and reads its own run file and trace after the engine exits"
)]
fn run_memory_site_prefs_crawl(
    run_id: &str,
    site_preferences: Option<Value>,
) -> (Value, std::collections::BTreeMap<String, Value>, Vec<Value>) {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{ProductVersion, Surface};
    use goodfetch_test_client::Hello;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let env = TestEnv::new();
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(site_preferences_memory_tiers());
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());

    let report = goodfetch_test_support::runtime().block_on(async {
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let clock = Clock::paused(env.start_time());
        let _subscriber =
            tracing::subscriber::set_default(goodfetch_test_support::subscriber(move || {
                clock.wall()
            }));
        let (network, dialer) = transport::in_memory();
        let drive = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let send = async |writer: &mut transport::ConnectionWriter, message: &Value| {
                writer
                    .write_all(message.to_string().as_bytes())
                    .await
                    .unwrap();
                writer.write_all(b"\n").await.unwrap();
            };
            send(
                &mut writer,
                &Hello::needing(Product::Foxhound)
                    .id("hello")
                    .surface(Surface::Rust)
                    .with(|params| params.product_version = version.clone())
                    .message(),
            )
            .await;
            let mut settings = serde_json::Map::from_iter([
                ("dataset".to_owned(), json!({ "records": true })),
                ("frontier".to_owned(), json!({ "learning": false })),
                ("fetch".to_owned(), json!({ "tier": "http" })),
                (
                    "network".to_owned(),
                    json!({ "resolve": { "prefs.test": ["127.0.0.1"] } }),
                ),
                (
                    "egress".to_owned(),
                    json!({ "private_ranges": ["prefs.test"] }),
                ),
                ("politeness".to_owned(), json!({ "domain": { "delay": 0 } })),
                (
                    "crawl".to_owned(),
                    json!({ "handler": { "concurrency": 1 } }),
                ),
            ]);
            if let Some(prefs) = site_preferences {
                settings.insert("site_preferences".to_owned(), prefs);
            }
            send(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "start",
                    "method": "crawl.start",
                    "params": {
                        "run_id": run_id,
                        "seeds": [
                            { "url": "https://prefs.test/none", "label": "page" },
                            { "url": "https://prefs.test/both", "label": "page" },
                            { "url": "https://prefs.test/not-reserved", "label": "page" },
                        ],
                        "datasets": [],
                        "extraction": { "formats": { "markdown": true } },
                        "settings": Value::Object(settings),
                    },
                }),
            )
            .await;
            let mut report = Value::Null;
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let id = message["id"].as_str().unwrap_or_default();
                if id == "start" {
                    assert!(message.get("result").is_some(), "{message}");
                    send(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": "finish",
                            "method": "run.finish",
                            "params": { "run_id": run_id },
                        }),
                    )
                    .await;
                } else if id == "finish" {
                    assert!(message.get("result").is_some(), "{message}");
                    report = message["result"].clone();
                    break;
                }
            }
            writer.shutdown().await.unwrap();
            while let Ok(Some(_)) = lines.next_line().await {}
            report
        };
        let (served, report) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            drive
        );
        served.unwrap();
        report
    });

    let connection = run_file(&env, run_id);
    let mut statement = connection
        .prepare("SELECT data, provenance FROM records WHERE dataset = 'pages' ORDER BY number")
        .unwrap();
    let mut prov_by_url = std::collections::BTreeMap::new();
    for row in statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
    {
        let (data_text, prov_text) = row.unwrap();
        let data: Value = serde_json::from_str(&data_text).unwrap();
        let prov: Value = serde_json::from_str(&prov_text).unwrap();
        prov_by_url.insert(data["url"].as_str().unwrap().to_owned(), prov);
    }

    let fetch_tier_entries = provenance(&env, run_id, "fetch_tier");
    (report, prov_by_url, fetch_tier_entries)
}

/// Foxhound records `purpose` (defaulting to `search` and preserving explicit
/// choices even when `respect_use_signals` is `false`) and canonical HTTP
/// response-header `site_preferences` (`Content-Usage` repeated/last-valid-wins
/// and `tdm-reservation`), omitting `site_preferences` when no valid headers
/// were sent, identically in per-Record `RecordProvenance` and
/// `trace/provenance.jsonl` `fetch_tier` entries (#4063).
///
/// Covers: `setting:site_preferences.purpose`, `setting:site_preferences.respect_use_signals`, `setting:fetch.tier`
#[test]
fn record_and_trace_provenance_record_purpose_and_response_site_preferences() {
    let assert_run = |run_id: &str, setting: Option<Value>, expected_purpose: &str| {
        let (report, prov_by_url, fetch_tiers) = run_memory_site_prefs_crawl(run_id, setting);
        assert_eq!(report["requests"]["succeeded"], json!(3), "{report}");
        assert_eq!(prov_by_url.len(), 3, "{prov_by_url:?}");
        assert_eq!(fetch_tiers.len(), 3, "{fetch_tiers:?}");

        let trace_for = |request_id: &str| {
            fetch_tiers
                .iter()
                .find(|entry| entry["crawl_request_id"] == json!(request_id))
                .unwrap_or_else(|| {
                    panic!("missing fetch_tier trace for {request_id}: {fetch_tiers:?}")
                })
        };

        let none_prov = &prov_by_url["https://prefs.test/none"];
        let none_trace = trace_for(none_prov["request_id"].as_str().unwrap());
        assert_eq!(none_prov["purpose"], json!(expected_purpose));
        assert!(none_prov.get("site_preferences").is_none(), "{none_prov}");
        assert_eq!(none_trace["purpose"], json!(expected_purpose));
        assert!(none_trace.get("site_preferences").is_none(), "{none_trace}");

        let expected_both = json!({
            "content_usage": { "ai-use": false, "train-ai": true },
            "tdm_reservation": "reserved",
        });
        let both_prov = &prov_by_url["https://prefs.test/both"];
        let both_trace = trace_for(both_prov["request_id"].as_str().unwrap());
        assert_eq!(both_prov["purpose"], json!(expected_purpose));
        assert_eq!(both_prov["site_preferences"], expected_both);
        assert_eq!(both_trace["purpose"], json!(expected_purpose));
        assert_eq!(both_trace["site_preferences"], expected_both);

        let expected_not_reserved = json!({ "tdm_reservation": "not_reserved" });
        let nr_prov = &prov_by_url["https://prefs.test/not-reserved"];
        let nr_trace = trace_for(nr_prov["request_id"].as_str().unwrap());
        assert_eq!(nr_prov["purpose"], json!(expected_purpose));
        assert_eq!(nr_prov["site_preferences"], expected_not_reserved);
        assert_eq!(nr_trace["purpose"], json!(expected_purpose));
        assert_eq!(nr_trace["site_preferences"], expected_not_reserved);
    };

    // Default `purpose: "search"`, `respect_use_signals: false`.
    assert_run("prefs-default-search", None, "search");
    // Explicit `purpose: "ai-train"` with `respect_use_signals: false`.
    assert_run(
        "prefs-ai-train-unhonoured",
        Some(json!({ "purpose": "ai-train", "respect_use_signals": false })),
        "ai-train",
    );
}
