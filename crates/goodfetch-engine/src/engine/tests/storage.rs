//! The storage levels through the engine's public interface over the
//! in-memory network (spec #213's Seam 3; ADR 0122), on the paused `Clock`,
//! the governor reading the filesystems through a view the test sets: a
//! Run on a filesystem crossing `storage.critical_free` stops resumably
//! with `resource: "storage"`, a start there is refused with
//! `resources_exhausted`, and a resume once space is freed goes on; at
//! `low` a Run goes on, carries `storage_low` and its progress says so; two
//! folders on one filesystem are read once per sample; a level set to `0`
//! is listed in the report's `weakened`; a Run resumed at `low` carries
//! `storage_low` once. A Run whose end could not be recorded leaves
//! `goodfetch.run.active`. A commit the crash VFS fails is
//! rolled back and stops its Run as at `critical`, and when the commit
//! recording the stop fails too, the waiting call raises
//! `resources_exhausted`.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::home::{RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS, RUN_TRACE_STOPPED};
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use rstest::rstest;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::checkpoint::notes;
use super::disk_view::DiskView;
use super::events::credit;
use super::ops::series;
use super::run::{call, run_folder};
use super::{Client, attached_on, attached_with, dependencies, engine, engine_with, hello};
use crate::Dependencies;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::metrics::{METER, Metrics};
use crate::run_state::{RunStateOptions, RunStateTables};
use crate::tasks::BlockingPolicy;

mod critical_destination;
mod essential_stop;
mod pressure_warnings;
mod trace_loss;

const MB: u64 = 1_000_000;

/// Writes `settings` as the test home's user configuration, in the folder
/// of the tests' engines' major, after a short sample interval.
pub(super) fn configure(env: &TestEnv, settings: &str) {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 250\n{settings}"),
    )
    .unwrap();
}

/// The levels the tests set: `low` below 2 MB, `critical` below 1 MB.
const LEVELS: &str = "storage.low_free = 2000000\nstorage.critical_free = 1000000\n";

/// A Collie engine whose governor reads the filesystems through `view`.
fn viewed(view: &DiskView) -> Engine {
    engine(Product::Collie).with_governor(view.system())
}

async fn opened(client: &mut Client) {
    client.send(&[hello("collie", "0.1")]).await;
    client.next().await;
}

/// Lets the governor take a few samples on the paused clock.
async fn samples() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// Crossing `storage.critical_free` stops the Run whose run file is on that
/// filesystem at its next safe point, `stopped` and `incomplete` with
/// `resource: "storage"` and its folder, writing no Checkpoint copy onto
/// that filesystem; once space is freed, a resume
/// goes on and finishes.
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`, `operation:run.resume`
#[test]
fn a_run_on_a_filesystem_past_critical_stops_resumably_and_resumes_once_space_is_freed() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filled = view.clone();

    let (stopped, resumed, finished) = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "filled" })).await;
        filled.set_free(disk, MB / 2);
        samples().await;
        let stopped = call(&mut client, 2, "run.finish", json!({ "run_id": "filled" })).await;
        filled.set_free(disk, 50 * MB);
        let resumed = call(&mut client, 3, "run.resume", json!({ "run_id": "filled" })).await;
        let finished = call(&mut client, 4, "run.finish", json!({ "run_id": "filled" })).await;
        (stopped, resumed, finished)
    });

    let folder = run_folder(&env, "filled").display().to_string();
    assert_eq!(
        (
            &stopped["result"]["checkpoint"],
            &stopped["result"]["lifecycle"],
            &stopped["result"]["completeness"],
            &stopped["result"]["stop_reason"],
            &resumed["result"]["started_as"],
            &finished["result"]["lifecycle"],
        ),
        (
            &Value::Null,
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "resources", "resource": "storage", "folder": folder }),
            &json!("resumed"),
            &json!("finished"),
        ),
        "{stopped}"
    );
}

/// The clean stop at `critical` writes the Run's last Run-state batch into
/// its run file, a note that rode it included, and no Checkpoint copy
/// beside it (ADRs 0122 and 0142).
///
/// Covers: `row:RT-03`, `story:3-35`, `setting:storage.critical_free`, `setting:run_state.batch.interval`
#[test]
fn a_clean_stop_at_critical_writes_its_last_batch_and_no_checkpoint_copy() {
    let env = TestEnv::new();
    configure(
        &env,
        &format!("{LEVELS}run_state.durability = \"batch\"\nrun_state.batch.interval = \"none\"\n"),
    );
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filled = view.clone();
    let folder = run_folder(&env, "filled");
    let file = folder.join("run.sqlite");
    let read = file.clone();

    let (before, stopped) = attached_on(
        &engine_with(Product::Collie, Some(noting())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "filled" })).await;
            call(
                &mut client,
                2,
                "test.note",
                json!({ "run_id": "filled", "value": 1, "rides": true }),
            )
            .await;
            let before = notes(&read);
            filled.set_free(disk, MB / 2);
            samples().await;
            let stopped = call(&mut client, 3, "run.finish", json!({ "run_id": "filled" })).await;
            (before, stopped)
        },
    );

    assert_eq!(
        (
            before,
            &stopped["result"]["stop_reason"]["resource"],
            &stopped["result"]["checkpoint"],
            notes(&file),
            folder.join("checkpoint.sqlite").exists(),
        ),
        (
            Vec::<i64>::new(),
            &json!("storage"),
            &Value::Null,
            vec![1],
            false
        ),
        "{stopped}"
    );
}

/// A sample read while the filesystem was at `critical` that arrives after
/// space was freed and the Run resumed, its resume having read the
/// filesystem afresh, does not stop it again: the Run finishes (ADR 0122).
/// The governor reads on blocking threads, as in a Product, so the test
/// can hold that sample's read past the resume.
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`, `operation:run.resume`
#[test]
fn a_sample_read_before_a_resume_read_afresh_does_not_stop_the_resumed_run() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filled = view.clone();

    let on_threads = || Dependencies {
        blocking: BlockingPolicy::Threads,
        ..dependencies(&env)
    };
    let (resumed, finished) = attached_with(&viewed(&view), on_threads, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "filled" })).await;
        filled.set_free(disk, MB / 2);
        samples().await;
        call(&mut client, 2, "run.finish", json!({ "run_id": "filled" })).await;
        let late = filled.hold_next_read(disk);
        late.read().await;
        filled.set_free(disk, 50 * MB);
        let resumed = call(&mut client, 3, "run.resume", json!({ "run_id": "filled" })).await;
        late.release();
        samples().await;
        let finished = call(&mut client, 4, "run.finish", json!({ "run_id": "filled" })).await;
        (resumed, finished)
    });

    assert_eq!(
        (
            &resumed["result"]["started_as"],
            &finished["result"]["lifecycle"],
            &finished["result"]["stop_reason"],
        ),
        (&json!("resumed"), &json!("finished"), &Value::Null),
        "{finished}"
    );
}

