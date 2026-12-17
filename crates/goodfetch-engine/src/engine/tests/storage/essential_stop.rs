//! Confirming an essential storage stop before offering recovery (#4903; ADR 0122):
//! - Each essential destination (state, Usage, Politeness, WARC) turning critical
//!   or failing a write stops affected Runs while unaffected Runs continue.
//! - A controlled Page (`PageHold::Person`) keeps the handback rule on proactive
//!   critical storage until release unless an essential write fails first (which
//!   takes precedence with its failing folder), while an unattended Human pause
//!   with nobody on it ends with its Run without inferring approval.
//! - Contrast a durably recorded stop (`stopped`/`incomplete`,
//!   `run_stopped_by_storage`, `run.progress` stopped) against a failed final
//!   write (`resources_exhausted`, `run_interrupted`, `run.progress`
//!   `running`/`writer: none`, absent from `run_stopped_by_storage`), with
//!   explicit resume checking fresh storage and warnings never authorizing a
//!   start.
//! - After a confirmed stop, `run.checkpoint` evaluates storage at its own
//!   destination (healthy target succeeds while Run folder stays critical;
//!   critical target refused with zero files), preserving existing batch
//!   boundaries and recoverable `run.sqlite` evidence independently of any
//!   optional copy.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, ProtocolVersion, Reach, SharedType,
    SharedTypeValue, Stability, schema_of,
};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin, RunId};
use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::disk_view::DiskView;
use super::super::events::credit;
use super::super::run::{call, run_folder};
use super::super::{Client, attached_on, attached_with, dependencies, engine_with};
use super::{LEVELS, MB, configure, crashing, noting, opened, samples};
use crate::Dependencies;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::governor::{BrowserUse, GovernedBrowser, PageHold, System};
use crate::metrics::StorageHolds;
use crate::politeness::{
    Ending, KeyState, MemoryTables, PermitRule, PolitenessOptions, SharedRule, Step, Verdict,
};
use crate::run_state::RunStateOptions;
use crate::runs::PauseHeld;
use crate::sync::Mutex;

const WARC_SAMPLED_FOLDER: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::SampledFolder,
    name: "warc",
    description: "Test WARC output folder.",
    arrived_in: ProtocolVersion { major: 0, minor: 1 },
};

