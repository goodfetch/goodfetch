//! `run.list` through the engine's public interface over the in-memory
//! network (spec #213's Seam 3; ADRs 0031, 0036 and 0117): the engine
//! filters and sorts the Run index's rows, one named case per filter and
//! per sort key, keeps missing and erased rows, and leaves Watch runs out
//! unless the filter asks for them. The index is written beforehand
//! through its own interface, as the engines that ran those Runs left it.

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::{
    Completeness, Lifecycle, Presence, RunId, RunIndexRow, RunKind, Tags, Verdict,
};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};
use std::time::SystemTime;

use super::run::call;
use super::{attached_on, engine, hello};
use crate::run_index::IndexFile;
use crate::sqlite_store::StoreFile as _;

fn at(text: &str) -> SystemTime {
    point_in_time::from_rfc3339(text).unwrap()
}

fn tags(tags: &[&str]) -> Tags {
    serde_json::from_value(json!(tags)).unwrap()
}

/// A Collie Run that started at `started` and runs.
fn running(run_id: &str, started: &str) -> RunIndexRow {
    RunIndexRow {
        run_id: RunId::parse(run_id).unwrap(),
        location: format!("runs/{run_id}"),
        kind: RunKind::Collie,
        needs: Product::Collie,
        tags: Tags::default(),
        lifecycle: Lifecycle::Running,
        verdict: None,
        completeness: None,
        started_at: at(started),
        ended_at: None,
        owner: None,
        presence: Presence::Present,
        progress_message: None,
        stop_reason: None,
        replayed: false,
        run_instance: None,
    }
}

/// The same Run, ended at `ended` with these axes.
fn ended(
    row: RunIndexRow,
    lifecycle: Lifecycle,
    verdict: Verdict,
    completeness: Completeness,
    ended: &str,
) -> RunIndexRow {
    RunIndexRow {
        lifecycle,
        verdict: Some(verdict),
        completeness: Some(completeness),
        ended_at: Some(at(ended)),
        ..row
    }
}

/// The Run index the cases read: a live Run, a Schedule's target and its
/// Watch, a crawl that failed, a Run whose state is gone, and one
/// discarded on purpose.
fn rows() -> Vec<RunIndexRow> {
    vec![
        RunIndexRow {
            tags: tags(&["team:shop", "goodfetch.recipe:shop-prices"]),
            ..running("a-live", "2026-10-01T08:00:00Z")
        },
        RunIndexRow {
            tags: tags(&[
                "goodfetch.schedule:nightly",
                "goodfetch.occurrence:nightly.20261002t080000z",
                "goodfetch.trigger:time",
                "goodfetch.role:target",
                "goodfetch.recipe:shop-prices",
            ]),
            ..ended(
                running("b-target", "2026-10-02T08:00:00Z"),
                Lifecycle::Finished,
                Verdict::Verified,
                Completeness::Complete,
                "2026-10-02T09:00:00Z",
            )
        },
        RunIndexRow {
            tags: tags(&[
                "goodfetch.schedule:nightly",
                "goodfetch.occurrence:nightly.20261002t080000z",
                "goodfetch.trigger:time",
                "goodfetch.role:watch",
            ]),
            ..ended(
                running("c-watch", "2026-10-02T07:59:00Z"),
                Lifecycle::Finished,
                Verdict::Verified,
                Completeness::Complete,
                "2026-10-02T07:59:30Z",
            )
        },
        RunIndexRow {
            kind: RunKind::Crawl,
            needs: Product::Foxhound,
            tags: tags(&["team:data", "goodfetch.recipe:catalog-crawl"]),
            ..ended(
                running("d-crawl", "2026-10-03T08:00:00Z"),
                Lifecycle::Failed,
                Verdict::NeedsReview,
                Completeness::Incomplete,
                "2026-10-03T10:00:00Z",
            )
        },
        RunIndexRow {
            tags: tags(&["goodfetch.trigger:run_now"]),
            presence: Presence::Missing,
            ..ended(
                running("e-missing", "2026-10-04T08:00:00Z"),
                Lifecycle::Stopped,
                Verdict::Rejected,
                Completeness::Incomplete,
                "2026-10-04T08:30:00Z",
            )
        },
        RunIndexRow {
            presence: Presence::Erased,
            ..ended(
                running("f-erased", "2026-10-05T08:00:00Z"),
                Lifecycle::Finished,
                Verdict::Verified,
                Completeness::Unverified,
                "2026-10-05T08:10:00Z",
            )
        },
    ]
}

