//! J-032, "Crawl a site whose certificate is invalid by listing its domain
//! for trust on first use, and see the crawl stop when the key changes
//! until I accept it", on the `cli` surface (ADRs 0042, 0063 and 0075;
//! spec #565, ticket #680): a program of the person's, a Client speaking
//! the protocol to Foxhound's shipped executable as an Attached engine,
//! crawls the Proving ground's expired host on the `http` tier, listing
//! `certificates.test` for trust on first use in the crawl's settings. A
//! second Proving ground, on another seed, then serves the same host with
//! another key; the person accepts it with `certs accept` in a
//! pseudo-terminal, and the next crawl fetches the host again. The result
//! document is read back as every reader reads it.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, egress, fetch, network, politeness, site_preferences, tls,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, DatasetRecord, EngineChoice,
    ErrorCode, Foxhound, OutcomeKind, RunId, Seed,
};
use goodfetch_protocol::foxhound::provenance::CertificateExceptionKind;
use goodfetch_protocol::journey::Journey;
use goodfetch_protocol::result_document::{
    LoadedDocument, ResultDocument, read, read_journey_document,
};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_client::Attached;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, ReceivedRequests, pty, real_time_runtime,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::attached_spawned;
use crate::fetch_tiers::settings;
use crate::frontier::crawl_from;
use crate::provenance::{push, records};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The site: the Proving ground's host whose certificate expired.
const HOST: &str = "expired.certificates.test";

/// The seed of the Proving ground that serves the site under another key,
/// which no Journey uses.
const CHANGED_SEED: u64 = 1032;

/// The site's root on `proving_ground`.
fn site(proving_ground: &ProvingGround) -> String {
    format!("https://{HOST}:{}/", proving_ground.address().port())
}

/// What one crawl of the site left: its request's outcome, as its kind and
/// error codes, and its Records' Provenance marks.
#[derive(Debug, Default)]
struct Crawled {
    outcome: Value,
    marks: Vec<Value>,
}