const WATCH_WARC: Operation = Operation {
    name: "test.watch_warc",
    description: "Registers an essential WARC output folder on a live Run.",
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

const FAIL_WARC: Operation = Operation {
    name: "test.fail_warc",
    description: "Reports an essential WARC write failure on a live Run.",
    ..WATCH_WARC
};

const IS_STOPPING: Operation = Operation {
    name: "test.is_stopping",
    description: "Reports whether a live Run has been asked to stop admitting new work.",
    ..WATCH_WARC
};

const HOLD_PAGE: Operation = Operation {
    name: "test.hold_page",
    description: "Holds or releases a person-controlled browser Page and/or Human pause on a live Run.",
    ..WATCH_WARC
};

const TAKE_POLITENESS: Operation = Operation {
    name: "test.take_politeness",
    description: "Takes a Politeness permit for a live Run against its configured Politeness store.",
    ..WATCH_WARC
};

struct Stateless;

impl KeyState for Stateless {
    type Key = str;
    type Reads = ();
    type Writes = ();

    fn load(_: &Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
        Ok(Self)
    }

    fn save(&self, _: &Connection, _: &str, (): &()) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(_: &MemoryTables, _: &str, (): ()) -> Self {
        Self
    }

    fn save_to(&self, _: &mut MemoryTables, _: &str, (): &()) {}
}

struct AllowAll;

impl PermitRule for AllowAll {
    type State = Stateless;

    fn reads(&self, _: Step) {}

    fn admit(&self, _: &Stateless, _: u64, _: SystemTime) -> Verdict {
        Verdict::Go
    }

    fn started(&self, _: &mut Stateless, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut Stateless,
        _: u64,
        _: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }
}

#[derive(Default)]
struct HeldControls {
    browsers: HashMap<String, GovernedBrowser>,
    pauses: HashMap<String, PauseHeld>,
}

fn essential_stop_contribution() -> Contribution {
    let controls: Arc<Mutex<HeldControls>> = Arc::new(Mutex::new(HeldControls::default()));
    let hold_controls = Arc::clone(&controls);
    noting()
        .with_handler(Handler::new(
            &WATCH_WARC,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let folder = PathBuf::from(params["folder"].as_str().unwrap());
                let critical = context
                    .runs()
                    .watch_essential_folder(
                        run_id,
                        folder,
                        StorageHolds::from_shared_type(&WARC_SAMPLED_FOLDER),
                    )
                    .await;
                Ok::<Value, CallError>(json!({ "critical": critical }))
            },
        ))
        .with_handler(Handler::new(
            &FAIL_WARC,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let folder = PathBuf::from(params["folder"].as_str().unwrap());
                context.runs().run_storage_failed(run_id, folder).await;
                Ok::<Value, CallError>(json!({ "reported": true }))
            },
        ))
        .with_handler(Handler::new(
            &IS_STOPPING,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let Ok(run) = context.runs().live(run_id).await else {
                    return Ok::<Value, CallError>(json!({ "live": false, "stopping": true }));
                };
                Ok(json!({
                    "live": true,
                    "stopping": run.identity.stop_reason().is_some(),
                    "stop_reason": run.identity.stop_reason(),
                }))
            },
        ))
        .with_handler(Handler::new(
            &HOLD_PAGE,
            move |params: Value, context: CallContext| {
                let controls = Arc::clone(&hold_controls);
                async move {
                    let run_id_str = params["run_id"].as_str().unwrap().to_owned();
                    let run_id = RunId::parse(&run_id_str).unwrap();
                    let action = params["action"].as_str().unwrap();
                    match action {
                        "hold_person" => {
                            let run = context.runs().live(run_id).await.unwrap();
                            let browser = run.governor.share().browser(4242);
                            browser.report(BrowserUse {
                                open_pages: 1,
                                held: PageHold::Person,
                            });
                            controls.lock().browsers.insert(run_id_str, browser);
                        }
                        "release_person" => {
                            if let Some(browser) = controls.lock().browsers.remove(&run_id_str) {
                                browser.report(BrowserUse {
                                    open_pages: 1,
                                    held: PageHold::None,
                                });
                            }
                        }
                        "start_pause" => {
                            let run = context.runs().live(run_id).await.unwrap();
                            let held = run.progress.pause(HumanPause {
                                session: "s1".to_owned(),
                                page: "p1".to_owned(),
                                reason: Some("confirm login".to_owned()),
                                until: None,
                                raised_by: PauseOrigin::Engine {
                                    step: EngineStep::Approval,
                                },
                                since: run.identity.point_in_time(),
                                deadline: None,
                            });
                            controls.lock().pauses.insert(run_id_str, held);
                        }
                        "end_pause" => {
                            controls.lock().pauses.remove(&run_id_str);
                        }
                        other => panic!("unexpected hold_page action: {other}"),
                    }
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ))
        .with_handler(Handler::new(
            &TAKE_POLITENESS,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let key = params["key"].as_str().unwrap_or("example.test");
                let Ok(run) = context.runs().live(run_id).await else {
                    return Ok::<Value, CallError>(json!({ "acknowledged": false }));
                };
                let settings = run.identity.settings().unwrap().resolved().clone();
                let Ok((politeness, holder)) = run.politeness.open(&settings).await else {
                    return Ok(json!({ "acknowledged": false }));
                };
                let taken = politeness
                    .take(
                        key,
                        &holder,
                        SharedRule::new(AllowAll),
                        run.identity.point_in_time(),
                    )
                    .await;
                Ok(json!({ "acknowledged": taken.is_ok() }))
            },
        ))
}

