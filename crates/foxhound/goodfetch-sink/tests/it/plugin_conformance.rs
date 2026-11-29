//! Area 6's ADR 0026 Sink conformance suite running against a process Sink
//! Plugin through `Driver<PluginSink>` (`PluginInstance` + JSON-RPC stdio
//! framing + `RunKindPlugin::Process`; spec #597, issue 1129):
//! - Ordered multi-Dataset delivery with delivery IDs, run epochs and `sink.finish`;
//! - Mid-delivery kills (before and after write landed) with retry and resume
//!   across run epochs without lost or duplicated Records;
//! - Zombie copy suppression (`Status::Superseded`) preserving current epoch rows;
//! - Destination rejections routed into `sink_dead_letters`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run on a Tokio runtime to drive PluginInstance I/O"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test destination store uses std::sync::Mutex for short synchronous critical sections"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::plugin_gate::PluginFetch;
use goodfetch_engine::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
use goodfetch_engine::plugin_kinds::run_plugins::RunKindPlugin;
use goodfetch_engine::settings::{Layers, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginFinishParams, SinkPluginProbeParams,
    WriteMode,
};
use goodfetch_protocol::plugin::PluginManifest;
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_sink::{Driver, PluginSink, Status, dead_letters};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::faults::{Fault, Faulty};
use crate::run_files::{commit, copy, items, run_file};

const SINK: &str = "warehouse";

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredRow {
    delivery_id: String,
    dataset: String,
    number: u64,
    run_epoch: u64,
    value: Value,
}

#[derive(Default)]
struct PluginDestinationState {
    highest_epoch: u64,
    /// `(dataset, number)` -> row, deduplicated by `(dataset, number)` and
    /// fenced by `run_epoch` (mirroring ADR 0026's fenced destination contract).
    rows: BTreeMap<(String, u64), StoredRow>,
    finished_epochs: Vec<u64>,
    reject_item: Option<String>,
}

impl PluginDestinationState {
    fn watermarks(&self, run_epoch: u64) -> BTreeMap<String, u64> {
        let mut marks = BTreeMap::new();
        for row in self.rows.values() {
            if row.run_epoch == run_epoch {
                let entry = marks.entry(row.dataset.clone()).or_insert(0);
                if row.number > *entry {
                    *entry = row.number;
                }
            }
        }
        marks
    }

    fn numbers(&self) -> Vec<(String, u64)> {
        self.rows.keys().cloned().collect()
    }
}