/// Crawls the site on `proving_ground` as the Run `run_id` from a program
/// driving `engine`, on the `http` tier, listing `certificates.test` for
/// trust on first use; its handler pushes one Record naming the URL.
fn crawl(engine: &mut Attached, proving_ground: &ProvingGround, run_id: &str) -> Crawled {
    let finished = crawl_from(
        engine,
        &json!({
            "labels": { "page": {} },
            "run_id": run_id,
            "seeds": [{ "url": site(proving_ground), "label": "page" }],
            "settings": settings(proving_ground, &json!({
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "tls": { "accept_invalid_certs": { "certificates.test": null } },
            })),
            "datasets": [{ "name": "pages" }],
        }),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].clone();
            let pushed = push(inside, handle, "pages", &json!({ "url": url }));
            assert!(pushed.get("result").is_some(), "{pushed}");
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let Some(outcome) = read["result"]["outcomes"]
        .as_array()
        .and_then(|outcomes| outcomes.first())
    else {
        panic!("the crawl's one outcome: {read}");
    };
    let outcome = json!({
        "kind": outcome["kind"],
        "errors": outcome["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|error| error["code"].clone())
            .collect::<Vec<_>>(),
    });
    let marks = records(engine, run_id, "pages")
        .iter()
        .map(|record| record["provenance"]["certificate_exception"].clone())
        .collect();
    Crawled { outcome, marks }
}

/// The requests `proving_ground` received for the site.
fn requests_to_the_site(proving_ground: &ProvingGround) -> usize {
    ReceivedRequests::of(&proving_ground.observations().unwrap())
        .every()
        .filter(|request| request.host == HOST)
        .count()
}

/// A Record's mark of trust on first use, with the key it carries.
fn pinned_key(crawled: &Crawled) -> Option<String> {
    match crawled.marks.as_slice() {
        [mark] if mark["kind"] == "trust_on_first_use" => {
            mark["spki_sha256"].as_str().map(str::to_owned)
        }
        _ => None,
    }
}

/// Covers: `story:4-35`, `story:4-36`, `story:4-104`, `row:SC-06`, `command:certs.accept`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-032", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-032's cli variant starts");
    let mut engine = {
        let mut command = run.env().process_command(run.engine());
        command.arg("attached-engine");
        attached_spawned(run.env(), None, &mut command)
    };
    let mut changed_server: Option<ProvingGround> = None;
    let mut first = Crawled::default();
    let mut changed = Crawled::default();
    let mut changed_requests = usize::MAX;
    let mut accepted = Crawled::default();

    run.step(
        "Crawl the site from a program, listing its domain for trust on first use in the crawl's settings",
        |run| {
            let proving_ground = run.proving_ground().expect("J-032 has a Proving ground");
            first = crawl(&mut engine, proving_ground, "first-use");
        },
    );
    run.step(
        "Crawl the site the same way once its server presents another key",
        |run| {
            let server = ProvingGround::start(run.env(), CHANGED_SEED)
                .expect("the server with another key starts");
            changed = crawl(&mut engine, &server, "changed-key");
            changed_requests = requests_to_the_site(&server);
            changed_server = Some(server);
        },
    );
    run.step(
        "Accept the site's new key in a terminal (`certs accept`)",
        |run| {
            let mut accept = pty(run.env(), run.engine())
                .args(["certs", "accept", HOST])
                .spawn()
                .unwrap();
            accept.expect("[y/N]").unwrap();
            accept.send_line("y").unwrap();
            let answered = accept.finish().unwrap();
            assert_eq!(answered.exit, Some(0), "{}", answered.stripped());
        },
    );
    run.step("Crawl the site the same way again", |_| {
        let server = changed_server
            .as_ref()
            .expect("the server with another key runs");
        accepted = crawl(&mut engine, server, "accepted");
    });

    run.check(
        "The first crawl fetched the site through its exception, and its Record's Provenance carries the exception and the key it pinned",
        |_| {
            assert_eq!(
                (&first.outcome, pinned_key(&first).is_some()),
                (&json!({ "kind": "succeeded", "errors": [] }), true),
                "{first:?}"
            );
        },
    );
    run.check(
        "The crawl after the key changed failed the site's request with `certificate_changed`, and no request reached the site",
        |_| {
            assert_eq!(
                (&changed.outcome, changed.marks.len(), changed_requests),
                (
                    &json!({ "kind": "failed", "errors": ["certificate_changed"] }),
                    0,
                    0
                ),
                "{changed:?}"
            );
        },
    );
    run.check(
        "Once the new key was accepted, the crawl fetched the site under the new key",
        |_| {
            let (old, new) = (pinned_key(&first), pinned_key(&accepted));
            assert_eq!(
                (&accepted.outcome, new.is_some(), new != old),
                (&json!({ "kind": "succeeded", "errors": [] }), true, true),
                "{accepted:?}"
            );
        },
    );
    assert!(engine.finished(), "the Attached engine ends cleanly");
    drop(changed_server);

    let finished = run.finish().expect("J-032's document is written");
    finished.assert_proved();
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads the written document and the Journey's file as every reader does"
    )]
    let (bytes, journey) = (
        std::fs::read(finished.path()).unwrap(),
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../journeys/J-032.toml"),
        )
        .unwrap(),
    );
    let journey: Journey = toml::from_str(&journey).unwrap();
    let LoadedDocument::Journey(loaded) = read(&bytes).unwrap() else {
        panic!("J-032's document is a journey document");
    };
    read_journey_document(loaded, &journey).expect("the reader accepts J-032's document");
}

/// One page record pushed by the J-032 `sdk-rust` handler.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PageRecord {
    url: String,
}

/// What one SDK crawl of the site left: its request's outcome kind and error
/// codes, its pinned TOFU key if any, and its Record count.
#[derive(Debug)]
struct SdkCrawled {
    kind: OutcomeKind,
    errors: Vec<String>,
    pinned_key: Option<String>,
    record_count: usize,
}