fn dir_entries(path: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| {
            entry
                .ok()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

async fn wait_for_final_progress(client: &mut Client, run_id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = client.next().await.unwrap();
            let events = message["params"]["events"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for event in events {
                if event["event"] == "run.progress"
                    && event["data"]["run_id"] == json!(run_id)
                    && event["data"]["last"] == json!(true)
                {
                    return event["data"].clone();
                }
            }
            if message["params"]["events"].is_array() {
                client.send(&[credit(1, 1)]).await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for final run.progress of {run_id}"))
}

/// Making each essential destination critical in turn (per-run state, WARC
/// output, Goodfetch home holding Usage & Politeness, and Politeness write
/// failure) stops admission and reaches a safe stop for affected Runs while
/// unaffected Runs continue (#4903).
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn each_essential_destination_critical_stops_affected_run_while_unaffected_continues() {
    // Part 1: Per-run state critical, WARC critical, and Home (Usage/Politeness) critical.
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let affected_state_dir = run_folder(&env, "state-a");
    let healthy_state_dir = run_folder(&env, "state-b");
    let home_a_dir = run_folder(&env, "home-a");
    let warc_dir = env.folder().join("warc-out");
    std::fs::create_dir_all(&warc_dir).unwrap();
    let affected_state_disk = view.mount(&affected_state_dir, 100 * MB, 50 * MB);
    let _healthy_state_disk = view.mount(&healthy_state_dir, 100 * MB, 50 * MB);
    let _home_a_disk = view.mount(&home_a_dir, 100 * MB, 50 * MB);
    let warc_disk = view.mount(&warc_dir, 100 * MB, 50 * MB);
    let ctl = view.clone();
    let warc_str = warc_dir.display().to_string();

    let (state_a_stopped, state_b_finished, warc_stopped, warc_other_finished, home_stopped) =
        attached_on(
            &engine_with(Product::Collie, Some(essential_stop_contribution()))
                .with_governor(view.system()),
            &env,
            |mut client| async move {
                opened(&mut client).await;
                // 1a. Run-state folder critical for `state-a` only; `state-b` continues.
                call(&mut client, 1, "run.start", json!({ "run_id": "state-a" })).await;
                call(&mut client, 2, "run.start", json!({ "run_id": "state-b" })).await;
                ctl.set_free(affected_state_disk, MB / 2);
                samples().await;
                let state_a_stopped =
                    call(&mut client, 3, "run.finish", json!({ "run_id": "state-a" })).await;
                let state_b_finished =
                    call(&mut client, 4, "run.finish", json!({ "run_id": "state-b" })).await;

                // 1b. WARC essential folder critical for `warc-a` only; `warc-b` continues.
                call(&mut client, 5, "run.start", json!({ "run_id": "warc-a" })).await;
                call(&mut client, 6, "run.start", json!({ "run_id": "warc-b" })).await;
                call(
                    &mut client,
                    7,
                    "test.watch_warc",
                    json!({ "run_id": "warc-a", "folder": warc_str }),
                )
                .await;
                ctl.set_free(warc_disk, MB / 2);
                samples().await;
                let warc_stopped =
                    call(&mut client, 8, "run.finish", json!({ "run_id": "warc-a" })).await;
                let warc_other_finished =
                    call(&mut client, 9, "run.finish", json!({ "run_id": "warc-b" })).await;

                // 1c. Home (Usage ledger & Politeness file) critical stops live Run.
                call(&mut client, 10, "run.start", json!({ "run_id": "home-a" })).await;
                ctl.set_free(home_disk, MB / 2);
                samples().await;
                let home_stopped =
                    call(&mut client, 11, "run.finish", json!({ "run_id": "home-a" })).await;
                (
                    state_a_stopped,
                    state_b_finished,
                    warc_stopped,
                    warc_other_finished,
                    home_stopped,
                )
            },
        );

    assert_eq!(
        (
            &state_a_stopped["result"]["lifecycle"],
            &state_a_stopped["result"]["stop_reason"],
            &state_b_finished["result"]["lifecycle"],
        ),
        (
            &json!("stopped"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": affected_state_dir.display().to_string(),
            }),
            &json!("finished"),
        ),
        "state_a={state_a_stopped}, state_b={state_b_finished}"
    );
    assert_eq!(
        (
            &warc_stopped["result"]["lifecycle"],
            &warc_stopped["result"]["stop_reason"],
            &warc_other_finished["result"]["lifecycle"],
        ),
        (
            &json!("stopped"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": warc_dir.display().to_string(),
            }),
            &json!("finished"),
        ),
        "warc_a={warc_stopped}, warc_b={warc_other_finished}"
    );
    assert_eq!(
        (
            &home_stopped["result"]["lifecycle"],
            &home_stopped["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": env.home().display().to_string(),
            }),
        ),
        "home_a={home_stopped}"
    );

    // Part 2: Politeness file write failure stops the Run sharing the Politeness
    // file while a Run using `politeness.sharing = "run"` continues unaffected.
    let p_env = TestEnv::new();
    let vfs = CrashVfs::register(&p_env.unique_name("politeness-fail"), p_env.seed()).unwrap();
    let faulted = vfs.clone();
    let vfs_name = vfs.name().to_owned();
    let (pol_failed, pol_stopped, inmem_finished) = attached_with(
        &engine_with(Product::Collie, Some(essential_stop_contribution())),
        || Dependencies {
            run_state: RunStateOptions {
                vfs: Some(vfs_name.clone()),
                ..RunStateOptions::default()
            },
            politeness: PolitenessOptions {
                vfs: Some(vfs_name.clone()),
                ..PolitenessOptions::default()
            },
            ..dependencies(&p_env)
        },
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "pol-shared", "settings": { "politeness": { "sharing": "shared" } } }),
            )
            .await;
            call(
                &mut client,
                2,
                "run.start",
                json!({ "run_id": "pol-inmem", "settings": { "politeness": { "sharing": "run" } } }),
            )
            .await;
            // Open Politeness file cleanly first so its failure watch is registered.
            let initial = call(
                &mut client,
                3,
                "test.take_politeness",
                json!({ "run_id": "pol-shared", "key": "warmup.test" }),
            )
            .await;
            assert_eq!(initial["result"]["acknowledged"], json!(true), "{initial}");
            // Fail the next SQLite write (Politeness take), then free space so the
            // safe-point stop record commits cleanly while `pol-inmem` is untouched.
            faulted.fail_at(faulted.operations(), IoFault::Error);
            let pol_failed = call(
                &mut client,
                4,
                "test.take_politeness",
                json!({ "run_id": "pol-shared", "key": "fault.test" }),
            )
            .await;
            faulted.free_space();
            samples().await;
            let pol_stopped = call(
                &mut client,
                5,
                "run.finish",
                json!({ "run_id": "pol-shared" }),
            )
            .await;
            let inmem_finished = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "pol-inmem" }),
            )
            .await;
            (pol_failed, pol_stopped, inmem_finished)
        },
    );
    assert_eq!(
        (
            &pol_failed["result"]["acknowledged"],
            &pol_stopped["result"]["lifecycle"],
            &pol_stopped["result"]["stop_reason"]["resource"],
            &inmem_finished["result"]["lifecycle"],
        ),
        (
            &json!(false),
            &json!("stopped"),
            &json!("storage"),
            &json!("finished"),
        ),
        "pol_failed={pol_failed}, pol_stopped={pol_stopped}, inmem={inmem_finished}"
    );
}

