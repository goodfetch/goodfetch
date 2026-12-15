//! J-031, "Crawl with robots.txt turned off and find it in the Run report,
//! the Audit log and the Records' Provenance", on the `cli` surface (ADRs
//! 0063, 0075 and 0086): a person runs a crawl from a program, the test's
//! own client of Foxhound's Attached engine over stdio, with
//! `site_preferences.respect_robots_txt` off and
//! `site_preferences.mark_robots_txt_ignored` on, over a page the Proving
//! ground's robots.txt allows and one it disallows, reads the Run report,
//! exports the Audit log with Foxhound's shipped executable and reads the
//! crawl's Records.

use std::collections::BTreeMap;
use std::path::Path;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{Settings, egress, fetch, network, site_preferences};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRun, CrawlRunReport, DatasetRecord, EngineChoice,
    Foxhound, RunId, Seed, SettingsLayer,
};
use goodfetch_protocol::audit::AuditExported;
use goodfetch_protocol::foxhound::provenance::RobotsTxtMark;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_client::Attached;
use goodfetch_test_support::{DAEMON_DEADLINE, Daemon, JourneyRun, real_time_runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::attached_spawned;
use crate::politeness_records::{HOST, crawl, marks, records, settings};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The person's crawl.
const RUN_ID: &str = "robots-txt-off";

/// Covers: `story:4-117`, `story:4-118`, `row:SC-01`, `row:compliance-site-owner-politeness`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-031", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-031's cli variant starts");
    let mut engine: Option<Attached> = None;
    let mut report = Value::Null;
    let mut exported: Vec<Value> = Vec::new();
    let mut read: Vec<Value> = Vec::new();

    run.step(
        "Run a crawl from a program over a page the site's robots.txt allows and one it disallows, with `site_preferences.respect_robots_txt` turned off and `site_preferences.mark_robots_txt_ignored` turned on for the run, each page's handler pushing a Record",
        |run| {
            let proving_ground = run.proving_ground().expect("J-031 has a Proving ground");
            let mut command = run.env().process_command(run.engine());
            command.arg("attached-engine");
            let mut program = attached_spawned(run.env(), None, &mut command);
            report = crawl(
                &mut program,
                proving_ground,
                RUN_ID,
                &["/catalog/1", "/private/catalog/1"],
                &settings(
                    proving_ground,
                    &json!({ "site_preferences": {
                        "respect_robots_txt": false,
                        "mark_robots_txt_ignored": true,
                    } }),
                ),
            )["result"]
                .clone();
            engine = Some(program);
        },
    );
    run.step("Read the run's report", |_| {
        assert!(!report.is_null(), "the run's report was read");
    });
    run.step("Export the Audit log", |run| {
        let output = run.command().args(["audit", "export"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        exported = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    });
    run.step("Read the crawl's Records", |_| {
        let mut program = engine.take().expect("the program is connected");
        read = records(&mut program, RUN_ID);
        assert!(program.finished());
    });

    run.check(
        "The Run report lists `site_preferences.respect_robots_txt` in `weakened`, set by the run",
        |_| {
            let listed: Vec<Value> = report["weakened"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|weakened| weakened["key"] == "site_preferences.respect_robots_txt")
                .map(|weakened| json!([weakened["value"], weakened["layer"]]))
                .collect();
            assert_eq!(listed, vec![json!([false, "run"])], "{report}");
        },
    );
    run.check(
        "The Audit log holds one `politeness_weakened` entry for the run, naming `site_preferences.respect_robots_txt`, its value `false`, its built-in default `true` and the run's layer",
        |_| {
            let entries: Vec<Value> = exported
                .iter()
                .filter(|entry| entry["kind"] == "politeness_weakened")
                .map(|entry| json!([entry["run_id"], entry["layer"], entry["details"]]))
                .collect();
            assert_eq!(
                entries,
                vec![json!([
                    RUN_ID,
                    "run",
                    {
                        "setting": "site_preferences.respect_robots_txt",
                        "value": false,
                        "default": true,
                    },
                ])]
            );
        },
    );
    run.check(
        "The Record of the disallowed page carries `robots_txt: \"ignored\"` in its Provenance, and the Record of the allowed page carries no mark",
        |_| {
            assert_eq!(
                marks(&read),
                vec![
                    ("/catalog/1".to_owned(), Value::Null),
                    ("/private/catalog/1".to_owned(), json!("ignored")),
                ]
            );
        },
    );
    run.finish()
        .expect("J-031's document is written")
        .assert_proved();
}

/// One page record pushed by the J-031 `sdk-rust` handler.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PageRecord {
    url: String,
}

/// J-031 on `sdk-rust`: runs a crawl through the Rust `goodfetch_foxhound`
/// client against the shipped Foxhound Daemon over an allowed and a disallowed
/// page of `1.access-policy.test` with `site_preferences.respect_robots_txt`
/// off and `site_preferences.mark_robots_txt_ignored` on, reads the Run report,
/// exports the Audit log, and verifies the Records' Provenance.
///
/// Covers: `story:4-117`, `story:4-118`, `row:SC-01`, `row:compliance-site-owner-politeness`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-031",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-031's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));

    let runtime = real_time_runtime();
    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<CrawlRun> = None;
    let mut report: Option<CrawlRunReport> = None;
    let mut exported: Option<AuditExported> = None;
    let mut read_records: Vec<DatasetRecord<PageRecord>> = Vec::new();

    let mut crawl_def = Crawl::new();
    let page = crawl_def.label::<()>("page").unwrap();
    let pages = crawl_def.dataset::<PageRecord>("pages").unwrap();
    let pages_for_handler = pages.clone();
    crawl_def
        .handle(&page, move |ctx: CrawlContext<()>| {
            let pages = pages_for_handler.clone();
            async move {
                ctx.push(
                    &pages,
                    &PageRecord {
                        url: ctx.url().to_owned(),
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run.step(
        "Run a crawl from a program over a page the site's robots.txt allows and one it disallows, with `site_preferences.respect_robots_txt` turned off and `site_preferences.mark_robots_txt_ignored` turned on for the run, each page's handler pushing a Record",
        |run| {
            let proving_ground = run.proving_ground().expect("J-031 has a Proving ground");
            let ip = proving_ground.address().ip().to_string();
            let sdk_settings = Settings::new()
                .set(fetch::TIER, fetch::Tier::Http)
                .set(network::RESOLVE, BTreeMap::from([(HOST.to_owned(), vec![ip])]))
                .set(egress::PRIVATE_RANGES, vec![HOST.to_owned()])
                .set(site_preferences::RESPECT_ROBOTS_TXT, false)
                .set(site_preferences::MARK_ROBOTS_TXT_IGNORED, true);

            let started_daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                .expect("J-031's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);

            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, started) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(
                        &crawl_def,
                        [
                            Seed::new(proving_ground.url(HOST, "/catalog/1"), &page, ()),
                            Seed::new(proving_ground.url(HOST, "/private/catalog/1"), &page, ()),
                        ],
                    )
                    .run_id(&RunId::parse(RUN_ID).unwrap())
                    .settings(sdk_settings)
                    .await
                    .unwrap();
                let finished = crawl_def.serve(&started).await.unwrap();
                assert_eq!(finished.report.lifecycle, Lifecycle::Finished, "{finished:?}");
                (foxhound, started)
            });
            foxhound_handle = Some(foxhound);
            crawl_run = Some(started);
        },
    );

    run.step("Read the run's report", |_| {
        let started = crawl_run.as_ref().expect("crawl started");
        let loaded = runtime.block_on(async { started.report().await.unwrap().into_inner() });
        assert_eq!(loaded.report.lifecycle, Lifecycle::Finished, "{loaded:?}");
        report = Some(loaded);
    });

    run.step("Export the Audit log", |_| {
        let foxhound = foxhound_handle.as_ref().expect("Foxhound connected");
        let raw = runtime.block_on(async {
            foxhound
                .call("audit.export")
                .params(json!({}))
                .await
                .unwrap()
        });
        exported = Some(serde_json::from_value(raw).unwrap());
    });

    run.step("Read the crawl's Records", |_| {
        let started = crawl_run.as_ref().expect("crawl started");
        read_records = runtime.block_on(async {
            started
                .records(&pages)
                .try_collect::<Vec<DatasetRecord<PageRecord>>>()
                .await
                .unwrap()
        });
    });

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        runtime.block_on(foxhound.close()).unwrap();
    }
    if let Some(daemon) = daemon_handle.take() {
        daemon
            .stop(run.env())
            .expect("J-031's Foxhound Daemon stops");
    }

    run.check(
        "The Run report lists `site_preferences.respect_robots_txt` in `weakened`, set by the run",
        |_| {
            let report = report.as_ref().expect("run report read");
            let listed: Vec<(Value, SettingsLayer)> = report
                .report
                .weakened
                .iter()
                .filter(|weakened| weakened.key == "site_preferences.respect_robots_txt")
                .map(|weakened| (weakened.value.clone(), weakened.layer))
                .collect();
            assert_eq!(
                listed,
                vec![(json!(false), SettingsLayer::Run)],
                "{report:?}"
            );
        },
    );

    run.check(
        "The Audit log holds one `politeness_weakened` entry for the run, naming `site_preferences.respect_robots_txt`, its value `false`, its built-in default `true` and the run's layer",
        |_| {
            let exported = exported.as_ref().expect("audit log exported");
            let entries: Vec<(Option<&str>, Option<SettingsLayer>, &Value)> = exported
                .entries
                .iter()
                .filter(|entry| entry.entry.kind == "politeness_weakened")
                .map(|entry| {
                    (
                        entry.entry.run_id.as_ref().map(RunId::as_str),
                        entry.entry.layer,
                        &entry.entry.details,
                    )
                })
                .collect();
            let expected_details = json!({
                "setting": "site_preferences.respect_robots_txt",
                "value": false,
                "default": true,
            });
            assert_eq!(
                entries,
                vec![(Some(RUN_ID), Some(SettingsLayer::Run), &expected_details)],
                "{exported:?}"
            );
        },
    );

    run.check(
        "The Record of the disallowed page carries `robots_txt: \"ignored\"` in its Provenance, and the Record of the allowed page carries no mark",
        |_| {
            let mut found: Vec<(String, Option<RobotsTxtMark>)> = read_records
                .iter()
                .map(|record| {
                    let rest = record.value.url.split_once(HOST).unwrap().1;
                    let path = rest[rest.find('/').unwrap()..].to_owned();
                    (path, record.provenance.robots_txt)
                })
                .collect();
            found.sort_by(|left, right| left.0.cmp(&right.0));
            assert_eq!(
                found,
                vec![
                    ("/catalog/1".to_owned(), None),
                    ("/private/catalog/1".to_owned(), Some(RobotsTxtMark::Ignored)),
                ],
                "{read_records:?}"
            );
        },
    );

    run.finish()
        .expect("J-031's sdk-rust document is written")
        .assert_proved();
}