/// A start whose run file would go to a filesystem at `critical` is
/// refused with `resources_exhausted`, an `UnavailableError` that is not
/// retryable, naming the folder, its free space and the setting, with a fix
/// that names the folder; nothing is written for it.
///
/// Covers: `row:RT-03`, `error:resources_exhausted`
#[test]
fn a_start_whose_run_file_would_go_to_a_filesystem_at_critical_is_resources_exhausted() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, MB / 2);

    let refused = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        samples().await;
        call(&mut client, 1, "run.start", json!({ "run_id": "refused" })).await
    });

    let mut data = refused["error"]["data"].clone();
    let fix = data
        .as_object_mut()
        .unwrap()
        .remove("fix")
        .unwrap_or(Value::Null);
    let runs = env.home().join("1").join("runs").display().to_string();
    assert_eq!(
        (data, fix.as_str().is_some_and(|fix| fix.contains(&runs))),
        (
            json!({
                "code": "resources_exhausted",
                "retryable": false,
                "resource": "storage",
                "run_id": "refused",
                "path": runs,
                "free_bytes": MB / 2,
                "limit": { "key": "storage.critical_free", "value": MB, "layer": "user_configuration" },
            }),
            true,
        ),
        "{refused}"
    );
    assert!(!run_folder(&env, "refused").exists());
}

/// Crossing `storage.low_free` leaves the Run working: its progress reads
/// `storage` at `low` with the folder and its free space, its report
/// carries `storage_low`, and freeing space brings its progress back to
/// `normal`.
///
/// Covers: `row:RT-03`, `setting:storage.low_free`, `event:run.progress`
#[test]
fn a_run_on_a_filesystem_past_low_goes_on_and_carries_storage_low() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filling = view.clone();

    let (progress, finished) = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        client
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} }),
                credit(1, 64),
            ])
            .await;
        call(&mut client, 2, "run.start", json!({ "run_id": "low" })).await;
        filling.set_free(disk, MB * 3 / 2);
        let mut progress = vec![next_storage(&mut client).await];
        filling.set_free(disk, 50 * MB);
        progress.push(next_storage(&mut client).await);
        let finished = call(&mut client, 3, "run.finish", json!({ "run_id": "low" })).await;
        (progress, finished)
    });

    let folder = run_folder(&env, "low").display().to_string();
    let warnings: Vec<&Value> = finished["result"]["warnings"]
        .as_array()
        .map(|warnings| warnings.iter().map(|warning| &warning["code"]).collect())
        .unwrap_or_default();
    assert_eq!(
        (
            progress,
            &finished["result"]["lifecycle"],
            warnings,
            &finished["result"]["warnings"][0]["folder"],
        ),
        (
            vec![
                json!({ "level": "low", "folder": folder, "free_bytes": MB * 3 / 2 }),
                json!({ "level": "normal", "folder": folder, "free_bytes": 50 * MB }),
            ],
            &json!("finished"),
            vec![&json!("storage_low")],
            &json!(folder),
        ),
        "{finished}"
    );
}

/// A Run warned of `storage_low` for its folder and resumed while that
/// filesystem is still at `low` carries the warning once: a resume hands
/// over no second warning for a folder its report already names (ADR
/// 0122).
///
/// Covers: `row:RT-03`, `setting:storage.low_free`, `operation:run.resume`
#[test]
fn a_run_resumed_on_a_filesystem_still_at_low_carries_storage_low_once() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, MB * 3 / 2);

    let finished = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "warned" })).await;
        samples().await;
        call(&mut client, 2, "run.pause", json!({ "run_id": "warned" })).await;
        call(&mut client, 3, "run.resume", json!({ "run_id": "warned" })).await;
        samples().await;
        call(&mut client, 4, "run.finish", json!({ "run_id": "warned" })).await
    });

    let folder = run_folder(&env, "warned").display().to_string();
    let warnings: Vec<(&Value, &Value)> = finished["result"]["warnings"]
        .as_array()
        .map(|warnings| {
            warnings
                .iter()
                .map(|warning| (&warning["code"], &warning["folder"]))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        (&finished["result"]["lifecycle"], warnings),
        (
            &json!("finished"),
            vec![(&json!("storage_low"), &json!(folder))]
        ),
        "{finished}"
    );
}

/// The next `run.progress` that carries `storage`, answered as its
/// `storage`.
async fn next_storage(client: &mut Client) -> Value {
    loop {
        let message = client.next().await.unwrap();
        let events = message["params"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for event in events {
            if event["event"] == "run.progress" && event["data"]["storage"].is_object() {
                return event["data"]["storage"].clone();
            }
        }
        if message["params"]["events"].is_array() {
            client.send(&[credit(1, 1)]).await;
        }
    }
}

/// The run folders and the Goodfetch home are on one filesystem: each
/// sample reads it once, however many of the sampled folders it holds.
///
/// Covers: `row:RT-03`, `event:engine.system_info`
#[test]
fn two_folders_on_one_filesystem_are_read_once_per_sample() {
    let env = TestEnv::new();
    configure(&env, "");
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let counted = view.clone();

    let (samples, reads) = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "counted" })).await;
        client
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 2, "method": "events.subscribe", "params": { "system_info": true } }),
                credit(2, 64),
            ])
            .await;
        let mut samples = 0;
        let before = counted.reads(disk);
        while samples < 4 {
            let message = client.next().await.unwrap();
            samples += message["params"]["events"].as_array().map_or(0, |events| {
                events
                    .iter()
                    .filter(|event| event["event"] == "engine.system_info")
                    .count()
            });
        }
        (samples, counted.reads(disk) - before)
    });

    assert!(
        (samples..=samples + 1).contains(&usize::try_from(reads).unwrap()),
        "{reads} reads in {samples} samples"
    );
}

/// A level set to `0` is off, and the Run's report lists it in
/// `weakened`.
///
/// Covers: `row:RT-03`, `setting:storage.low_free`
#[test]
fn a_level_set_to_zero_is_listed_in_the_reports_weakened() {
    let env = TestEnv::new();
    configure(&env, "storage.low_free = 0\n");
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);

    let finished = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "off" })).await;
        call(&mut client, 2, "run.finish", json!({ "run_id": "off" })).await
    });

    let weakened: Vec<&Value> = finished["result"]["weakened"]
        .as_array()
        .map(|weakened| weakened.iter().map(|setting| &setting["key"]).collect())
        .unwrap_or_default();
    assert_eq!(weakened, vec![&json!("storage.low_free")], "{finished}");
}

/// Commits the note `value` into the run file of the live Run `run_id`,
/// or, with `rides`, writes it into the writer's open Run-state batch,
/// answering whether it was acknowledged.
const NOTE: Operation = Operation {
    name: "test.note",
    description: "Commits a note into a live Run's run file.",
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

/// Charges one request to the live Run `run_id`, answering whether the
/// Usage ledger took it.
const CHARGE: Operation = Operation {
    name: "test.charge",
    description: "Charges one request to a live Run.",
    ..NOTE
};

/// The notes the tests commit, a table of every run file.
const NOTES: RunStateTables = RunStateTables {
    name: "test-notes",
    statements: &["CREATE TABLE IF NOT EXISTS notes (value INTEGER NOT NULL) STRICT"],
};

fn noting() -> Contribution {
    Contribution::new("test-storage")
        .with_run_state_tables(NOTES)
        .with_handler(Handler::new(
            &NOTE,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let value = params["value"].as_i64().unwrap();
                let Ok(run) = context.runs().live(run_id).await else {
                    return Ok::<Value, CallError>(json!({ "acknowledged": false }));
                };
                let note = move |connection: &Connection| {
                    connection
                        .execute("INSERT INTO notes (value) VALUES (?1)", [value])
                        .map(drop)
                };
                let written = if params["rides"] == json!(true) {
                    run.state.write_deferred(note).await
                } else {
                    run.state.write(note).await
                };
                Ok(json!({ "acknowledged": written.is_ok() }))
            },
        ))
        .with_handler(Handler::new(
            &CHARGE,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let run = context.runs().live(run_id).await.unwrap();
                let charged = run.charging.charge("requests", 1).await;
                Ok::<Value, CallError>(json!({ "acknowledged": charged.is_ok() }))
            },
        ))
}