fn sink_manifest() -> PluginManifest {
    PluginManifest::read(
        json!({
            "manifest_version": "0.1",
            "name": SINK,
            "version": "1.0.0",
            "kinds": ["sink"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap()
}

/// Starts a process-protocol `PluginSink` backed by `state`, speaking the full
/// JSON-RPC stdio wire protocol (`hello`, `sink.probe`, `sink.deliver`,
/// `sink.finish`).
fn start_plugin_sink(
    owner: &TaskOwner,
    clock: Clock,
    state: Arc<Mutex<PluginDestinationState>>,
) -> PluginSink {
    let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let fetch =
        Arc::new(PluginFetch::of(&settings, SINK, clock, owner.blocking_threads()).unwrap());
    let (instance, mut peer) = PluginInstance::start_in_memory(
        owner,
        InMemoryPlugin {
            manifest: sink_manifest(),
            product: Product::Foxhound,
            fetch,
            clock,
            spend: None,
        },
        Scope::Task(None),
    );
    owner.spawn(async move {
        let mut lines = BufReader::new(peer.from_engine).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = msg["id"].clone();
            let reply = match msg["method"].as_str() {
                Some("hello") => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocol_version": "0.1",
                        "name": SINK,
                        "version": "1.0.0",
                        "kinds": [{ "kind": "sink", "capabilities": ["deliver"] }],
                        "network_level": "none",
                    }
                }),
                Some("sink.probe") => {
                    let params: SinkPluginProbeParams =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    let delivered = state.lock().unwrap().watermarks(params.run_epoch);
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "guarantee_class": "fenced",
                            "delivered": delivered,
                        }
                    })
                }
                Some("sink.deliver") => {
                    let params: SinkPluginDeliverParams =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    let mut store = state.lock().unwrap();
                    if params.run_epoch < store.highest_epoch {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "delivered": false,
                                "superseded_run_epoch": store.highest_epoch,
                                "rejected": [],
                            }
                        })
                    } else {
                        if params.run_epoch > store.highest_epoch {
                            store.highest_epoch = params.run_epoch;
                            store.rows.clear();
                        }
                        let mut rejected = Vec::new();
                        let mut accepted = Vec::new();
                        for rec in params.records {
                            let is_bad = store.reject_item.as_deref().is_some_and(|bad| {
                                rec.value.get("item").and_then(Value::as_str) == Some(bad)
                            });
                            if is_bad {
                                rejected.push(json!({
                                    "delivery_id": rec.delivery_id,
                                    "number": rec.number,
                                    "reason": "destination rejected record",
                                }));
                            } else {
                                accepted.push(rec);
                            }
                        }
                        if rejected.is_empty() {
                            for rec in accepted {
                                store
                                    .rows
                                    .entry((params.dataset.clone(), rec.number))
                                    .or_insert(StoredRow {
                                        delivery_id: rec.delivery_id,
                                        dataset: params.dataset.clone(),
                                        number: rec.number,
                                        run_epoch: params.run_epoch,
                                        value: rec.value,
                                    });
                            }
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "delivered": true,
                                    "rejected": [],
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "delivered": false,
                                    "rejected": rejected,
                                }
                            })
                        }
                    }
                }
                Some("sink.finish") => {
                    let params: SinkPluginFinishParams =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    let mut store = state.lock().unwrap();
                    if params.run_epoch < store.highest_epoch {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "delivered": false,
                                "superseded_run_epoch": store.highest_epoch,
                            }
                        })
                    } else {
                        store.finished_epochs.push(params.run_epoch);
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "delivered": true }
                        })
                    }
                }
                _ => continue,
            };
            let mut line = serde_json::to_string(&reply).unwrap();
            line.push('\n');
            if peer.to_engine.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let resolved = RunKindPlugin::Process {
        instance,
        confinement: PluginConfinement::Full,
    };
    PluginSink::from_resolved(SINK, resolved, WriteMode::Append, None, clock).with_write_timeout(
        Duration::from_secs(30),
        goodfetch_protocol::settings::SettingsLayer::Run,
    )
}

fn driver<S: goodfetch_sink::Primitives>(sink: S, run_epoch: u64, datasets: &[&str]) -> Driver<S> {
    Driver::new(
        SINK,
        sink,
        copy(run_epoch),
        datasets.iter().map(|&dataset| dataset.to_owned()).collect(),
    )
    .with_batch_records(3)
}

/// Ordered multi-Dataset delivery through `Driver<PluginSink>` lands every
/// Record once in commit order and completes `sink.finish`.
///
/// Covers: story:6-285, story:7-212
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sink_conformance_ordered_multi_dataset_and_finish() {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let state = Arc::new(Mutex::new(PluginDestinationState::default()));
    let sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let records = run_file(&[("products", items("p", 7)), ("reviews", items("r", 4))]);

    let (deliver_status, class, finish_status) = owner
        .blocking(move || {
            let mut delivering = driver(sink, 1, &["products", "reviews"]);
            let d = delivering.deliver(&records).unwrap();
            let c = delivering.class();
            let f = delivering.finish();
            (d, c, f)
        })
        .await;

    assert_eq!(deliver_status, Status::Complete);
    assert_eq!(class, Some(GuaranteeClass::Fenced));
    assert_eq!(finish_status, Status::Complete);

    let store = state.lock().unwrap();
    let expected: Vec<(String, u64)> = (1..=7)
        .map(|n| ("products".to_owned(), n))
        .chain((1..=4).map(|n| ("reviews".to_owned(), n)))
        .collect();
    assert_eq!(store.numbers(), expected);
    assert_eq!(store.finished_epochs, vec![1]);
    drop(store);
    owner.stop().await;
}