/// A lightweight fake `/proc` directory so governor ticks with synthetic
/// browser PIDs never walk the host OS's `/proc` tree under `BlockingPolicy::Inline`.
fn fake_proc() -> TempDir {
    let folder = TempDir::new().unwrap();
    let cgroup = folder.path().join("cgroup");
    let files = [
        (
            "proc/meminfo",
            "MemTotal: 8388608 kB\nMemAvailable: 6291456 kB\n".to_owned(),
        ),
        ("proc/self/smaps_rollup", "Pss: 65536 kB\n".to_owned()),
        (
            "proc/self/stat",
            "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0\n".to_owned(),
        ),
        ("proc/self/cgroup", "0::/pod.scope\n".to_owned()),
        (
            "proc/self/mountinfo",
            format!(
                "48 22 0:30 / {} rw - cgroup2 cgroup2 rw\n",
                cgroup.display()
            ),
        ),
        (
            "cgroup/pod.scope/memory.max",
            format!("{}\n", 256_u64 << 20),
        ),
    ];
    for (path, text) in files {
        let path = folder.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    folder
}

/// On proactive critical storage:
/// - (a) A Run holding a controlled Page (`PageHold::Person`) stops admitting
///   new work immediately (`stopping == true`) and keeps the handback rule
///   until release.
/// - (b) An unattended Human pause (no `PageHold::Person`) ends with its Run
///   cleanly on proactive critical storage without waiting for pause end or
///   inferring approval (ADRs 0040 and 0122).
/// - (c) An essential write failure during `PageHold::Person` stops the Run
///   immediately before handback, and its failing folder takes precedence over
///   the earlier proactive sample (#4903).
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn controlled_page_waits_for_handback_while_unattended_pause_and_essential_write_failure_stop() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let proc = fake_proc();
    let view = DiskView::default();
    let _home = view.mount(env.home(), 100 * MB, 50 * MB);
    let handback_dir = run_folder(&env, "handback");
    let unattended_dir = run_folder(&env, "unattended");
    let fail_first_dir = run_folder(&env, "fail-first");
    let warc_dir = env.folder().join("warc-fail");
    std::fs::create_dir_all(&warc_dir).unwrap();
    let handback_disk = view.mount(&handback_dir, 100 * MB, 50 * MB);
    let unattended_disk = view.mount(&unattended_dir, 100 * MB, 50 * MB);
    let fail_first_disk = view.mount(&fail_first_dir, 100 * MB, 50 * MB);
    let ctl = view.clone();
    let warc_str = warc_dir.display().to_string();
    let system = System::linux_files(proc.path().join("proc")).with_filesystems(Arc::new(view));

    let (
        while_person_held_status,
        while_person_held_progress,
        after_person_handback_progress,
        handback_report,
        unattended_progress,
        unattended_report,
        fail_first_while_held,
        fail_first_after_write_error,
        fail_first_report,
    ) = attached_on(
        &engine_with(Product::Collie, Some(essential_stop_contribution())).with_governor(system),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            // Sub-case A: Proactive critical storage waits for `PageHold::Person` handback.
            call(&mut client, 1, "run.start", json!({ "run_id": "handback" })).await;
            call(
                &mut client,
                2,
                "test.hold_page",
                json!({ "run_id": "handback", "action": "hold_person" }),
            )
            .await;

            ctl.set_free(handback_disk, MB / 2);
            samples().await;
            let while_person_held_status = call(
                &mut client,
                3,
                "test.is_stopping",
                json!({ "run_id": "handback" }),
            )
            .await;
            let while_person_held_progress = call(
                &mut client,
                4,
                "run.progress",
                json!({ "run_id": "handback" }),
            )
            .await;

            // Release `PageHold::Person` (explicit handback): Run now stops cleanly.
            call(
                &mut client,
                5,
                "test.hold_page",
                json!({ "run_id": "handback", "action": "release_person" }),
            )
            .await;
            samples().await;
            let after_person_handback_progress = call(
                &mut client,
                6,
                "run.progress",
                json!({ "run_id": "handback" }),
            )
            .await;
            let handback_report = call(
                &mut client,
                7,
                "run.report",
                json!({ "run_id": "handback" }),
            )
            .await;

            // Sub-case B: Unattended HumanPause (no PageHold::Person) ends with its Run
            // on proactive critical storage without waiting or inferring approval.
            call(
                &mut client,
                8,
                "run.start",
                json!({ "run_id": "unattended" }),
            )
            .await;
            call(
                &mut client,
                9,
                "test.hold_page",
                json!({ "run_id": "unattended", "action": "start_pause" }),
            )
            .await;
            ctl.set_free(unattended_disk, MB / 2);
            samples().await;
            let unattended_progress = call(
                &mut client,
                10,
                "run.progress",
                json!({ "run_id": "unattended" }),
            )
            .await;
            let unattended_report = call(
                &mut client,
                11,
                "run.report",
                json!({ "run_id": "unattended" }),
            )
            .await;

            // Sub-case C: Proactive critical + PageHold::Person, then an essential write
            // (WARC) fails BEFORE handback -> stops immediately and records the failing
            // WARC folder rather than the proactive sample folder.
            call(
                &mut client,
                12,
                "run.start",
                json!({ "run_id": "fail-first" }),
            )
            .await;
            call(
                &mut client,
                13,
                "test.hold_page",
                json!({ "run_id": "fail-first", "action": "hold_person" }),
            )
            .await;
            ctl.set_free(fail_first_disk, MB / 2);
            samples().await;
            let fail_first_while_held = call(
                &mut client,
                14,
                "run.progress",
                json!({ "run_id": "fail-first" }),
            )
            .await;
            call(
                &mut client,
                15,
                "test.fail_warc",
                json!({ "run_id": "fail-first", "folder": warc_str }),
            )
            .await;
            samples().await;
            let fail_first_after_write_error = call(
                &mut client,
                16,
                "run.progress",
                json!({ "run_id": "fail-first" }),
            )
            .await;
            let fail_first_report = call(
                &mut client,
                17,
                "run.report",
                json!({ "run_id": "fail-first" }),
            )
            .await;

            (
                while_person_held_status,
                while_person_held_progress,
                after_person_handback_progress,
                handback_report,
                unattended_progress,
                unattended_report,
                fail_first_while_held,
                fail_first_after_write_error,
                fail_first_report,
            )
        },
    );

    assert_eq!(
        (
            &while_person_held_status["result"]["live"],
            &while_person_held_status["result"]["stopping"],
            &while_person_held_progress["result"]["lifecycle"],
            &while_person_held_progress["result"]["writer"],
        ),
        (
            &json!(true),
            &json!(true),
            &json!("running"),
            &json!("live")
        ),
        "while_person_held: status={while_person_held_status}, progress={while_person_held_progress}"
    );
    assert_eq!(
        (
            &after_person_handback_progress["result"]["lifecycle"],
            &after_person_handback_progress["result"]["writer"],
            &after_person_handback_progress["result"]["last"],
            &handback_report["result"]["lifecycle"],
            &handback_report["result"]["completeness"],
            &handback_report["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!("none"),
            &json!(true),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": handback_dir.display().to_string(),
            }),
        ),
        "after handback: progress={after_person_handback_progress}, report={handback_report}"
    );
    assert_eq!(
        (
            &unattended_progress["result"]["lifecycle"],
            &unattended_progress["result"]["writer"],
            &unattended_progress["result"]["last"],
            &unattended_report["result"]["lifecycle"],
            &unattended_report["result"]["completeness"],
            &unattended_report["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!("none"),
            &json!(true),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": unattended_dir.display().to_string(),
            }),
        ),
        "unattended HumanPause must stop cleanly without waiting or inferring approval: progress={unattended_progress}, report={unattended_report}"
    );
    assert_eq!(
        (
            &fail_first_while_held["result"]["lifecycle"],
            &fail_first_while_held["result"]["writer"],
        ),
        (&json!("running"), &json!("live")),
        "before essential write failure must stay live waiting for handback: {fail_first_while_held}"
    );
    assert_eq!(
        (
            &fail_first_after_write_error["result"]["lifecycle"],
            &fail_first_after_write_error["result"]["writer"],
            &fail_first_after_write_error["result"]["last"],
            &fail_first_report["result"]["lifecycle"],
            &fail_first_report["result"]["completeness"],
            &fail_first_report["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!("none"),
            &json!(true),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({
                "kind": "resources",
                "resource": "storage",
                "folder": warc_dir.display().to_string(),
            }),
        ),
        "essential write failure must stop immediately with its failing folder: progress={fail_first_after_write_error}, report={fail_first_report}"
    );
}