/// A Collie engine with `test.note`, whose run files open through the
/// crash VFS `vfs`, on the test's paused runtime.
fn crashing<F, Fut, T>(env: &TestEnv, vfs: &CrashVfs, client: F) -> T
where
    F: FnOnce(Client) -> Fut,
    Fut: Future<Output = T>,
{
    crashing_on(
        &engine_with(Product::Collie, Some(noting())),
        env,
        vfs,
        client,
    )
}

/// [`crashing`], with `engine`, which has `test.note`.
fn crashing_on<F, Fut, T>(engine: &Engine, env: &TestEnv, vfs: &CrashVfs, client: F) -> T
where
    F: FnOnce(Client) -> Fut,
    Fut: Future<Output = T>,
{
    let name = vfs.name().to_owned();
    attached_with(
        engine,
        || Dependencies {
            run_state: RunStateOptions {
                vfs: Some(name),
                ..RunStateOptions::default()
            },
            ..dependencies(env)
        },
        client,
    )
}

/// The notes in the run file of `run_id` and its integrity check, read
/// through `vfs` once the engine stopped.
fn notes_and_integrity(env: &TestEnv, vfs: &CrashVfs, run_id: &str) -> (Vec<i64>, String) {
    let file = run_folder(env, run_id).join("run.sqlite");
    let connection = Connection::open_with_flags_and_vfs(
        &file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs.name(),
    )
    .unwrap();
    let notes = connection
        .prepare("SELECT value FROM notes ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<i64>, _>>()
        .unwrap();
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    (notes, integrity)
}

/// The crash VFS fails the I/O of a commit on `run_state`: the commit is
/// rolled back and never acknowledged, the Run stops with `resource:
/// "storage"` from its last acknowledged commit, and its resume redoes the
/// write that was in flight, which is then in the file once.
///
/// Covers: `row:RT-03`, `operation:run.resume`
#[test]
fn a_commit_that_fails_its_io_is_rolled_back_and_stops_the_run_resumably() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("storage-io"), env.seed()).unwrap();
    let faulted = vfs.clone();

    let (failed, stopped, resumed, redone) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "faulted" })).await;
        call(
            &mut client,
            2,
            "test.note",
            json!({ "run_id": "faulted", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Error);
        let failed = call(
            &mut client,
            3,
            "test.note",
            json!({ "run_id": "faulted", "value": 2 }),
        )
        .await;
        let stopped = call(&mut client, 4, "run.finish", json!({ "run_id": "faulted" })).await;
        let resumed = call(&mut client, 5, "run.resume", json!({ "run_id": "faulted" })).await;
        let redone = call(
            &mut client,
            6,
            "test.note",
            json!({ "run_id": "faulted", "value": 2 }),
        )
        .await;
        call(&mut client, 7, "run.finish", json!({ "run_id": "faulted" })).await;
        (failed, stopped, resumed, redone)
    });

    let folder = run_folder(&env, "faulted").display().to_string();
    assert_eq!(
        (
            &failed["result"]["acknowledged"],
            &stopped["result"]["stop_reason"],
            &resumed["result"]["started_as"],
            &redone["result"]["acknowledged"],
            notes_and_integrity(&env, &vfs, "faulted"),
        ),
        (
            &json!(false),
            &json!({ "kind": "resources", "resource": "storage", "folder": folder }),
            &json!("resumed"),
            &json!(true),
            (vec![1, 2], "ok".to_owned()),
        ),
        "{stopped}"
    );
}

/// The crash VFS's disk is full from a transaction of the Usage ledger on:
/// it is rolled back and the charge never acknowledged, and every Run of
/// the engine stops with `resource: "storage"`, the one charging and one
/// that charged nothing alike; their stops meet the same full disk, so
/// each waiting call raises `resources_exhausted`, and once space is freed
/// each resumes, the ledger passing `PRAGMA integrity_check`.
///
/// Covers: `row:RT-03`, `error:resources_exhausted`, `operation:usage.set`
#[test]
fn a_usage_ledger_transaction_that_meets_a_full_disk_stops_every_run_of_the_engine() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("ledger-full"), env.seed()).unwrap();
    let faulted = vfs.clone();
    let limit = json!({
        "scope": "install",
        "usage_kind": "requests",
        "period": { "every": "month", "time_zone": "UTC" },
        "amount": 100,
    });

    let (charged, other, resumed) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "usage.set", limit).await;
        call(&mut client, 2, "run.start", json!({ "run_id": "charging" })).await;
        call(&mut client, 3, "run.start", json!({ "run_id": "other" })).await;
        faulted.fail_at(faulted.operations(), IoFault::Full);
        let charged = call(
            &mut client,
            4,
            "test.charge",
            json!({ "run_id": "charging" }),
        )
        .await;
        samples().await;
        faulted.free_space();
        let other = call(&mut client, 5, "run.finish", json!({ "run_id": "other" })).await;
        let resumed = [
            call(
                &mut client,
                6,
                "run.resume",
                json!({ "run_id": "charging" }),
            )
            .await,
            call(&mut client, 7, "run.resume", json!({ "run_id": "other" })).await,
        ];
        call(
            &mut client,
            8,
            "run.finish",
            json!({ "run_id": "charging" }),
        )
        .await;
        call(&mut client, 9, "run.finish", json!({ "run_id": "other" })).await;
        (charged, other, resumed)
    });

    let ledger = Connection::open_with_flags_and_vfs(
        crate::home::Home::new(env.home().to_owned()).usage_ledger(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs.name(),
    )
    .unwrap();
    let integrity: String = ledger
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        (
            &charged["result"]["acknowledged"],
            &other["error"]["data"]["code"],
            &other["error"]["data"]["resource"],
            &resumed[0]["result"]["started_as"],
            &resumed[1]["result"]["started_as"],
            integrity.as_str(),
        ),
        (
            &json!(false),
            &json!("resources_exhausted"),
            &json!("storage"),
            &json!("resumed"),
            &json!("resumed"),
            "ok",
        ),
        "{other}"
    );
}

/// The crash VFS's disk is full from a commit on `run_state` on, so the
/// commit recording the stop fails too: the Run is left with no live
/// writer, interrupted as after a crash, its waiting `run.finish` raises
/// `resources_exhausted`, and once space is freed a resume goes on from its
/// last acknowledged commit.
///
/// Covers: `row:RT-03`, `error:resources_exhausted`, `operation:run.resume`
#[test]
fn when_the_commit_recording_the_stop_fails_too_the_waiting_call_raises_resources_exhausted() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("storage-full"), env.seed()).unwrap();
    let faulted = vfs.clone();

    let (failed, stopped, resumed, finished) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "full" })).await;
        call(
            &mut client,
            2,
            "test.note",
            json!({ "run_id": "full", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Full);
        let failed = call(
            &mut client,
            3,
            "test.note",
            json!({ "run_id": "full", "value": 2 }),
        )
        .await;
        let stopped = call(&mut client, 4, "run.finish", json!({ "run_id": "full" })).await;
        faulted.free_space();
        let resumed = call(&mut client, 5, "run.resume", json!({ "run_id": "full" })).await;
        call(
            &mut client,
            6,
            "test.note",
            json!({ "run_id": "full", "value": 2 }),
        )
        .await;
        let finished = call(&mut client, 7, "run.finish", json!({ "run_id": "full" })).await;
        (failed, stopped, resumed, finished)
    });

    assert_eq!(
        (
            &failed["result"]["acknowledged"],
            &stopped["error"]["data"]["code"],
            &stopped["error"]["data"]["resource"],
            &resumed["result"]["started_as"],
            &finished["result"]["lifecycle"],
            notes_and_integrity(&env, &vfs, "full"),
        ),
        (
            &json!(false),
            &json!("resources_exhausted"),
            &json!("storage"),
            &json!("resumed"),
            &json!("finished"),
            (vec![1, 2], "ok".to_owned()),
        ),
        "{stopped}"
    );
}