fn sdk_settings(proving_ground: &ProvingGround) -> Settings {
    let resolve: BTreeMap<String, Vec<String>> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false)
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(
            tls::ACCEPT_INVALID_CERTS,
            BTreeMap::from([("certificates.test".to_owned(), None)]),
        )
}

async fn sdk_crawl(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
    run_id: &str,
) -> SdkCrawled {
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

    let started = foxhound
        .start_crawl(&crawl_def, [Seed::new(site(proving_ground), &page, ())])
        .run_id(&RunId::parse(run_id).unwrap())
        .settings(sdk_settings(proving_ground))
        .await
        .unwrap();
    let report = crawl_def.serve(&started).await.unwrap();
    assert_eq!(report.report.lifecycle, Lifecycle::Finished, "{report:?}");

    let outcomes: Vec<CrawlRequestOutcome> = started.outcomes().try_collect().await.unwrap();
    let first_outcome = outcomes
        .first()
        .unwrap_or_else(|| panic!("crawl {run_id} returned no outcomes"));
    let kind = first_outcome.ending.kind();
    let errors: Vec<String> = first_outcome
        .errors
        .iter()
        .map(|error| error.code.clone())
        .collect();

    let records: Vec<DatasetRecord<PageRecord>> =
        started.records(&pages).try_collect().await.unwrap();
    let pinned_key = match records.as_slice() {
        [record] => record
            .provenance
            .certificate_exception
            .as_ref()
            .filter(|mark| mark.kind == CertificateExceptionKind::TrustOnFirstUse)
            .map(|mark| mark.spki_sha256.clone()),
        _ => None,
    };

    SdkCrawled {
        kind,
        errors,
        pinned_key,
        record_count: records.len(),
    }
}

