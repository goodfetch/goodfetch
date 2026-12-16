//! Storage pressure warnings per affected folder and live progress refresh
//! (#4901; ADR 0122):
//! - Start and resume check effective run state before home, including the
//!   per-install layout.
//! - With two low devices and two folders sharing one, progress refreshes the
//!   current worst folder and free space even when severity is unchanged, and
//!   tracks recovery of the worst while the other remains low.
//! - Each affected low device emits one `storage_low` warning preserved across
//!   a new process resume, while current conditions clear on recovery.
//! - `needs_you` `storage_level` reports the filesystem condition separately
//!   from `run_stopped_by_storage`, never claiming Runs stopped or telling the
//!   operator to restart from a filesystem condition alone.

use std::time::Duration;

use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::super::Client;
use super::super::attached_on;
use super::super::disk_view::DiskView;
use super::super::events::credit;
use super::super::layout::per_install_on;
use super::super::run::{call, run_folder};
use super::{LEVELS, MB, configure, next_storage, opened, samples, viewed};

async fn next_storage_within(client: &mut Client, label: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), next_storage(client))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for storage progress update: {label}"))
}

fn storage_low_folders(report: &Value) -> Vec<String> {
    report["warnings"]
        .as_array()
        .map(|warnings| {
            warnings
                .iter()
                .filter(|warning| warning["code"] == "storage_low")
                .filter_map(|warning| warning["folder"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Start and resume check the effective run-state folder before Goodfetch home
/// in both per-run and per-install layouts (ADR 0122).
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`, `setting:run_state.layout`
#[test]
fn start_and_resume_check_effective_state_before_home_including_per_install() {
    // Per-run layout: `runs` and `home` are on different mounts, both critical;
    // start checks `runs` before `home`, and resume checks the Run folder before `home`.
    let per_run_env = TestEnv::new();
    configure(&per_run_env, LEVELS);
    let view = DiskView::default();
    let home_disk = view.mount(per_run_env.home(), 100 * MB, 50 * MB);
    let runs_root = per_run_env.home().join("1").join("runs");
    let runs_disk = view.mount(&runs_root, 100 * MB, 50 * MB);
    let control = view.clone();

    let (start_err, resume_err) =
        attached_on(&viewed(&view), &per_run_env, |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "paused" })).await;
            call(&mut client, 2, "run.pause", json!({ "run_id": "paused" })).await;

            control.set_free(home_disk, MB / 2);
            control.set_free(runs_disk, MB / 4);
            let start_err = call(&mut client, 3, "run.start", json!({ "run_id": "fresh" })).await;
            let resume_err =
                call(&mut client, 4, "run.resume", json!({ "run_id": "paused" })).await;
            (start_err, resume_err)
        });

    assert_eq!(
        (
            &start_err["error"]["data"]["code"],
            &start_err["error"]["data"]["path"],
            &resume_err["error"]["data"]["code"],
            &resume_err["error"]["data"]["path"],
        ),
        (
            &json!("resources_exhausted"),
            &json!(runs_root.display().to_string()),
            &json!("resources_exhausted"),
            &json!(run_folder(&per_run_env, "paused").display().to_string()),
        ),
        "per-run start={start_err}, resume={resume_err}"
    );

    // Per-install layout: per-major folder (`<home>/1`, holding the install DB)
    // is checked before `<home>`.
    let per_install_env = TestEnv::new();
    configure(
        &per_install_env,
        &format!("{LEVELS}run_state.layout = \"per_install\"\n"),
    );
    let install_view = DiskView::default();
    let install_home = install_view.mount(per_install_env.home(), 100 * MB, 50 * MB);
    let major_folder = per_install_env.home().join("1");
    let install_disk = install_view.mount(&major_folder, 100 * MB, 50 * MB);
    let install_ctl = install_view.clone();

    let (install_start_err, install_resume_err) = per_install_on(
        &viewed(&install_view),
        &per_install_env,
        |mut talk| async move {
            talk.ok(1, "run.start", json!({ "run_id": "paused" })).await;
            talk.ok(2, "run.pause", json!({ "run_id": "paused" })).await;

            install_ctl.set_free(install_home, MB / 2);
            install_ctl.set_free(install_disk, MB / 4);
            let start_err = talk
                .reply(3, "run.start", json!({ "run_id": "fresh" }))
                .await;
            let resume_err = talk
                .reply(4, "run.resume", json!({ "run_id": "paused" }))
                .await;
            (start_err, resume_err)
        },
    );

    let major_str = major_folder.display().to_string();
    assert_eq!(
        (
            &install_start_err["error"]["data"]["code"],
            &install_start_err["error"]["data"]["path"],
            &install_resume_err["error"]["data"]["code"],
            &install_resume_err["error"]["data"]["path"],
        ),
        (
            &json!("resources_exhausted"),
            &json!(major_str),
            &json!("resources_exhausted"),
            &json!(major_str),
        ),
        "per-install start={install_start_err}, resume={install_resume_err}"
    );
}

/// Two low devices (with multiple watched folders sharing the first device):
/// - `run.progress` updates whenever worst folder or free space changes at
///   equal severity (`low`), and when the worst device recovers while the other
///   stays `low`.
/// - Exactly one `storage_low` warning is emitted per affected device (not
///   duplicated for folders sharing one device) and preserved once per affected
///   folder across a new process resume.
/// - Recovering both devices clears `run.progress` back to `normal` and clears
///   `storage_level` items from `needs_you`.
///
/// Covers: `row:RT-03`, `setting:storage.low_free`, `event:run.progress`, `operation:run.resume`
#[test]
fn two_low_devices_refresh_progress_preserve_warnings_across_process_and_clear_on_recovery() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    // Device 1 holds home, runs, and live.folder (shared device).
    let shared_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let run_dir = run_folder(&env, "two-low");
    // Device 2 holds `trace` as an independent second device.
    let trace_dir = run_dir.join("trace");
    let second_disk = view.mount(&trace_dir, 100 * MB, 50 * MB);

    let ctl = view.clone();
    let (progress_updates, paused_needs) = attached_on(
        &viewed(&view),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            client
                .send(&[
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                    credit(1, 64),
                ])
                .await;
            call(&mut client, 2, "run.start", json!({ "run_id": "two-low" })).await;

            // Both devices enter `low`: shared_disk has lower free space (1.2 MB vs 1.6 MB).
            ctl.set_free(shared_disk, 1_200_000);
            ctl.set_free(second_disk, 1_600_000);
            let p1 = next_storage_within(&mut client, "initial low").await;

            // Same severity (`low`), but second_disk drops below shared_disk (1.1 MB < 1.2 MB).
            ctl.set_free(second_disk, 1_100_000);
            let p2 = next_storage_within(&mut client, "equal-severity worst folder change").await;

            // Same severity (`low`) and same worst folder, free space changes (1.1 MB -> 1.05 MB).
            ctl.set_free(second_disk, 1_050_000);
            let p3 = next_storage_within(&mut client, "equal-severity free bytes change").await;

            // Recover worst device (`second_disk` -> normal) while `shared_disk` stays `low`.
            ctl.set_free(second_disk, 50 * MB);
            let p4 = next_storage_within(&mut client, "worst device recovered").await;

            // Bring second_disk back to `low` briefly so both are low before pausing across processes.
            ctl.set_free(second_disk, 1_500_000);
            samples().await;
            let needs = call(&mut client, 3, "needs_you.list", json!({})).await;
            call(&mut client, 4, "run.pause", json!({ "run_id": "two-low" })).await;
            (vec![p1, p2, p3, p4], needs)
        },
    );

    let run_str = run_dir.display().to_string();
    let trace_str = trace_dir.display().to_string();
    assert_eq!(
        progress_updates,
        vec![
            json!({ "level": "low", "folder": run_str, "free_bytes": 1_200_000 }),
            json!({ "level": "low", "folder": trace_str, "free_bytes": 1_100_000 }),
            json!({ "level": "low", "folder": trace_str, "free_bytes": 1_050_000 }),
            json!({ "level": "low", "folder": run_str, "free_bytes": 1_200_000 }),
        ],
        "expected progress to refresh on equal-severity worst-path/free-bytes changes and worst recovery"
    );

    let storage_items_before: Vec<&Value> = paused_needs["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "storage_level")
        .collect();
    assert_eq!(
        storage_items_before.len(),
        2,
        "expected one NeedsYou storage_level item per affected device: {paused_needs}"
    );

    // Second engine ("new process"): resume while both devices are still low,
    // verify warnings stay deduplicated (one per affected device), then recover
    // both devices and verify progress + NeedsYou clear.
    let ctl2 = view.clone();
    let (recovered_progress, needs_after, finished) = attached_on(
        &viewed(&view),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            client
                .send(&[
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                    credit(1, 64),
                ])
                .await;
            call(&mut client, 2, "run.resume", json!({ "run_id": "two-low" })).await;
            let low_again = next_storage_within(&mut client, "resumed low").await;
            assert_eq!(low_again["level"], json!("low"));

            ctl2.set_free(shared_disk, 50 * MB);
            ctl2.set_free(second_disk, 50 * MB);
            let normal = next_storage_within(&mut client, "recovered normal").await;
            let needs = call(&mut client, 3, "needs_you.list", json!({})).await;
            let finished = call(&mut client, 4, "run.finish", json!({ "run_id": "two-low" })).await;
            (normal, needs, finished)
        },
    );

    assert_eq!(recovered_progress["level"], json!("normal"));
    let storage_items_after: Vec<&Value> = needs_after["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "storage_level")
        .collect();
    assert!(
        storage_items_after.is_empty(),
        "expected storage_level items cleared on recovery: {needs_after}"
    );

    let mut folders = storage_low_folders(&finished["result"]);
    folders.sort();
    let mut expected = vec![run_str, trace_str];
    expected.sort();
    assert_eq!(
        folders, expected,
        "expected exactly one storage_low warning per affected device across new-process resume: {finished}"
    );
}

/// Repeats the two-low-devices progress refresh and cross-process retained
/// `storage_low` warning check under `run_state.layout = "per_install"` (#4901).
///
/// Covers: `row:RT-03`, `setting:storage.low_free`, `setting:run_state.layout`, `event:run.progress`, `operation:run.resume`
#[test]
fn two_low_devices_refresh_progress_and_preserve_warnings_in_per_install_layout() {
    let env = TestEnv::new();
    configure(
        &env,
        &format!("{LEVELS}run_state.layout = \"per_install\"\n"),
    );
    let view = DiskView::default();
    // Device 1 holds home, install DB (`<home>/1`), and run folder (shared device).
    let shared_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let run_dir = run_folder(&env, "two-low-install");
    // Device 2 holds the Run's trace folder as a separate device.
    let trace_dir = run_dir.join("trace");
    let second_disk = view.mount(&trace_dir, 100 * MB, 50 * MB);

    let ctl = view.clone();
    let progress_updates = per_install_on(&viewed(&view), &env, |mut talk| async move {
        talk.client()
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                credit(1, 64),
            ])
            .await;
        talk.ok(2, "run.start", json!({ "run_id": "two-low-install" }))
            .await;

        ctl.set_free(shared_disk, 1_200_000);
        ctl.set_free(second_disk, 1_600_000);
        let p1 = next_storage_within(talk.client(), "per-install initial low").await;

        ctl.set_free(second_disk, 1_100_000);
        let p2 =
            next_storage_within(talk.client(), "per-install equal-severity worst change").await;

        ctl.set_free(second_disk, 50 * MB);
        let p3 = next_storage_within(talk.client(), "per-install worst recovered").await;

        ctl.set_free(second_disk, 1_500_000);
        samples().await;
        talk.ok(3, "run.pause", json!({ "run_id": "two-low-install" }))
            .await;
        vec![p1, p2, p3]
    });

    let run_str = run_dir.display().to_string();
    let trace_str = trace_dir.display().to_string();
    assert_eq!(
        progress_updates,
        vec![
            json!({ "level": "low", "folder": run_str, "free_bytes": 1_200_000 }),
            json!({ "level": "low", "folder": trace_str, "free_bytes": 1_100_000 }),
            json!({ "level": "low", "folder": run_str, "free_bytes": 1_200_000 }),
        ],
        "expected per-install progress refresh across two low devices"
    );

    let ctl2 = view.clone();
    let (normal, finished) = per_install_on(&viewed(&view), &env, |mut talk| async move {
        talk.client()
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                credit(1, 64),
            ])
            .await;
        talk.ok(2, "run.resume", json!({ "run_id": "two-low-install" }))
            .await;
        let low_again = next_storage_within(talk.client(), "per-install resumed low").await;
        assert_eq!(low_again["level"], json!("low"));

        ctl2.set_free(shared_disk, 50 * MB);
        ctl2.set_free(second_disk, 50 * MB);
        let normal = next_storage_within(talk.client(), "per-install recovered normal").await;
        let finished = talk
            .ok(3, "run.finish", json!({ "run_id": "two-low-install" }))
            .await;
        (normal, finished)
    });

    assert_eq!(normal["level"], json!("normal"));
    let mut folders = storage_low_folders(&finished);
    folders.sort();
    let mut expected = vec![run_str, trace_str];
    expected.sort();
    assert_eq!(
        folders, expected,
        "expected one storage_low warning per affected device across per-install resume: {finished}"
    );
}

/// `needs_you` `storage_level` at `critical` reports the filesystem condition
/// separately from any recorded Run stop (`run_stopped_by_storage`), never
/// falsely stating that Runs stopped or telling the operator to restart them.
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn needs_you_critical_filesystem_condition_stays_separate_from_recorded_run_stop() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let temp = view.mount(&std::env::temp_dir(), 100 * MB, MB / 2);
    let _ = temp;

    let needs = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        samples().await;
        call(&mut client, 1, "needs_you.list", json!({})).await
    });

    let items = needs["result"]["items"].as_array().unwrap();
    let critical: Vec<&Value> = items
        .iter()
        .filter(|item| item["kind"] == "storage_level" && item["details"]["level"] == "critical")
        .collect();
    let stopped: Vec<&Value> = items
        .iter()
        .filter(|item| item["kind"] == "run_stopped_by_storage")
        .collect();

    assert_eq!(
        critical.len(),
        1,
        "expected critical storage_level item: {needs}"
    );
    assert!(
        stopped.is_empty(),
        "expected no run_stopped_by_storage without a recorded Run stop: {needs}"
    );
    let summary = critical[0]["summary"].as_str().unwrap();
    assert!(
        !summary.contains("stopped") && !summary.contains("start each again"),
        "storage_level summary must not claim Runs stopped or infer restart: {summary:?}"
    );
}