/// A Run whose end its run file could not record, left interrupted with
/// no live writer (ADR 0122), is no longer counted live: the runtime's
/// `goodfetch.run.active` goes back down, as for an end that was recorded.
///
/// Covers: `story:3-103`, `row:RT-03`
#[test]
fn a_run_whose_end_could_not_be_recorded_is_no_longer_counted_active() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("storage-gauge"), env.seed()).unwrap();
    let faulted = vfs.clone();
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let engine = engine_with(Product::Collie, Some(noting()))
        .with_metrics(Metrics::new(&provider.meter(METER)));
    let active = move || {
        series(&registry)
            .into_iter()
            .filter(|series| series.starts_with("goodfetch_run_active"))
            .collect::<Vec<_>>()
    };
    let scraped = active.clone();

    let (while_live, stopped) = crashing_on(&engine, &env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "gauged" })).await;
        let while_live = scraped();
        faulted.fail_at(faulted.operations(), IoFault::Full);
        call(
            &mut client,
            2,
            "test.note",
            json!({ "run_id": "gauged", "value": 1 }),
        )
        .await;
        let stopped = call(&mut client, 3, "run.finish", json!({ "run_id": "gauged" })).await;
        (while_live, stopped)
    });

    assert_eq!(
        (while_live, &stopped["error"]["data"]["code"], active()),
        (
            vec![r#"goodfetch_run_active{run_kind="collie"} 1"#.to_owned()],
            &json!("resources_exhausted"),
            vec![r#"goodfetch_run_active{run_kind="collie"} 0"#.to_owned()],
        ),
        "{stopped}"
    );
}

/// At `low`, a periodic Checkpoint onto that filesystem is skipped, while
/// the run file still holds the state; once space is freed the next one is
/// written.
///
/// Covers: `row:RT-03`, `setting:checkpoint.interval`
#[test]
fn a_periodic_checkpoint_onto_a_filesystem_at_low_is_skipped() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, MB * 3 / 2);
    let freed = view.clone();
    let checkpoint = run_folder(&env, "periodic").join("checkpoint.sqlite");
    let watched = checkpoint.clone();

    let (skipped, written) = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "periodic", "settings": { "checkpoint": { "interval": 2000 } } }),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let skipped = !watched.exists();
        freed.set_free(disk, 50 * MB);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let written = watched.exists();
        call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "periodic" }),
        )
        .await;
        (skipped, written)
    });

    assert_eq!((skipped, written), (true, true), "{}", checkpoint.display());
}

/// At `critical`, `run.checkpoint` onto that filesystem fails at once with
/// `file_write_failed`, side `engine`, reason `storage_full`, writing
/// nothing.
///
/// Covers: `row:RT-03`, `operation:run.checkpoint`, `error:file_write_failed`
#[test]
fn a_checkpoint_onto_a_filesystem_at_critical_fails_and_writes_nothing() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let full = env.folder().join("full");
    std::fs::create_dir_all(&full).unwrap();
    view.mount(&full, 100 * MB, MB / 2);
    let location = full.join("copy.sqlite");
    let asked = location.display().to_string();

    let failed = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "copied" })).await;
        let failed = call(
            &mut client,
            2,
            "run.checkpoint",
            json!({ "run_id": "copied", "location": asked }),
        )
        .await;
        call(&mut client, 3, "run.finish", json!({ "run_id": "copied" })).await;
        failed
    });

    let data = &failed["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["reason"],
            &data["side"],
            location.exists()
        ),
        (
            &json!("file_write_failed"),
            &json!("storage_full"),
            &json!("engine"),
            false
        ),
        "{failed}"
    );
}

const TRACE_ENTRY: Operation = Operation {
    name: "test.trace_entry",
    description: "Appends one Provenance entry and one RequestLog entry to a live Run's trace.",
    ..NOTE
};

fn tracing_ops() -> Contribution {
    Contribution::new("test-storage-trace").with_handler(Handler::new(
        &TRACE_ENTRY,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let step = params["step"].as_i64().unwrap();
            let run = context.runs().live(run_id).await.unwrap();
            run.trace
                .provenance(json!({ "action": "step", "step": step }))
                .await
                .unwrap();
            crate::run_trace::RequestLog::new(&run.trace)
                .record(&PAGE_REQUEST_FAILED, &json!({ "step": step }))
                .await
                .unwrap();
            Ok::<Value, CallError>(json!({ "stopped": run.trace.is_stopped() }))
        },
    ))
}

#[derive(Default)]
struct RecordingStorageNotifier {
    sent: Arc<crate::sync::Mutex<Vec<crate::notification::EngineNotification>>>,
}

impl RecordingStorageNotifier {
    fn sent(&self) -> Vec<crate::notification::EngineNotification> {
        self.sent.lock().clone()
    }
}

impl crate::notification::NotificationDispatcher for RecordingStorageNotifier {
    fn dispatch(
        &self,
        _context: crate::EngineContext,
        notification: crate::notification::EngineNotification,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        let sent = Arc::clone(&self.sent);
        Box::pin(async move {
            sent.lock().push(notification);
            true
        })
    }
}

#[derive(Clone, Default)]
struct RecordingRunEndStops {
    reports: Arc<crate::sync::Mutex<Vec<goodfetch_protocol::run::RunReport>>>,
}

impl RecordingRunEndStops {
    fn reports(&self) -> Vec<goodfetch_protocol::run::RunReport> {
        self.reports.lock().clone()
    }
}

impl crate::runs::RunEndHandler for RecordingRunEndStops {
    fn has_work<'a>(
        &'a self,
        _check: &'a crate::runs::RunEndCheck<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }

    fn on_run_end<'a>(
        &'a self,
        context: &'a crate::runs::RunEndedContext<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        self.reports.lock().push(context.report.clone());
        Box::pin(async {})
    }
}