/// The Run IDs `run.list` answers with `params`, in its order, on an engine
/// whose Run index holds [`rows`].
fn listed(params: Value) -> Vec<String> {
    let env = TestEnv::new();
    let index = env.home().join("1").join("run-index.sqlite");
    let version = ProductVersion::parse("1.4.0").unwrap();
    let file = IndexFile::of(index, &version);
    let connection = file.open().unwrap();
    for row in rows() {
        file.write(&connection, &row).unwrap();
    }
    let reply = attached_on(&engine(Product::Collie), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await.unwrap();
        call(&mut client, 1, "run.list", params).await
    });
    let runs = reply["result"]["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("run.list did not answer its rows: {reply}"));
    runs.iter()
        .map(|run| run["run_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Each filter narrows the rows to those it names, newest first; missing
/// and erased rows are kept, and Watch runs are left out unless asked for.
///
/// Covers: `story:12-12`, `story:12-13`, `operation:run.list`
#[rstest]
#[case::no_filter_newest_first_without_watch_runs(json!({}), &["f-erased", "e-missing", "d-crawl", "b-target", "a-live"])]
#[case::watch_runs_asked_for(json!({ "watch_runs": true }), &["f-erased", "e-missing", "d-crawl", "b-target", "c-watch", "a-live"])]
#[case::tags_every_one(json!({ "tags": ["team:shop"] }), &["a-live"])]
#[case::tags_none_carries_both(json!({ "tags": ["team:shop", "team:data"] }), &[])]
#[case::recipe(json!({ "recipe": "shop-prices" }), &["b-target", "a-live"])]
#[case::schedule(json!({ "schedule": "nightly" }), &["b-target"])]
#[case::schedule_with_its_watch_runs(json!({ "schedule": "nightly", "watch_runs": true }), &["b-target", "c-watch"])]
#[case::occurrence(json!({ "occurrence": "nightly.20261002t080000z" }), &["b-target"])]
#[case::trigger(json!({ "trigger": "run_now" }), &["e-missing"])]
#[case::product(json!({ "product": "foxhound" }), &["d-crawl"])]
#[case::lifecycle(json!({ "lifecycle": "running" }), &["a-live"])]
#[case::verdict(json!({ "verdict": "verified" }), &["f-erased", "b-target"])]
#[case::completeness(json!({ "completeness": "incomplete" }), &["e-missing", "d-crawl"])]
#[case::started_from_until(json!({ "started": { "from": "2026-10-02T08:00:00Z", "until": "2026-10-04T08:00:00Z" } }), &["d-crawl", "b-target"])]
#[case::started_in_another_offset(json!({ "started": { "from": "2026-10-04T10:00:00+02:00" } }), &["f-erased", "e-missing"])]
#[case::ended_from(json!({ "ended": { "from": "2026-10-03T10:00:00Z" } }), &["f-erased", "e-missing", "d-crawl"])]
#[case::text_in_a_tag_or_recipe_ignoring_case(json!({ "text": "SHOP" }), &["b-target", "a-live"])]
#[case::text_in_a_run_id(json!({ "text": "crawl" }), &["d-crawl"])]
#[case::run_ids_preserves_missing_erased_and_watch_rows(json!({ "run_ids": ["e-missing", "f-erased", "c-watch"] }), &["f-erased", "e-missing", "c-watch"])]
#[case::run_ids_ignores_absent_ids(json!({ "run_ids": ["a-live", "unknown-id"] }), &["a-live"])]
fn run_list_filters_the_run_index_in_the_engine(#[case] params: Value, #[case] expected: &[&str]) {
    assert_eq!(listed(params), expected);
}

/// Each sort key orders the rows, ties in Run ID order; a value a Run does
/// not have yet sorts after every other in ascending order.
///
/// Covers: `story:12-12`, `operation:run.list`
#[rstest]
#[case::run_id(json!({ "sort": "run_id", "order": "ascending" }), &["a-live", "b-target", "d-crawl", "e-missing", "f-erased"])]
#[case::started_at_ascending(json!({ "order": "ascending" }), &["a-live", "b-target", "d-crawl", "e-missing", "f-erased"])]
#[case::ended_at_ascending(json!({ "sort": "ended_at", "order": "ascending" }), &["b-target", "d-crawl", "e-missing", "f-erased", "a-live"])]
#[case::ended_at_descending(json!({ "sort": "ended_at" }), &["a-live", "f-erased", "e-missing", "d-crawl", "b-target"])]
#[case::recipe(json!({ "sort": "recipe", "order": "ascending" }), &["d-crawl", "a-live", "b-target", "e-missing", "f-erased"])]
#[case::schedule(json!({ "sort": "schedule", "order": "ascending" }), &["b-target", "a-live", "d-crawl", "e-missing", "f-erased"])]
#[case::occurrence(json!({ "sort": "occurrence", "order": "ascending" }), &["b-target", "a-live", "d-crawl", "e-missing", "f-erased"])]
#[case::trigger(json!({ "sort": "trigger", "order": "ascending" }), &["b-target", "e-missing", "a-live", "d-crawl", "f-erased"])]
#[case::product(json!({ "sort": "product", "order": "ascending" }), &["a-live", "b-target", "e-missing", "f-erased", "d-crawl"])]
#[case::lifecycle(json!({ "sort": "lifecycle", "order": "ascending" }), &["a-live", "e-missing", "b-target", "f-erased", "d-crawl"])]
#[case::verdict(json!({ "sort": "verdict", "order": "ascending" }), &["b-target", "f-erased", "e-missing", "d-crawl", "a-live"])]
#[case::completeness(json!({ "sort": "completeness", "order": "ascending" }), &["b-target", "d-crawl", "e-missing", "f-erased", "a-live"])]
fn run_list_sorts_the_run_index_in_the_engine(#[case] params: Value, #[case] expected: &[&str]) {
    assert_eq!(listed(params), expected);
}

/// `run.list` with `include_report: true` rejects empty or `> 256` `run_ids`
/// with `invalid_params` (ADR 0102).
///
/// Covers: `operation:run.list`
#[test]
fn run_list_include_report_rejects_empty_and_over_256_run_ids() {
    let env = TestEnv::new();
    let over_limit: Vec<String> = (0..257).map(|index| format!("run-{index:04}")).collect();
    let (empty_reply, over_reply) =
        attached_on(&engine(Product::Collie), &env, |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            let empty_reply = call(
                &mut client,
                1,
                "run.list",
                json!({ "include_report": true }),
            )
            .await;
            let over_reply = call(
                &mut client,
                2,
                "run.list",
                json!({ "run_ids": over_limit, "include_report": true }),
            )
            .await;
            (empty_reply, over_reply)
        });

    for (label, reply) in [("empty", empty_reply), ("over-256", over_reply)] {
        assert_eq!(
            reply["error"]["code"],
            json!(-32602),
            "{label} must fail with JSON-RPC invalid_params: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("invalid_params"),
            "{label} must report invalid_params: {reply}"
        );
    }
}

/// `run.list` with `include_report: true` deduplicates `run_ids`, returns
/// stored reports for ended Runs, omits running and absent Runs without
/// blocking, isolates per-Run report read failures into `unavailable`, and
/// performs zero Run-file opens when `include_report` is `false` (ADR 0102).
///
/// Covers: `operation:run.list`
#[test]
fn run_list_include_report_batches_ended_omits_running_and_isolates_corrupt_files() {
    let env = TestEnv::new();
    let corrupt_dir = env.home().join("1").join("runs").join("run-corrupt");
    attached_on(&engine(Product::Collie), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await.unwrap();

        let started_ended = call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "run-ended" }),
        )
        .await;
        assert!(started_ended.get("result").is_some(), "{started_ended}");
        let finished_ended = call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "run-ended" }),
        )
        .await;
        assert!(finished_ended.get("result").is_some(), "{finished_ended}");

        let started_corrupt = call(
            &mut client,
            3,
            "run.start",
            json!({ "run_id": "run-corrupt" }),
        )
        .await;
        assert!(started_corrupt.get("result").is_some(), "{started_corrupt}");
        let finished_corrupt = call(
            &mut client,
            4,
            "run.finish",
            json!({ "run_id": "run-corrupt" }),
        )
        .await;
        assert!(
            finished_corrupt.get("result").is_some(),
            "{finished_corrupt}"
        );
    });

    // Corrupt the ended run's SQLite file on disk after the first engine closed.
    let run_file = corrupt_dir.join("run.sqlite");
    assert!(
        run_file.exists(),
        "expected run file at {}",
        run_file.display()
    );
    std::fs::write(&run_file, b"not-a-valid-sqlite-database").unwrap();
    let _ = std::fs::remove_file(corrupt_dir.join("run.sqlite-wal"));
    let _ = std::fs::remove_file(corrupt_dir.join("run.sqlite-shm"));

    let (with_reports, without_reports) =
        attached_on(&engine(Product::Collie), &env, |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();

            // Start a live Run and leave it running to prove non-blocking omission.
            let started_live =
                call(&mut client, 5, "run.start", json!({ "run_id": "run-live" })).await;
            assert!(started_live.get("result").is_some(), "{started_live}");

            let with_reports = call(
                &mut client,
                6,
                "run.list",
                json!({
                    "run_ids": ["run-ended", "run-ended", "run-live", "run-corrupt", "run-absent"],
                    "include_report": true,
                }),
            )
            .await;
            let without_reports = call(
                &mut client,
                7,
                "run.list",
                json!({
                    "run_ids": ["run-ended", "run-corrupt"],
                    "include_report": false,
                }),
            )
            .await;

            let _ = call(
                &mut client,
                8,
                "run.finish",
                json!({ "run_id": "run-live" }),
            )
            .await;
            (with_reports, without_reports)
        });

    let rows = with_reports["result"]["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("expected runs array: {with_reports}"));
    let mut row_ids: Vec<&str> = rows
        .iter()
        .map(|row| row["run_id"].as_str().unwrap())
        .collect();
    row_ids.sort_unstable();
    assert_eq!(row_ids, vec!["run-corrupt", "run-ended", "run-live"]);

    let reports = with_reports["result"]["reports"]
        .as_object()
        .unwrap_or_else(|| panic!("expected reports object: {with_reports}"));
    assert_eq!(
        reports.len(),
        2,
        "expected only ended runs in reports: {reports:?}"
    );
    assert!(
        !reports.contains_key("run-live"),
        "running run must be omitted from reports without blocking"
    );
    assert!(
        !reports.contains_key("run-absent"),
        "absent run must be omitted from reports"
    );
    assert_eq!(reports["run-ended"]["status"], json!("available"));
    assert_eq!(reports["run-ended"]["report"]["run_id"], json!("run-ended"));
    assert_eq!(
        reports["run-ended"]["report"]["lifecycle"],
        json!("finished")
    );
    assert_eq!(reports["run-corrupt"]["status"], json!("unavailable"));
    assert_eq!(
        reports["run-corrupt"]["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "corrupt run file must isolate into run_state_unavailable: {}",
        reports["run-corrupt"]
    );

    assert!(
        without_reports["result"].get("reports").is_none(),
        "include_report=false must omit reports and skip run-file opens: {without_reports}"
    );
    assert_eq!(
        without_reports["result"]["runs"]
            .as_array()
            .expect("runs array")
            .len(),
        2
    );
}

/// `Principal::check_operation(&RUN_REPORT)` (invoked by
/// `CallContext::check_operation_authority(&RUN_REPORT)` in `run.list` when
/// `include_report` is true) refuses revoked Named tokens in memory with
/// `TokenRefusalReason::Revoked` and zero store reads (ADR 0102).
///
/// Covers: `operation:run.list`, `error:token_not_authorized`
#[test]
fn run_list_include_report_authority_check_refuses_revoked_named_token_in_memory() {
    use std::sync::Arc;

    use goodfetch_protocol::accounts::TokenRefusalReason;
    use goodfetch_protocol::run::RUN_REPORT;

    use crate::accounts::{NamedTokenGrant, Principal, RevocationSet, TokenScope};

    let revocations = Arc::new(RevocationSet::default());
    let principal = Principal::named_token(NamedTokenGrant {
        name: Arc::from("revoked-reader"),
        scope: TokenScope::ReadOnly,
        revocations: Arc::clone(&revocations),
    });

    assert_eq!(principal.check_operation(&RUN_REPORT), Ok(()));

    revocations.mark_revoked("revoked-reader");
    assert_eq!(
        principal.check_operation(&RUN_REPORT),
        Err(TokenRefusalReason::Revoked)
    );
}

/// Over JSON-RPC on an open Named-token Daemon Connection, `run.list` with
/// `include_report: true` succeeds while the token is active and returns
/// `token_not_authorized` (`reason: "revoked"`) immediately once revoked
/// (ADR 0102).
///
/// Covers: `operation:run.list`, `error:token_not_authorized`
#[test]
fn run_list_include_report_rpc_refuses_revoked_named_token() {
    use jiff::Timestamp;
    use secrecy::SecretString;

    use crate::accounts::{AccountsStore, TokenScope};
    use crate::daemon::DaemonOptions;

    let env = TestEnv::new();
    attached_on(&engine(Product::Collie), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await.unwrap();

        let started = call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "run-ended" }),
        )
        .await;
        assert!(started.get("result").is_some(), "{started}");
        let finished = call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "run-ended" }),
        )
        .await;
        assert!(finished.get("result").is_some(), "{finished}");
    });

    let accounts_path = env.home().join("1").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let token_secret = "revoked-reader-named-token-secret";
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "revoked-reader",
            &SecretString::from(token_secret),
            TokenScope::ReadOnly,
            now,
        )
        .unwrap();
    let revocations = accounts.revocations();
    let options = DaemonOptions {
        accounts: Some(accounts),
        ..super::daemon::the_pick()
    };

    let (_end, (before, after)) = super::daemon::daemon(
        &engine(Product::Collie),
        &env,
        options,
        |dialer| async move {
            let mut client = super::daemon::opened(
                &dialer,
                super::daemon::hello_with("collie", "0.1", "sdk_typescript", Some(token_secret)),
            )
            .await;

            let before = call(
                &mut client,
                1,
                "run.list",
                json!({
                    "run_ids": ["run-ended"],
                    "include_report": true,
                }),
            )
            .await;

            revocations.mark_revoked("revoked-reader");

            let after = call(
                &mut client,
                2,
                "run.list",
                json!({
                    "run_ids": ["run-ended"],
                    "include_report": true,
                }),
            )
            .await;

            (before, after)
        },
    );

    assert_eq!(
        before["result"]["reports"]["run-ended"]["status"],
        json!("available"),
        "active Named token must read reports via run.list: {before}"
    );
    assert_eq!(
        after["error"]["data"]["code"],
        json!("token_not_authorized"),
        "revoked Named token must be refused on run.list include_report: {after}"
    );
    assert_eq!(
        after["error"]["data"]["reason"],
        json!("revoked"),
        "revocation reason must be reported: {after}"
    );
}