/// Contrasts a durably recorded storage stop against a failed final stop write
/// across `run.progress` (live event & read), `needs_you.list`, `run.list`,
/// `run.report`, and explicit `run.resume` checking fresh storage conditions
/// without letting a warning authorize a start (#4903).
///
/// Covers: `row:RT-03`, `operation:run.progress`, `operation:run.report`, `operation:run.resume`, `error:resources_exhausted`, `error:run_interrupted`
#[test]
fn contrast_recorded_stop_and_failed_final_write_across_progress_needs_you_reads_and_fresh_resume()
{
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("contrast-stop"), env.seed()).unwrap();
    let faulted = vfs.clone();

    let (
        ok_finish,
        ok_live_final,
        ok_progress_read,
        fail_finish,
        fail_live_final,
        fail_progress_read,
        needs_after,
        listed,
    ) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        client
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                credit(1, 64),
            ])
            .await;

        // 1. Recorded stop: write fails, space freed before final stop record commits.
        call(&mut client, 2, "run.start", json!({ "run_id": "rec-ok" })).await;
        call(
            &mut client,
            3,
            "test.note",
            json!({ "run_id": "rec-ok", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Error);
        call(
            &mut client,
            4,
            "test.note",
            json!({ "run_id": "rec-ok", "value": 2 }),
        )
        .await;
        faulted.free_space();
        let ok_live_final = wait_for_final_progress(&mut client, "rec-ok").await;
        let ok_finish = call(&mut client, 5, "run.finish", json!({ "run_id": "rec-ok" })).await;
        let ok_progress_read = call(
            &mut client,
            6,
            "run.progress",
            json!({ "run_id": "rec-ok" }),
        )
        .await;

        // 2. Failed final write: disk stays full through the stop record attempt.
        call(&mut client, 7, "run.start", json!({ "run_id": "rec-fail" })).await;
        call(
            &mut client,
            8,
            "test.note",
            json!({ "run_id": "rec-fail", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Full);
        call(
            &mut client,
            9,
            "test.note",
            json!({ "run_id": "rec-fail", "value": 2 }),
        )
        .await;
        let fail_live_final = wait_for_final_progress(&mut client, "rec-fail").await;
        let fail_finish = call(
            &mut client,
            10,
            "run.finish",
            json!({ "run_id": "rec-fail" }),
        )
        .await;
        faulted.free_space();
        let fail_progress_read = call(
            &mut client,
            11,
            "run.progress",
            json!({ "run_id": "rec-fail" }),
        )
        .await;

        let listed = call(&mut client, 13, "run.list", json!({})).await;
        // Let the NeedsYou driver process the Run index write and storage sample.
        samples().await;
        let needs_after = call(&mut client, 12, "needs_you.list", json!({})).await;
        (
            ok_finish,
            ok_live_final,
            ok_progress_read,
            fail_finish,
            fail_live_final,
            fail_progress_read,
            needs_after,
            listed,
        )
    });

    // Recorded stop evidence: stopped/incomplete across finish, progress, Needs you, and list.
    assert_eq!(
        (
            &ok_finish["result"]["lifecycle"],
            &ok_finish["result"]["completeness"],
            &ok_finish["result"]["stop_reason"]["resource"],
            &ok_live_final["lifecycle"],
            &ok_live_final["writer"],
            &ok_live_final["stop_reason"]["resource"],
            &ok_progress_read["result"]["lifecycle"],
            &ok_progress_read["result"]["writer"],
            &ok_progress_read["result"]["last"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!("storage"),
            &json!("stopped"),
            &json!("none"),
            &json!("storage"),
            &json!("stopped"),
            &json!("none"),
            &json!(true),
        ),
        "rec-ok: finish={ok_finish}, live={ok_live_final}, read={ok_progress_read}"
    );

    // Failed final write evidence: resources_exhausted + interrupted (`running`, `writer: none`, no `stop_reason`).
    assert_eq!(
        (
            &fail_finish["error"]["data"]["code"],
            &fail_finish["error"]["data"]["resource"],
            &fail_live_final["lifecycle"],
            &fail_live_final["writer"],
            &fail_live_final["stop_reason"],
            &fail_progress_read["result"]["lifecycle"],
            &fail_progress_read["result"]["writer"],
            &fail_progress_read["result"]["stop_reason"],
            &fail_progress_read["result"]["last"],
        ),
        (
            &json!("resources_exhausted"),
            &json!("storage"),
            &json!("running"),
            &json!("none"),
            &Value::Null,
            &json!("running"),
            &json!("none"),
            &Value::Null,
            &json!(true),
        ),
        "rec-fail: finish={fail_finish}, live={fail_live_final}, read={fail_progress_read}"
    );

    // Needs you: `run_stopped_by_storage` lists ONLY `rec-ok`, NEVER `rec-fail`.
    let stopped_runs: Vec<&str> = needs_after["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "run_stopped_by_storage")
        .filter_map(|item| item["run"].as_str())
        .collect();
    assert_eq!(
        stopped_runs,
        vec!["rec-ok"],
        "only durably recorded stop may appear in run_stopped_by_storage: needs={needs_after}, listed={listed}"
    );

    // `run.list` distinguishes `rec-ok` (`stopped`) from `rec-fail` (`running` / interrupted).
    let list_lifecycle = |id: &str| {
        listed["result"]["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["run_id"] == id)
            .map(|run| run["lifecycle"].clone())
    };
    assert_eq!(
        (list_lifecycle("rec-ok"), list_lifecycle("rec-fail")),
        (Some(json!("stopped")), Some(json!("running"))),
        "run.list={listed}"
    );

    // Reopen in a fresh engine with long sample interval so fresh storage checks on
    // explicit resume/start are proven independently of governor ticks or warnings.
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\n{LEVELS}"),
    )
    .unwrap();
    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let ctl = view.clone();
    let vfs_name = vfs.name().to_owned();

    let (
        reopened_ok,
        reopened_fail,
        refused_ok_resume,
        refused_fail_resume,
        refused_new_start,
        resumed_ok,
        resumed_fail,
    ) = attached_with(
        &engine_with(Product::Collie, Some(noting())).with_governor(view.system()),
        || Dependencies {
            run_state: RunStateOptions {
                vfs: Some(vfs_name.clone()),
                ..RunStateOptions::default()
            },
            ..dependencies(&env)
        },
        |mut client| async move {
            opened(&mut client).await;
            let reopened_ok =
                call(&mut client, 1, "run.report", json!({ "run_id": "rec-ok" })).await;
            let reopened_fail = call(
                &mut client,
                2,
                "run.report",
                json!({ "run_id": "rec-fail" }),
            )
            .await;

            // Even if disk transitions to low warning first, then critical without any tick,
            // fresh storage check refuses both explicit resumes and any new start.
            ctl.set_free(home_disk, 1_500_000);
            ctl.set_free(home_disk, MB / 2);
            let refused_ok_resume =
                call(&mut client, 3, "run.resume", json!({ "run_id": "rec-ok" })).await;
            let refused_fail_resume = call(
                &mut client,
                4,
                "run.resume",
                json!({ "run_id": "rec-fail" }),
            )
            .await;
            let refused_new_start = call(
                &mut client,
                5,
                "run.start",
                json!({ "run_id": "never-authorized" }),
            )
            .await;

            // Free space -> explicit resume now succeeds for both Runs.
            ctl.set_free(home_disk, 50 * MB);
            let resumed_ok =
                call(&mut client, 6, "run.resume", json!({ "run_id": "rec-ok" })).await;
            let resumed_fail = call(
                &mut client,
                7,
                "run.resume",
                json!({ "run_id": "rec-fail" }),
            )
            .await;
            call(&mut client, 8, "run.finish", json!({ "run_id": "rec-ok" })).await;
            call(
                &mut client,
                9,
                "run.finish",
                json!({ "run_id": "rec-fail" }),
            )
            .await;
            (
                reopened_ok,
                reopened_fail,
                refused_ok_resume,
                refused_fail_resume,
                refused_new_start,
                resumed_ok,
                resumed_fail,
            )
        },
    );

    assert_eq!(
        (
            &reopened_ok["result"]["lifecycle"],
            &reopened_ok["result"]["completeness"],
            &reopened_fail["error"]["data"]["code"],
            &refused_ok_resume["error"]["data"]["code"],
            &refused_fail_resume["error"]["data"]["code"],
            &refused_new_start["error"]["data"]["code"],
            &resumed_ok["result"]["started_as"],
            &resumed_fail["result"]["started_as"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!("run_interrupted"),
            &json!("resources_exhausted"),
            &json!("resources_exhausted"),
            &json!("resources_exhausted"),
            &json!("resumed"),
            &json!("resumed"),
        ),
        "reopen/resume: ok={reopened_ok}, fail={reopened_fail}, r_ok={refused_ok_resume}, r_fail={refused_fail_resume}, new={refused_new_start}"
    );
}

/// After a confirmed storage stop under batch durability, `run.checkpoint`
/// evaluates storage at its own target destination (separate healthy target
/// succeeds while the Run folder stays critical; separate critical target is
/// refused with zero copy), while the Run's own `run.sqlite` retains its
/// flushed batch and resumes independently of any optional copy (#4903).
///
/// Covers: `row:RT-03`, `operation:run.checkpoint`, `error:file_write_failed`, `setting:run_state.durability`
#[test]
fn confirmed_stop_evaluates_checkpoint_at_own_destination_and_preserves_batch_boundaries() {
    let env = TestEnv::new();
    configure(
        &env,
        &format!("{LEVELS}run_state.durability = \"batch\"\nrun_state.batch.interval = \"none\"\n"),
    );
    let view = DiskView::default();
    let _home = view.mount(env.home(), 100 * MB, 50 * MB);
    let run_dir = run_folder(&env, "batched-stop");
    let run_disk = view.mount(&run_dir, 100 * MB, 50 * MB);
    let healthy_cp_dir = env.folder().join("cp-healthy");
    let critical_cp_dir = env.folder().join("cp-critical");
    std::fs::create_dir_all(&healthy_cp_dir).unwrap();
    std::fs::create_dir_all(&critical_cp_dir).unwrap();
    let _healthy_cp_disk = view.mount(&healthy_cp_dir, 100 * MB, 50 * MB);
    let _critical_cp_disk = view.mount(&critical_cp_dir, 100 * MB, MB / 2);

    let healthy_cp = healthy_cp_dir.join("copy.sqlite");
    let critical_cp = critical_cp_dir.join("copy.sqlite");
    let healthy_cp_arg = healthy_cp.display().to_string();
    let critical_cp_arg = critical_cp.display().to_string();
    let ctl = view.clone();

    let (stopped, refused_cp, healthy_cp_reply, resumed, finished) = attached_on(
        &engine_with(Product::Collie, Some(noting())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "batched-stop" }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.note",
                json!({ "run_id": "batched-stop", "value": 1 }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.note",
                json!({ "run_id": "batched-stop", "value": 2, "rides": true }),
            )
            .await;

            // Trigger confirmed storage stop on the Run's own state folder.
            ctl.set_free(run_disk, MB / 2);
            samples().await;
            let stopped = call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "batched-stop" }),
            )
            .await;

            // Keep the Run's folder STILL critical while evaluating Checkpoint targets!
            let refused_cp = call(
                &mut client,
                5,
                "run.checkpoint",
                json!({ "run_id": "batched-stop", "location": critical_cp_arg }),
            )
            .await;
            let healthy_cp_reply = call(
                &mut client,
                6,
                "run.checkpoint",
                json!({ "run_id": "batched-stop", "location": healthy_cp_arg }),
            )
            .await;

            // Recover Run folder and resume directly from `run.sqlite` (no Checkpoint needed).
            ctl.set_free(run_disk, 50 * MB);
            let resumed = call(
                &mut client,
                7,
                "run.resume",
                json!({ "run_id": "batched-stop" }),
            )
            .await;
            let finished = call(
                &mut client,
                8,
                "run.finish",
                json!({ "run_id": "batched-stop" }),
            )
            .await;
            (stopped, refused_cp, healthy_cp_reply, resumed, finished)
        },
    );

    assert_eq!(
        (
            &stopped["result"]["lifecycle"],
            &stopped["result"]["completeness"],
            &stopped["result"]["checkpoint"],
            &stopped["result"]["stop_reason"]["resource"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &Value::Null,
            &json!("storage"),
        ),
        "stopped={stopped}"
    );
    let refused_data = &refused_cp["error"]["data"];
    assert_eq!(
        (
            &refused_data["code"],
            &refused_data["side"],
            &refused_data["reason"],
            &refused_data["os_code"],
            &refused_data["path"],
            dir_entries(&critical_cp_dir),
        ),
        (
            &json!("file_write_failed"),
            &json!("engine"),
            &json!("storage_full"),
            &Value::Null,
            &json!(critical_cp_dir.display().to_string()),
            Vec::<String>::new(),
        ),
        "critical target must be refused with zero copy: {refused_cp}"
    );
    assert!(
        healthy_cp_reply.get("error").is_none() && healthy_cp.exists(),
        "separate healthy Checkpoint target must succeed while Run folder is critical: {healthy_cp_reply}"
    );
    let cp_conn = Connection::open_with_flags(
        &healthy_cp,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let cp_notes: Vec<i64> = cp_conn
        .prepare("SELECT value FROM notes ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let cp_integrity: String = cp_conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!((cp_notes, cp_integrity), (vec![1, 2], "ok".to_owned()));
    assert_eq!(
        (
            &resumed["result"]["started_as"],
            &finished["result"]["lifecycle"],
        ),
        (&json!("resumed"), &json!("finished")),
        "resumed={resumed}, finished={finished}"
    );
    let run_conn = Connection::open_with_flags(
        run_dir.join("run.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let run_notes: Vec<i64> = run_conn
        .prepare("SELECT value FROM notes ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(run_notes, vec![1, 2]);
}