/// A Run whose trace folder's filesystem reaches `critical` stops its trace
/// with ADR 0031's `"no_trace"` mark, writes the stop marker so a later read
/// of the trace shows where it stopped, and ignores later entries while the
/// Run itself (whose run file is on a healthy filesystem) finishes cleanly
/// (ADRs 0031 and 0122).
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn a_run_trace_on_a_filesystem_at_critical_stops_with_no_trace_mark_and_shows_where_it_stopped() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let folder = run_folder(&env, "traced");
    let trace_dir = folder.join("trace");
    let trace_disk = view.mount(&trace_dir, 100 * MB, 50 * MB);
    let filling = view.clone();

    let (after_stop, finished) = attached_on(
        &engine_with(Product::Collie, Some(tracing_ops())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "traced" })).await;
            call(
                &mut client,
                2,
                "test.trace_entry",
                json!({ "run_id": "traced", "step": 1 }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.trace_entry",
                json!({ "run_id": "traced", "step": 2 }),
            )
            .await;
            filling.set_free(trace_disk, MB / 2);
            samples().await;
            let after_stop = call(
                &mut client,
                4,
                "test.trace_entry",
                json!({ "run_id": "traced", "step": 3 }),
            )
            .await;
            let finished = call(&mut client, 5, "run.finish", json!({ "run_id": "traced" })).await;
            (after_stop, finished)
        },
    );

    assert_eq!(after_stop["result"]["stopped"], json!(true), "{after_stop}");
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let warnings = finished["result"]["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| {
            w["code"] == json!("no_trace") && w["folder"] == json!(trace_dir.display().to_string())
        }),
        "expected no_trace warning naming trace folder, got {warnings:?}"
    );

    let stopped_json: Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join(RUN_TRACE_STOPPED)).unwrap())
            .unwrap();
    assert_eq!(stopped_json["mark"], json!("no_trace"));
    assert_eq!(stopped_json["reason"], json!("storage_critical"));
    assert_eq!(
        stopped_json["folder"],
        json!(trace_dir.display().to_string())
    );
    assert_eq!(stopped_json["files"][RUN_TRACE_PROVENANCE], json!(2));
    assert_eq!(stopped_json["files"][RUN_TRACE_REQUESTS], json!(2));

    for rel in [RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS] {
        let lines: Vec<Value> = std::fs::read_to_string(folder.join(rel))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines.len(),
            3,
            "2 entries + 1 stop mark in {rel}: {lines:?}"
        );
        assert_eq!(lines[2]["event"], json!("run_trace.stopped"));
        assert_eq!(lines[2]["mark"], json!("no_trace"));
        assert_eq!(lines[2]["reason"], json!("storage_critical"));
    }
}

/// A `run.trace` copy onto a filesystem at `critical` fails at once with
/// `file_write_failed`, side `engine`, reason `storage_full`, naming the
/// folder, and leaves no trace copy; once space is freed, `run.trace` succeeds (ADR 0122).
///
/// Covers: `row:RT-03`, `error:file_write_failed`, `operation:run.trace`
#[test]
fn a_run_trace_copy_onto_a_filesystem_at_critical_fails_with_storage_full_and_writes_nothing() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let folder = run_folder(&env, "trace-copy");
    let trace_copies = folder.join("trace-copies");
    let filling = view.clone();
    let checked_copies = trace_copies.clone();

    let (failed, succeeded) = attached_on(
        &engine_with(Product::Collie, Some(tracing_ops())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "trace-copy" }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.trace_entry",
                json!({ "run_id": "trace-copy", "step": 1 }),
            )
            .await;
            call(
                &mut client,
                3,
                "run.finish",
                json!({ "run_id": "trace-copy" }),
            )
            .await;
            filling.set_free(home_disk, MB / 2);
            let failed = call(
                &mut client,
                4,
                "run.trace",
                json!({ "run_id": "trace-copy" }),
            )
            .await;
            assert!(
                !checked_copies.exists()
                    || std::fs::read_dir(&checked_copies).unwrap().next().is_none(),
                "critical run.trace must leave no trace copy"
            );
            filling.set_free(home_disk, 50 * MB);
            let succeeded = call(
                &mut client,
                5,
                "run.trace",
                json!({ "run_id": "trace-copy" }),
            )
            .await;
            (failed, succeeded)
        },
    );

    let data = &failed["error"]["data"];
    assert_eq!(
        (&data["code"], &data["side"], &data["reason"], &data["path"]),
        (
            &json!("file_write_failed"),
            &json!("engine"),
            &json!("storage_full"),
            &json!(folder.display().to_string()),
        ),
        "{failed}"
    );
    let trace = &succeeded["result"]["trace"];
    assert!(trace["size"].as_u64().unwrap_or(0) > 0, "{succeeded}");
    let location = trace["location"].as_str().unwrap();
    assert!(std::path::Path::new(location).exists(), "{succeeded}");
}

/// Stopping a Run at the `critical` storage level notifies Run-end observers
/// once per recorded stop (`lifecycle: stopped`, `completeness: incomplete`)
/// without duplicating `run_incomplete` through `NotificationDispatcher`; only
/// an unrecorded critical storage stop (where the run file could not commit
/// and observers could not run) dispatches `storage_critical_stop_notification`
/// directly (ADRs 0027 and 0122).
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn a_critical_storage_stop_raises_adr_0027_notification_once_per_stop() {
    assert_recorded_critical_storage_stops();
    assert_unrecorded_critical_storage_stop();
}

fn assert_recorded_critical_storage_stops() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let toggle = view.clone();
    let notifier = Arc::new(RecordingStorageNotifier::default());
    let observer = RecordingRunEndStops::default();
    let engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-storage-notifier")
                .with_notification_dispatcher(
                    Arc::clone(&notifier) as Arc<dyn crate::notification::NotificationDispatcher>
                )
                .with_run_end_observer(crate::runs::RunEndObserver::new(observer.clone())),
        ),
    )
    .with_governor(view.system());

    let (first_stop, second_stop) = attached_on(&engine, &env, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "notified" })).await;
        toggle.set_free(disk, MB / 2);
        samples().await;
        samples().await;
        let first_stop = call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "notified" }),
        )
        .await;

        toggle.set_free(disk, 50 * MB);
        call(
            &mut client,
            3,
            "run.resume",
            json!({ "run_id": "notified" }),
        )
        .await;
        toggle.set_free(disk, MB / 2);
        samples().await;
        let second_stop = call(
            &mut client,
            4,
            "run.finish",
            json!({ "run_id": "notified" }),
        )
        .await;
        (first_stop, second_stop)
    });

    let folder = run_folder(&env, "notified").display().to_string();
    assert_eq!(
        first_stop["result"]["stop_reason"]["resource"],
        json!("storage")
    );
    assert_eq!(
        second_stop["result"]["stop_reason"]["resource"],
        json!("storage")
    );

    let reports = observer.reports();
    assert_eq!(
        reports.len(),
        2,
        "expected 1 RunEndObserver invocation per recorded stop: {reports:?}"
    );
    for report in &reports {
        assert_eq!(report.run_id.as_str(), "notified");
        assert_eq!(
            report.lifecycle,
            goodfetch_protocol::run::Lifecycle::Stopped
        );
        assert_eq!(
            report.completeness,
            goodfetch_protocol::run::Completeness::Incomplete
        );
        assert!(matches!(
            &report.stop_reason,
            Some(goodfetch_protocol::run::StopReason::Resources {
                resource: goodfetch_protocol::run::Resource::Storage,
                folder: Some(reported_folder),
            }) if reported_folder == &folder
        ));
    }
    assert!(
        notifier.sent().is_empty(),
        "recorded critical stops must not duplicate run_incomplete via NotificationDispatcher: {:?}",
        notifier.sent()
    );
}