/// J-032 on `sdk-rust`: crawls `expired.certificates.test` through the Rust
/// `goodfetch_foxhound` client against the shipped Foxhound Daemon with
/// `tls.accept_invalid_certs`, verifies the crawl stops on a changed key with
/// `certificate_changed` and zero requests reaching the site, verifies
/// `certs.accept` is refused through both the SDK (`person_required`) and
/// non-interactive `--json`, accepts the new key in a terminal (`certs accept`),
/// and crawls again under the new key.
///
/// Covers: `story:4-35`, `story:4-36`, `story:4-104`, `row:SC-06`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-032",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-032's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));

    let runtime = real_time_runtime();
    let daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
        .expect("J-032's Foxhound Daemon starts");
    let mut daemon_handle: Option<Daemon> = Some(daemon);
    let options = ConnectOptions::default()
        .engine(EngineChoice::Daemon)
        .environment(run.env().env_os());
    let mut foxhound_handle: Option<Foxhound> =
        Some(runtime.block_on(Foxhound::connect(options)).unwrap());
    let mut changed_server: Option<ProvingGround> = None;

    let mut first: Option<SdkCrawled> = None;
    let mut changed: Option<SdkCrawled> = None;
    let mut changed_requests = usize::MAX;
    let mut sdk_accept_error: Option<ErrorCode> = None;
    let mut json_accept_succeeded = true;
    let mut accepted: Option<SdkCrawled> = None;

    run.step(
        "Crawl the site from a program, listing its domain for trust on first use in the crawl's settings",
        |run| {
            let proving_ground = run.proving_ground().expect("J-032 has a Proving ground");
            let foxhound = foxhound_handle.as_ref().expect("Foxhound connected");
            first = Some(runtime.block_on(sdk_crawl(foxhound, proving_ground, "first-use")));
        },
    );

    run.step(
        "Crawl the site the same way once its server presents another key",
        |run| {
            let foxhound = foxhound_handle.as_ref().expect("Foxhound connected");
            let server = ProvingGround::start(run.env(), CHANGED_SEED)
                .expect("the server with another key starts");
            changed = Some(runtime.block_on(sdk_crawl(foxhound, &server, "changed-key")));
            changed_requests = requests_to_the_site(&server);

            // Verify `certs.accept` is refused through the SDK (`person_required`).
            let err_code = runtime.block_on(async {
                let listed = foxhound.call("certs.list").params(json!({})).await.unwrap();
                let presented = listed["pins"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|pin| pin["host"] == HOST)
                    .and_then(|pin| pin["changed_spki_sha256"].as_str())
                    .map_or_else(
                        || panic!("expected pending changed pin for {HOST}: {listed}"),
                        str::to_owned,
                    );
                foxhound
                    .call("certs.accept")
                    .params(json!({ "host": HOST, "spki_sha256": presented }))
                    .await
                    .expect_err("certs.accept through SDK must be refused with person_required")
                    .code()
            });
            sdk_accept_error = Some(err_code);

            // Verify non-interactive `--json` CLI path also refuses `certs accept`.
            let output = run
                .command()
                .args(["certs", "accept", HOST, "--json"])
                .output()
                .unwrap();
            json_accept_succeeded = output.status.success();

            changed_server = Some(server);
        },
    );

    run.step(
        "Accept the site's new key in a terminal (`certs accept`)",
        |run| {
            let mut accept = pty(run.env(), run.engine())
                .args(["certs", "accept", HOST])
                .spawn()
                .unwrap();
            accept.expect("[y/N]").unwrap();
            accept.send_line("y").unwrap();
            let answered = accept.finish().unwrap();
            assert_eq!(answered.exit, Some(0), "{}", answered.stripped());
        },
    );

    run.step("Crawl the site the same way again", |_| {
        let foxhound = foxhound_handle.as_ref().expect("Foxhound connected");
        let server = changed_server
            .as_ref()
            .expect("the server with another key runs");
        accepted = Some(runtime.block_on(sdk_crawl(foxhound, server, "accepted")));
    });

    drop(changed_server.take());
    if let Some(foxhound) = foxhound_handle.take() {
        runtime.block_on(foxhound.close()).unwrap();
    }
    if let Some(daemon) = daemon_handle.take() {
        daemon
            .stop(run.env())
            .expect("J-032's Foxhound Daemon stops");
    }

    run.check(
        "The first crawl fetched the site through its exception, and its Record's Provenance carries the exception and the key it pinned",
        |_| {
            let first = first.as_ref().expect("first crawl ran");
            assert_eq!(
                (&first.kind, first.errors.as_slice(), first.pinned_key.is_some()),
                (&OutcomeKind::Succeeded, &[][..], true),
                "{first:?}"
            );
        },
    );

    run.check(
        "The crawl after the key changed failed the site's request with `certificate_changed`, and no request reached the site",
        |_| {
            let changed = changed.as_ref().expect("changed-key crawl ran");
            assert_eq!(
                (
                    &changed.kind,
                    changed.errors.as_slice(),
                    changed.record_count,
                    changed_requests,
                    sdk_accept_error,
                    json_accept_succeeded,
                ),
                (
                    &OutcomeKind::Failed,
                    &["certificate_changed".to_owned()][..],
                    0,
                    0,
                    Some(ErrorCode::PERSON_REQUIRED),
                    false,
                ),
                "{changed:?}"
            );
        },
    );

    run.check(
        "Once the new key was accepted, the crawl fetched the site under the new key",
        |_| {
            let first = first.as_ref().expect("first crawl ran");
            let accepted = accepted.as_ref().expect("accepted crawl ran");
            assert_eq!(
                (
                    &accepted.kind,
                    accepted.errors.as_slice(),
                    accepted.pinned_key.is_some(),
                    accepted.pinned_key != first.pinned_key,
                ),
                (&OutcomeKind::Succeeded, &[][..], true, true),
                "{accepted:?}"
            );
        },
    );

    run.finish()
        .expect("J-032's sdk-rust document is written")
        .assert_proved();
}