/// Mid-delivery kills (before or after the write landed) followed by restart
/// or resume on the next run epoch deliver every Record once with zero loss or
/// duplication.
///
/// Covers: story:6-285, story:7-212
#[rstest]
#[case::before_write_landed(false, 1)]
#[case::after_write_landed(true, 1)]
#[case::before_write_landed_then_resumed(false, 2)]
#[case::after_write_landed_then_resumed(true, 2)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sink_conformance_kill_retry_and_resume_across_epochs(
    #[case] landed: bool,
    #[case] restart_epoch: u64,
) {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let state = Arc::new(Mutex::new(PluginDestinationState::default()));
    let first_sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let second_sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let records = run_file(&[("products", items("p", 8)), ("reviews", items("r", 5))]);

    let (killed_status, resumed_status) = owner
        .blocking(move || {
            let mut killed = driver(
                Faulty::new(first_sink, Fault::Killed { write: 3, landed }),
                1,
                &["products", "reviews"],
            );
            let k = killed.deliver(&records).unwrap();
            drop(killed);

            let mut restarted = driver(second_sink, restart_epoch, &["products", "reviews"]);
            let r = restarted.deliver(&records).unwrap();
            (k, r)
        })
        .await;

    assert!(
        matches!(killed_status, Status::Behind { .. }),
        "{killed_status:?}"
    );
    assert_eq!(resumed_status, Status::Complete);

    let store = state.lock().unwrap();
    let expected: Vec<(String, u64)> = (1..=8)
        .map(|n| ("products".to_owned(), n))
        .chain((1..=5).map(|n| ("reviews".to_owned(), n)))
        .collect();
    assert_eq!(store.numbers(), expected);
    assert!(
        store
            .rows
            .values()
            .all(|row| row.run_epoch == restart_epoch),
        "{:?}",
        store.rows
    );
    drop(store);
    owner.stop().await;
}

/// A zombie copy at an older run epoch is suppressed with `Status::Superseded`
/// and never overwrites the current epoch's Records.
///
/// Covers: story:6-285, story:7-212
#[rstest]
#[case::fewer_than_current(4)]
#[case::more_than_current(8)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sink_conformance_zombie_suppression(#[case] zombie_count: u32) {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let state = Arc::new(Mutex::new(PluginDestinationState::default()));
    let zombie_sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let current_sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let zombie_records = run_file(&[("products", items("zombie-", zombie_count))]);
    let current_records = run_file(&[("products", items("current-", 6))]);

    let (z1, c1, z2) = owner
        .blocking(move || {
            let mut zombie = driver(zombie_sink, 1, &["products"]);
            let mut current = driver(current_sink, 2, &["products"]);
            let z1 = zombie.deliver(&zombie_records).unwrap();
            let c1 = current.deliver(&current_records).unwrap();
            commit(
                &zombie_records,
                "products",
                i64::from(zombie_count) + 1,
                &items("zombie-later-", 3),
            );
            let z2 = zombie.deliver(&zombie_records).unwrap();
            (z1, c1, z2)
        })
        .await;

    assert_eq!(z1, Status::Complete);
    assert_eq!(c1, Status::Complete);
    assert_eq!(z2, Status::Superseded { run_epoch: 2 });

    let store = state.lock().unwrap();
    let actual: Vec<(u64, u64, Value)> = store
        .rows
        .values()
        .map(|row| (row.number, row.run_epoch, row.value.clone()))
        .collect();
    let expected: Vec<(u64, u64, Value)> = (1..=6)
        .map(|n| (n, 2, json!({ "item": format!("current-{n}") })))
        .collect();
    assert_eq!(actual, expected);
    drop(store);
    owner.stop().await;
}

/// Destination-rejected Records from `sink.deliver` are routed into
/// `sink_dead_letters` while remaining Records land cleanly.
///
/// Covers: story:6-285, story:7-212
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sink_conformance_rejections_land_in_dead_letters() {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let state = Arc::new(Mutex::new(PluginDestinationState {
        reject_item: Some("p2".to_owned()),
        ..Default::default()
    }));
    let sink = start_plugin_sink(&owner, clock, Arc::clone(&state));
    let records = run_file(&[("products", items("p", 3))]);

    let (status, dead) = owner
        .blocking(move || {
            let mut delivering = driver(sink, 1, &["products"]).with_batch_records(1);
            let status = delivering.deliver(&records).unwrap();
            let dead = dead_letters::list(&records, SINK).unwrap();
            (status, dead)
        })
        .await;

    assert_eq!(status, Status::CompleteWithRejections);
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0].number, 2);

    let store = state.lock().unwrap();
    assert_eq!(
        store.numbers(),
        vec![("products".to_owned(), 1), ("products".to_owned(), 3)]
    );
    drop(store);
    owner.stop().await;
}