fn assert_unrecorded_critical_storage_stop() {
    // When the run file itself cannot record the stop (`Ended::Unrecorded`),
    // observers cannot run, so `Recording::end` dispatches the storage-critical
    // `run_incomplete` Notification directly.
    let unrecorded_env = TestEnv::new();
    configure(&unrecorded_env, "");
    let vfs = CrashVfs::register(
        &unrecorded_env.unique_name("unrecorded-notify"),
        unrecorded_env.seed(),
    )
    .unwrap();
    let faulted = vfs.clone();
    let unrecorded_notifier = Arc::new(RecordingStorageNotifier::default());
    let unrecorded_observer = RecordingRunEndStops::default();
    let unrecorded_engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-unrecorded-storage-notifier")
                .with_notification_dispatcher(Arc::clone(&unrecorded_notifier)
                    as Arc<dyn crate::notification::NotificationDispatcher>)
                .with_run_end_observer(crate::runs::RunEndObserver::new(
                    unrecorded_observer.clone(),
                )),
        ),
    );
    let vfs_name = vfs.name().to_owned();
    let unrecorded_reply = attached_with(
        &unrecorded_engine,
        || {
            let mut deps = dependencies(&unrecorded_env);
            deps.blocking = BlockingPolicy::Inline;
            deps.run_state = RunStateOptions {
                vfs: Some(vfs_name),
                ..RunStateOptions::default()
            };
            deps
        },
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "unrecorded-notified" }),
            )
            .await;
            faulted.fail_at(faulted.operations(), IoFault::Full);
            call(
                &mut client,
                2,
                "run.finish",
                json!({ "run_id": "unrecorded-notified" }),
            )
            .await
        },
    );
    assert_eq!(
        unrecorded_reply["error"]["data"]["code"],
        json!("resources_exhausted"),
        "{unrecorded_reply}"
    );
    assert!(
        unrecorded_observer.reports().is_empty(),
        "unrecorded stop must not invoke RunEndObserver"
    );
    let sent = unrecorded_notifier.sent();
    assert_eq!(
        sent.len(),
        1,
        "unrecorded critical stop must dispatch 1 storage_critical_stop_notification: {sent:?}"
    );
    assert_eq!(sent[0].event, NotificationEvent::RUN_INCOMPLETE);
    assert_eq!(
        sent[0].run_id.as_ref().map(RunId::as_str),
        Some("unrecorded-notified")
    );
    let unrecorded_folder = run_folder(&unrecorded_env, "unrecorded-notified")
        .display()
        .to_string();
    assert!(
        sent[0].text.contains(&unrecorded_folder),
        "{}",
        sent[0].text
    );
}

/// With the crash VFS's full disk at a Run-state batch's write, the Run stops
/// with `resource: "storage"` from its last written batch, `PRAGMA
/// integrity_check` passes, the resume redoes at most that batch and the
/// attempts in flight (`batch`) or only those in flight (`full`), and the
/// resumed report says how much it redid (ADRs 0122 and 0142).
///
/// Covers: `row:RT-03`, `operation:run.resume`, `setting:run_state.durability`
#[rstest]
#[case::batch_full_disk("batch", IoFault::Full, vec![1], 2)]
#[case::full_full_disk("full", IoFault::Full, vec![1, 2, 3], 0)]
#[case::batch_recorded_stop("batch", IoFault::Error, vec![1], 2)]
#[case::full_recorded_stop("full", IoFault::Error, vec![1, 2, 3], 0)]
fn a_full_disk_at_a_run_state_batch_stops_from_last_batch_and_resumed_report_says_what_it_redid(
    #[case] durability: &str,
    #[case] fault: IoFault,
    #[case] committed_before_resume: Vec<i64>,
    #[case] expected_batch_writes_redone: u64,
) {
    let env = TestEnv::new();
    configure(
        &env,
        &format!("run_state.durability = \"{durability}\"\nrun_state.batch.interval = \"none\"\n"),
    );
    let label = match fault {
        IoFault::Full => "full",
        IoFault::Error => "io",
    };
    let vfs = CrashVfs::register(
        &env.unique_name(&format!("batch-{durability}-{label}")),
        env.seed(),
    )
    .unwrap();
    let faulted = vfs.clone();
    let run_id = format!("batched-{durability}-{label}");
    let run_id_clone = run_id.clone();
    let run_file = run_folder(&env, &run_id).join("run.sqlite");

    let (failed, stopped, before_resume, resumed, finished) =
        crashing(&env, &vfs, |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": run_id_clone }),
            )
            .await;
            // Batch 1 (committed synced barrier).
            call(
                &mut client,
                2,
                "test.note",
                json!({ "run_id": run_id_clone, "value": 1 }),
            )
            .await;
            // Batch 2 (at `batch`, these ride the open batch; at `full`, each commits).
            call(
                &mut client,
                3,
                "test.note",
                json!({ "run_id": run_id_clone, "value": 2, "rides": true }),
            )
            .await;
            call(
                &mut client,
                4,
                "test.note",
                json!({ "run_id": run_id_clone, "value": 3, "rides": true }),
            )
            .await;
            // Fault fires at batch 2's write (note 4 is the in-flight barrier).
            faulted.fail_at(faulted.operations(), fault);
            let failed = call(
                &mut client,
                5,
                "test.note",
                json!({ "run_id": run_id_clone, "value": 4 }),
            )
            .await;
            let stopped = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": run_id_clone }),
            )
            .await;
            faulted.free_space();
            let before_resume = {
                let connection = Connection::open_with_flags_and_vfs(
                    &run_file,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    faulted.name(),
                )
                .unwrap();
                let notes = connection
                    .prepare("SELECT value FROM notes ORDER BY rowid")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<Vec<i64>, _>>()
                    .unwrap();
                let integrity: String = connection
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .unwrap();
                (notes, integrity)
            };

            let resumed = call(
                &mut client,
                7,
                "run.resume",
                json!({ "run_id": run_id_clone }),
            )
            .await;
            for (offset, value) in [2_i64, 3, 4].into_iter().enumerate() {
                if !before_resume.0.contains(&value) {
                    call(
                        &mut client,
                        8 + i64::try_from(offset).unwrap(),
                        "test.note",
                        json!({ "run_id": run_id_clone, "value": value }),
                    )
                    .await;
                }
            }
            let finished = call(
                &mut client,
                20,
                "run.finish",
                json!({ "run_id": run_id_clone }),
            )
            .await;
            (failed, stopped, before_resume, resumed, finished)
        });

    let folder = run_folder(&env, &run_id).display().to_string();
    assert_eq!(failed["result"]["acknowledged"], json!(false), "{failed}");
    match fault {
        IoFault::Full => {
            assert_eq!(
                (
                    &stopped["error"]["data"]["code"],
                    &stopped["error"]["data"]["resource"],
                ),
                (&json!("resources_exhausted"), &json!("storage")),
                "{stopped}"
            );
        }
        IoFault::Error => {
            assert_eq!(
                stopped["result"]["stop_reason"],
                json!({ "kind": "resources", "resource": "storage", "folder": folder }),
                "{stopped}"
            );
            assert_eq!(stopped["result"]["redone"], Value::Null, "{stopped}");
        }
    }
    assert_eq!(before_resume, (committed_before_resume, "ok".to_owned()));
    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        finished["result"]["redone"],
        json!({
            "attempts": 1,
            "batch_writes": expected_batch_writes_redone,
        }),
        "{finished}"
    );
    assert_eq!(
        notes_and_integrity(&env, &vfs, &run_id),
        (vec![1, 2, 3, 4], "ok".to_owned())
    );
}

/// After a storage failure interrupts a write, when the small stop record
/// commits on a healthy path, reopening in a fresh engine reports `stopped`
/// and `incomplete`, and an independent healthy Checkpoint destination stays
/// usable (#4884).
///
/// Covers: `row:RT-03`, `operation:run.report`, `operation:run.checkpoint`
#[test]
fn a_healthy_stop_record_after_storage_failure_reopens_stopped_incomplete_with_checkpoint_usable() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("stop-ok"), env.seed()).unwrap();
    let faulted = vfs.clone();
    let checkpoint_dir = env.folder().join("healthy-checkpoints");
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    let checkpoint_path = checkpoint_dir.join("stopped-copy.sqlite");
    let checkpoint_arg = checkpoint_path.display().to_string();

    let (failed_write, finished) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(&mut client, 1, "run.start", json!({ "run_id": "stop-ok" })).await;
        call(
            &mut client,
            2,
            "test.note",
            json!({ "run_id": "stop-ok", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Error);
        let failed = call(
            &mut client,
            3,
            "test.note",
            json!({ "run_id": "stop-ok", "value": 2 }),
        )
        .await;
        // Free space before stop so the small stop record succeeds cleanly.
        faulted.free_space();
        let finished = call(&mut client, 4, "run.finish", json!({ "run_id": "stop-ok" })).await;
        (failed, finished)
    });

    // Reopen in a fresh engine: verify stopped + incomplete and independent Checkpoint works.
    let (reopened_report, checkpoint_reply) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        let report = call(&mut client, 1, "run.report", json!({ "run_id": "stop-ok" })).await;
        let copied = call(
            &mut client,
            2,
            "run.checkpoint",
            json!({ "run_id": "stop-ok", "location": checkpoint_arg }),
        )
        .await;
        (report, copied)
    });

    assert_eq!(failed_write["result"]["acknowledged"], json!(false));
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            &finished["result"]["completeness"],
            &finished["result"]["stop_reason"]["kind"],
            &finished["result"]["stop_reason"]["resource"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!("resources"),
            &json!("storage"),
        ),
        "{finished}"
    );
    assert_eq!(
        (
            &reopened_report["result"]["lifecycle"],
            &reopened_report["result"]["completeness"],
            checkpoint_reply.get("error"),
            checkpoint_path.exists(),
        ),
        (&json!("stopped"), &json!("incomplete"), None, true),
        "report={reopened_report}, checkpoint={checkpoint_reply}"
    );
    assert_eq!(
        notes_and_integrity(&env, &vfs, "stop-ok"),
        (vec![1], "ok".to_owned())
    );
}

/// When the small stop record fails too after a storage failure, the waiting
/// call receives `resources_exhausted` and reopening in a fresh engine reports
/// `run_interrupted` (#4884).
///
/// Covers: `row:RT-03`, `error:resources_exhausted`, `error:run_interrupted`,
/// `operation:run.report`
#[test]
fn a_failed_stop_record_gives_waiter_resources_exhausted_and_reopen_run_interrupted() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("stop-fail"), env.seed()).unwrap();
    let faulted = vfs.clone();

    let (failed_stop_write, waiter_reply) = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "stop-fail" }),
        )
        .await;
        call(
            &mut client,
            2,
            "test.note",
            json!({ "run_id": "stop-fail", "value": 1 }),
        )
        .await;
        faulted.fail_at(faulted.operations(), IoFault::Full);
        let failed = call(
            &mut client,
            3,
            "test.note",
            json!({ "run_id": "stop-fail", "value": 2 }),
        )
        .await;
        let waiter = call(
            &mut client,
            4,
            "run.finish",
            json!({ "run_id": "stop-fail" }),
        )
        .await;
        (failed, waiter)
    });
    vfs.free_space();

    let interrupted_report = crashing(&env, &vfs, |mut client| async move {
        opened(&mut client).await;
        call(
            &mut client,
            1,
            "run.report",
            json!({ "run_id": "stop-fail" }),
        )
        .await
    });

    assert_eq!(failed_stop_write["result"]["acknowledged"], json!(false));
    assert_eq!(
        (
            &waiter_reply["error"]["data"]["code"],
            &waiter_reply["error"]["data"]["resource"],
            &interrupted_report["error"]["data"]["code"],
        ),
        (
            &json!("resources_exhausted"),
            &json!("storage"),
            &json!("run_interrupted"),
        ),
        "waiter={waiter_reply}, report={interrupted_report}"
    );
}

/// If a resume fails after reopening the run file but before committing live
/// state in the registry, the remembered unrecorded critical-storage stop and
/// its prior `redone` counters stay intact for `run.report` and for the
/// subsequent successful resume (neither lost nor double-counted).
///
/// Covers: `row:RT-03`, `operation:run.resume`, `operation:run.report`
#[test]
fn a_failed_resume_before_commit_preserves_unrecorded_stop_and_prior_redone_counts() {
    use crate::sync::{AtomicBool, Ordering};

    let env = TestEnv::new();
    configure(
        &env,
        "run_state.durability = \"batch\"\nrun_state.batch.interval = \"none\"\n",
    );
    let vfs =
        CrashVfs::register(&env.unique_name("resume-fail-before-commit"), env.seed()).unwrap();
    let faulted = vfs.clone();
    let fail_once = Arc::new(AtomicBool::new(true));
    let reader_flag = Arc::clone(&fail_once);
    let contribution = noting().with_limit_scope_reader(Arc::new(move |_| {
        if reader_flag.swap(false, Ordering::SeqCst) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(Vec::new())
    }));
    let engine = engine_with(Product::Collie, Some(contribution));
    let run_id = "resume-fail-before-commit";

    let (stopped, failed_resume, report_after_fail, resumed, finished) =
        crashing_on(&engine, &env, &vfs, |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": run_id })).await;
            call(
                &mut client,
                2,
                "test.note",
                json!({ "run_id": run_id, "value": 1 }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.note",
                json!({ "run_id": run_id, "value": 2, "rides": true }),
            )
            .await;
            call(
                &mut client,
                4,
                "test.note",
                json!({ "run_id": run_id, "value": 3, "rides": true }),
            )
            .await;
            faulted.fail_at(faulted.operations(), IoFault::Full);
            let _ = call(
                &mut client,
                5,
                "test.note",
                json!({ "run_id": run_id, "value": 4 }),
            )
            .await;
            let stopped = call(&mut client, 6, "run.finish", json!({ "run_id": run_id })).await;
            faulted.free_space();

            // First resume fails after reopen, before committing live state.
            let failed_resume =
                call(&mut client, 7, "run.resume", json!({ "run_id": run_id })).await;
            // Remembered unrecorded stop must still be reported before commit.
            let report_after_fail =
                call(&mut client, 8, "run.report", json!({ "run_id": run_id })).await;
            // Second resume succeeds and must carry the exact prior redone counts once.
            let resumed = call(&mut client, 9, "run.resume", json!({ "run_id": run_id })).await;
            let finished = call(&mut client, 10, "run.finish", json!({ "run_id": run_id })).await;
            (stopped, failed_resume, report_after_fail, resumed, finished)
        });

    assert_eq!(
        (
            &stopped["error"]["data"]["code"],
            &stopped["error"]["data"]["resource"],
        ),
        (&json!("resources_exhausted"), &json!("storage")),
        "{stopped}"
    );
    assert!(
        failed_resume.get("error").is_some(),
        "first resume must fail before commit: {failed_resume}"
    );
    assert_eq!(
        (
            &report_after_fail["error"]["data"]["code"],
            &report_after_fail["error"]["data"]["resource"],
        ),
        (&json!("resources_exhausted"), &json!("storage")),
        "unrecorded stop must survive a failed pre-commit resume: {report_after_fail}"
    );
    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        finished["result"]["redone"],
        json!({
            "attempts": 1,
            "batch_writes": 2,
        }),
        "{finished}"
    );
}

fn person_hold_ops(
    browser: Arc<crate::sync::Mutex<Option<crate::governor::GovernedBrowser>>>,
) -> Contribution {
    use crate::governor::{BrowserUse, PageHold};
    use goodfetch_protocol::governor::WorkKind;

    const HOLD_OP: Operation = Operation {
        name: "test.person_hold",
        description: "Test operation toggling PageHold::Person and probing admission.",
        ..NOTE
    };

    #[derive(serde::Deserialize)]
    struct HoldParams {
        run_id: RunId,
        action: String,
        #[serde(default)]
        folder: Option<String>,
    }

    Contribution::new("test-person-hold").with_handler(Handler::new(
        &HOLD_OP,
        move |params: HoldParams, context: CallContext| {
            let browser = Arc::clone(&browser);
            async move {
                let run = context.runs().live(params.run_id.clone()).await.unwrap();
                let share = run.governor.share();
                match params.action.as_str() {
                    "take" => {
                        let governed = share.browser(42_424);
                        governed.report(BrowserUse {
                            open_pages: 1,
                            held: PageHold::Person,
                        });
                        *browser.lock() = Some(governed);
                        Ok::<Value, CallError>(json!({ "ok": true }))
                    }
                    "release" => {
                        if let Some(governed) = browser.lock().as_ref() {
                            governed.report(BrowserUse {
                                open_pages: 1,
                                held: PageHold::None,
                            });
                        }
                        Ok::<Value, CallError>(json!({ "ok": true }))
                    }
                    "try_admit" => {
                        let admitted = share.try_admit(WorkKind::BrowserPage).is_some();
                        let stopping = run.identity.is_stopping();
                        Ok::<Value, CallError>(json!({
                            "admitted": admitted,
                            "stopping": stopping,
                        }))
                    }
                    "watch_essential" => {
                        let folder =
                            std::path::PathBuf::from(params.folder.expect("folder required"));
                        let critical = context
                            .runs()
                            .watch_essential_folder(
                                params.run_id,
                                folder,
                                crate::metrics::StorageHolds::from(
                                    goodfetch_protocol::storage::SampledFolder::RunState,
                                ),
                            )
                            .await;
                        Ok::<Value, CallError>(json!({ "critical": critical }))
                    }
                    other => panic!("unexpected action `{other}`"),
                }
            }
        },
    ))
}

/// On a filesystem at `critical`, a Run holding a page under a person's Live
/// view control (`PageHold::Person`) is not ended while held, admits nothing
/// new, and stops with `resource: "storage"` as soon as the person hands back
/// or leaves (ADR 0122).
///
/// Covers: `story:12-57`, `row:RT-03`, `setting:storage.critical_free`
#[test]
fn a_person_held_run_on_a_critical_filesystem_admits_nothing_new_and_stops_on_release() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filled = view.clone();
    let browser: Arc<crate::sync::Mutex<Option<crate::governor::GovernedBrowser>>> = Arc::default();
    let contribution = person_hold_ops(Arc::clone(&browser));

    let (while_held_status, admitted_while_critical, stopped_after_release) = attached_on(
        &engine_with(Product::Collie, Some(contribution)).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "held-storage" }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.person_hold",
                json!({ "run_id": "held-storage", "action": "take" }),
            )
            .await;
            filled.set_free(disk, MB / 2);
            samples().await;
            let while_held_status = call(&mut client, 3, "run.list", json!({})).await;
            let admitted_while_critical = call(
                &mut client,
                4,
                "test.person_hold",
                json!({ "run_id": "held-storage", "action": "try_admit" }),
            )
            .await;
            call(
                &mut client,
                5,
                "test.person_hold",
                json!({ "run_id": "held-storage", "action": "release" }),
            )
            .await;
            let stopped_after_release = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "held-storage" }),
            )
            .await;
            (
                while_held_status,
                admitted_while_critical,
                stopped_after_release,
            )
        },
    );

    drop(browser.lock().take());
    let folder = run_folder(&env, "held-storage").display().to_string();
    let held_row = while_held_status["result"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == json!("held-storage"))
        .unwrap_or_else(|| panic!("missing held-storage in run.list: {while_held_status}"));
    assert_eq!(
        held_row["lifecycle"],
        json!("running"),
        "{while_held_status}"
    );
    assert_eq!(
        (
            &admitted_while_critical["result"]["admitted"],
            &admitted_while_critical["result"]["stopping"],
        ),
        (&json!(false), &json!(true)),
        "{admitted_while_critical}"
    );
    assert_eq!(
        (
            &stopped_after_release["result"]["lifecycle"],
            &stopped_after_release["result"]["completeness"],
            &stopped_after_release["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "resources", "resource": "storage", "folder": folder }),
        ),
        "{stopped_after_release}"
    );
}

/// `watch_essential_folder` on an already-critical folder while `held_by_person`
/// is `true` blocks new admissions and requests a safe-point stop whose
/// handback waiter stops the Run immediately on release without waiting for a
/// periodic sample (ADR 0122; F-06).
#[test]
fn watch_essential_folder_critical_while_person_held_stops_immediately_on_release() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let extra_folder = env.home().join("essential-critical");
    std::fs::create_dir_all(&extra_folder).unwrap();
    let view = DiskView::default();
    let _home_disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let _extra_disk = view.mount(&extra_folder, 100 * MB, MB / 2);
    let browser: Arc<crate::sync::Mutex<Option<crate::governor::GovernedBrowser>>> = Arc::default();
    let contribution = person_hold_ops(Arc::clone(&browser));
    let extra_str = extra_folder.display().to_string();

    let (watched, while_held_status, admitted_while_critical, stopped_after_release) = attached_on(
        &engine_with(Product::Collie, Some(contribution)).with_governor(view.system()),
        &env,
        |mut client| {
            let extra_str = extra_str.clone();
            async move {
                opened(&mut client).await;
                call(
                    &mut client,
                    1,
                    "run.start",
                    json!({ "run_id": "held-essential" }),
                )
                .await;
                call(
                    &mut client,
                    2,
                    "test.person_hold",
                    json!({ "run_id": "held-essential", "action": "take" }),
                )
                .await;
                let watched = call(
                    &mut client,
                    3,
                    "test.person_hold",
                    json!({
                        "run_id": "held-essential",
                        "action": "watch_essential",
                        "folder": extra_str,
                    }),
                )
                .await;
                let while_held_status = call(&mut client, 4, "run.list", json!({})).await;
                let admitted_while_critical = call(
                    &mut client,
                    5,
                    "test.person_hold",
                    json!({ "run_id": "held-essential", "action": "try_admit" }),
                )
                .await;
                // Release person hold WITHOUT triggering another periodic storage sample.
                call(
                    &mut client,
                    6,
                    "test.person_hold",
                    json!({ "run_id": "held-essential", "action": "release" }),
                )
                .await;
                let stopped_after_release = call(
                    &mut client,
                    7,
                    "run.finish",
                    json!({ "run_id": "held-essential" }),
                )
                .await;
                (
                    watched,
                    while_held_status,
                    admitted_while_critical,
                    stopped_after_release,
                )
            }
        },
    );

    drop(browser.lock().take());
    assert_eq!(watched["result"]["critical"], json!(true), "{watched}");
    let held_row = while_held_status["result"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == json!("held-essential"))
        .unwrap_or_else(|| panic!("missing held-essential in run.list: {while_held_status}"));
    assert_eq!(
        held_row["lifecycle"],
        json!("running"),
        "{while_held_status}"
    );
    assert_eq!(
        (
            &admitted_while_critical["result"]["admitted"],
            &admitted_while_critical["result"]["stopping"],
        ),
        (&json!(false), &json!(true)),
        "{admitted_while_critical}"
    );
    assert_eq!(
        (
            &stopped_after_release["result"]["lifecycle"],
            &stopped_after_release["result"]["completeness"],
            &stopped_after_release["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "resources", "resource": "storage", "folder": extra_str }),
        ),
        "{stopped_after_release}"
    );
}
