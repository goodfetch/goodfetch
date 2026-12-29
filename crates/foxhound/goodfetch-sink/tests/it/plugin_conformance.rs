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
use goodfetch_sink::{
    DeliveryId, Driver, ENGINE_VERSION, ENV_DESTINATION, ENV_TARGET, FailureKind, PluginSink,
    ProbeOutcome, Sha256Digest, SinkProcessCache, SinkProcessError, SinkProcessLaunch,
    SinkProcessSink, Status, dead_letters, first_party_sink_process, map_sink_process_failure,
};
use goodfetch_test_support::StrictStdout;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::containers::mongodb_sink_binary;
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

fn handle_plugin_request(msg: &Value, state: &Mutex<PluginDestinationState>) -> Option<Value> {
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
            let store = state.lock().unwrap();
            if params.run_epoch < store.highest_epoch {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "guarantee_class": "fenced",
                        "delivered": {},
                        "superseded_run_epoch": store.highest_epoch,
                    }
                })
            } else {
                let delivered = store.watermarks(params.run_epoch);
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "guarantee_class": "fenced",
                        "delivered": delivered,
                    }
                })
            }
        }
        Some("sink.deliver") => handle_plugin_deliver(&id, &msg["params"], state),
        Some("sink.finish") => handle_plugin_finish(&id, &msg["params"], state),
        _ => return None,
    };
    Some(reply)
}

fn handle_plugin_deliver(
    id: &Value,
    raw_params: &Value,
    state: &Mutex<PluginDestinationState>,
) -> Value {
    let params: SinkPluginDeliverParams = serde_json::from_value(raw_params.clone()).unwrap();
    let mut store = state.lock().unwrap();
    if params.run_epoch < store.highest_epoch {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "delivered": false,
                "superseded_run_epoch": store.highest_epoch,
                "rejected": [],
            }
        });
    }
    if params.run_epoch > store.highest_epoch {
        store.highest_epoch = params.run_epoch;
        store.rows.clear();
    }
    let mut rejected = Vec::new();
    let mut accepted = Vec::new();
    for rec in params.records {
        let is_bad = store
            .reject_item
            .as_deref()
            .is_some_and(|bad| rec.value.get("item").and_then(Value::as_str) == Some(bad));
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

fn handle_plugin_finish(
    id: &Value,
    raw_params: &Value,
    state: &Mutex<PluginDestinationState>,
) -> Value {
    let params: SinkPluginFinishParams = serde_json::from_value(raw_params.clone()).unwrap();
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

/// Starts a process-protocol `PluginSink` backed by `state`, speaking the full
/// JSON-RPC stdio wire protocol (`hello`, `sink.probe`, `sink.deliver`,
/// `sink.finish`).
fn start_plugin_sink(
    owner: &TaskOwner,
    clock: Clock,
    state: Arc<Mutex<PluginDestinationState>>,
    mode: WriteMode,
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
            let Some(reply) = handle_plugin_request(&msg, &state) else {
                continue;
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
    PluginSink::from_resolved(SINK, resolved, mode, None, clock).with_write_timeout(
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
    let sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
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

    {
        let store = state.lock().unwrap();
        let expected: Vec<(String, u64)> = (1..=7)
            .map(|n| ("products".to_owned(), n))
            .chain((1..=4).map(|n| ("reviews".to_owned(), n)))
            .collect();
        assert_eq!(store.numbers(), expected);
        assert_eq!(store.finished_epochs, vec![1]);
    }
    owner.stop().await;
}

/// A Plugin acknowledges batches individually and confirms the replacement
/// on finish. A fenced-out driver cannot claim its staged batches.
///
/// Covers: story:6-285, story:6-286
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_counts_only_batches_whose_plugin_confirmed_the_swap() {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let destination = Arc::new(Mutex::new(PluginDestinationState::default()));
    let previous = start_plugin_sink(&owner, clock, Arc::clone(&destination), WriteMode::Replace);
    let next = start_plugin_sink(&owner, clock, Arc::clone(&destination), WriteMode::Replace);
    let earlier = run_file(&[("products", items("before-", 2))]);
    let current = run_file(&[("products", items("after-", 5))]);

    owner
        .blocking(move || {
            let mut stale = driver(previous, 1, &["products"]);
            let mut active = driver(next, 2, &["products"]);
            assert_eq!(stale.deliver(&earlier).unwrap(), Status::Complete);
            assert_eq!(active.deliver(&current).unwrap(), Status::Complete);
            assert_eq!(active.delivered_count(), 0);

            assert_eq!(stale.finish(), Status::Superseded { run_epoch: 2 });
            assert_eq!(stale.delivered_count(), 0);
            assert_eq!(active.finish(), Status::Complete);
            assert_eq!(active.delivered_count(), 5);
            assert_eq!(active.finish(), Status::Complete);
            assert_eq!(active.delivered_count(), 5);
        })
        .await;
    owner.stop().await;
}

/// Covers: story:6-285, story:6-286
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_plugin_excludes_batches_staged_by_an_earlier_copy() {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let destination = Arc::new(Mutex::new(PluginDestinationState::default()));
    let sink = start_plugin_sink(
        &owner,
        Clock::system(),
        Arc::clone(&destination),
        WriteMode::Replace,
    );
    let earlier = run_file(&[("products", items("before-", 2))]);
    let current = run_file(&[("products", items("after-", 5))]);

    let published = owner
        .blocking(move || {
            let mut first = driver(sink, 1, &["products"]);
            assert_eq!(first.deliver(&earlier).unwrap(), Status::Complete);
            let mut next = driver(first.into_sink(), 2, &["products"]);
            assert_eq!(next.deliver(&current).unwrap(), Status::Complete);
            assert_eq!(next.finish(), Status::Complete);
            next.delivered_count()
        })
        .await;
    owner.stop().await;
    let store = destination.lock().unwrap();
    assert_eq!(store.finished_epochs, vec![2]);
    assert_eq!(store.rows.len(), 5);
    assert_eq!(published, 5);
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
    let first_sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
    let second_sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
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

    {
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
    }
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
    let zombie_sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
    let current_sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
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

    {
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
    }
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
    let sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
    let records = run_file(&[("products", items("p", 3))]);

    let (status, dead) = owner
        .blocking(move || {
            let mut delivering = driver(sink, 1, &["products"]).with_batch_records(1);
            let status = delivering.deliver(&records).unwrap();
            dead_letters::ensure_table(&records).unwrap();
            let masks = goodfetch_engine::mask::Masks::new();
            for entry in &delivering.drain_side_effects().dead_letters {
                dead_letters::record(&records, entry, &masks).unwrap();
            }
            let dead = dead_letters::list(&records, SINK).unwrap();
            (status, dead)
        })
        .await;

    assert_eq!(status, Status::CompleteWithRejections);
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0].number, 2);

    {
        let store = state.lock().unwrap();
        assert_eq!(
            store.numbers(),
            vec![("products".to_owned(), 1), ("products".to_owned(), 3)]
        );
    }
    owner.stop().await;
}

/// First-party `goodfetch-plugin-sink-mongodb` writes strictly JSON-RPC frames
/// on stdout and routes all `tracing` logs (including `RUST_LOG=trace`) to
/// stderr; [`StrictStdout`] fails on any stray byte, and missing cookie refuses
/// startup with zero bytes on stdout (ADRs 0026 and 0033; issue 1176).
#[test]
fn mongodb_sink_process_strict_stdout_and_cookie_refusal() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let binary = mongodb_sink_binary();

    // 1. Without GOODFETCH_PLUGIN_COOKIE, process refuses startup with 0 stdout bytes.
    let no_cookie = Command::new(&binary)
        .env_clear()
        .env("RUST_LOG", "trace")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!no_cookie.status.success(), "must refuse missing cookie");
    assert!(
        no_cookie.stdout.is_empty(),
        "must write nothing to stdout on cookie refusal, got: {:?}",
        String::from_utf8_lossy(&no_cookie.stdout)
    );

    // 2. With cookie + trace logging, every stdout line must pass StrictStdout.
    let mut child = Command::new(&binary)
        .env_clear()
        .env("GOODFETCH_PLUGIN_COOKIE", "goodfetch-plugin-protocol")
        .env("RUST_LOG", "trace")
        .env(ENV_DESTINATION, "")
        .env(ENV_TARGET, "records")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let messages = [
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol": { "min": "0.1", "max": "0.1" },
                    "product": "foxhound",
                    "network_level": "direct",
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "$/ping",
                "params": {}
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "$/cancel",
                "params": { "call_id": 7, "deadline": true }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "sink.probe",
                "params": {
                    "run_id": "run-1",
                    "run_epoch": 1,
                    "write_mode": "append",
                }
            }),
        ];
        for msg in &messages {
            writeln!(stdin, "{}", serde_json::to_string(msg).unwrap()).unwrap();
        }
    }

    let mut strict = StrictStdout::new(child.stdout.take().unwrap(), child.stderr.take().unwrap())
        .within(Duration::from_secs(10));
    let hello = strict.try_next().unwrap().expect("hello reply");
    assert_eq!(hello["id"], json!(0));
    assert_eq!(
        hello["result"]["name"],
        json!("goodfetch-plugin-sink-mongodb")
    );
    assert_eq!(hello["result"]["version"], json!(ENGINE_VERSION));
    assert_eq!(hello["result"]["network_level"], json!("direct"));

    let ping = strict.try_next().unwrap().expect("ping reply");
    assert_eq!(ping["id"], json!(1));
    assert_eq!(ping["result"], json!({}));

    // Empty URI probe returns structured permanent failure without leaking anything to stdout.
    let probe_err = strict.try_next().unwrap().expect("probe error reply");
    assert_eq!(probe_err["id"], json!(2));
    assert_eq!(
        probe_err["error"]["data"]["sink_failure_kind"],
        json!("permanent")
    );
    assert!(
        strict.try_next().unwrap().is_none(),
        "clean EOF after stdin closes"
    );
    let status = child.wait().unwrap();
    assert!(status.success(), "clean exit on stdin EOF: {status}");
}

/// First-party Sink processes are cached by SHA-256 digest at the engine's
/// version, and any digest mismatch (on install, resolve, or tampered on-disk
/// binary before spawn) refuses launch (ADR 0026; issue 1176).
#[test]
fn sink_process_cached_by_digest_and_refuses_mismatch() {
    use goodfetch_protocol::foxhound::sink::SinkType;
    use goodfetch_protocol::settings::SettingsLayer;

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let binary = mongodb_sink_binary();
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let real_digest = Sha256Digest::of_file(&binary).unwrap();
        let bogus_digest = Sha256Digest::of_bytes(b"wrong-digest-bytes");

        let cache_dir = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(cache_dir.path());

        // Wrong version is refused.
        let bad_ver = cache
            .install_from_path(spec, "0.0.0-wrong", Some(&real_digest), &binary)
            .unwrap_err();
        assert!(matches!(bad_ver, SinkProcessError::VersionMismatch { .. }));

        // Wrong digest pin is refused.
        let bad_pin = cache
            .install_from_path(spec, ENGINE_VERSION, Some(&bogus_digest), &binary)
            .unwrap_err();
        assert!(matches!(bad_pin, SinkProcessError::DigestMismatch { .. }));

        // Matching digest caches and verifies cleanly.
        let cached = cache
            .install_from_path(spec, ENGINE_VERSION, Some(&real_digest), &binary)
            .unwrap();
        assert_eq!(cached.version(), ENGINE_VERSION);
        assert_eq!(cached.digest(), &real_digest);

        // Tampering with the cached executable on disk refuses both resolve and SinkProcessSink::start_async.
        std::fs::write(cached.path(), b"corrupted-executable").unwrap();
        let tampered_resolve = cache
            .resolve_verified(spec, ENGINE_VERSION, &real_digest)
            .unwrap_err();
        assert!(matches!(
            tampered_resolve,
            SinkProcessError::DigestMismatch { .. }
        ));

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let tampered_launch = SinkProcessSink::start_async(
            &owner,
            SinkProcessLaunch {
                name: "mongo_tampered".to_owned(),
                binary: cached,
                destination: SecretString::from("mongodb://127.0.0.1:27017/goodfetch".to_owned()),
                target: "records".to_owned(),
                database: None,
                mode: WriteMode::Append,
                key: None,
                clock: Clock::system(),
                write_timeout: Duration::from_secs(10),
                layer: SettingsLayer::Run,
                masks: goodfetch_engine::mask::Masks::new(),
                accounts: None,
                lease: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            tampered_launch,
            SinkProcessError::DigestMismatch { .. }
        ));

        // Also prove Unrecognized failure kind maps to FailureKind::Unrecognized (ADR 0127).
        let unrecognized_call = goodfetch_engine::CallError::new(
            &goodfetch_protocol::foxhound::sink::SINK_HANDLER_FAILED,
            "MongoDB sink failed (unrecognized)",
            &json!({
                "sink_failure_kind": "unrecognized",
                "reason": "server error code 999999",
            }),
        );
        let mapped = map_sink_process_failure(
            "mongo_tampered",
            goodfetch_sink::PluginSinkError::Call(unrecognized_call),
        );
        assert_eq!(mapped.kind(), FailureKind::Unrecognized);

        owner.stop().await;
    });
}

#[cfg(target_os = "linux")]
async fn kill_and_wait_supervisor_exit(sink: &SinkProcessSink, pid: u32) {
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "SIGKILL pid {pid}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while sink.pid() == Some(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "supervisor did not observe exit of pid {pid}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(target_os = "linux")]
async fn probe_expect_err(sink: &SinkProcessSink, run_id: &str) -> goodfetch_sink::PluginSinkError {
    use goodfetch_sink::RunCopy;

    let run = RunCopy {
        run_id: run_id.into(),
        run_epoch: 1,
    };
    sink.probe_async(&run).await.unwrap_err()
}

/// A live first-party Sink process (`goodfetch-plugin-sink-mongodb`) recovers
/// automatically after a sudden crash (re-verifying SHA-256 and spawning a fresh
/// generation that serves subsequent calls), and refuses restart with
/// `PLUGIN_NOT_ALLOWED` if the cached executable is tampered on disk between
/// generations (ADRs 0026 and 0033; issue 1176).
#[cfg(target_os = "linux")]
#[test]
fn sink_process_restarts_after_crash_and_refuses_tampered_restart() {
    use goodfetch_protocol::foxhound::sink::SinkType;
    use goodfetch_protocol::plugin::approvals::PLUGIN_NOT_ALLOWED;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_sink::{Primitives as _, RunCopy, map_sink_process_failure};

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let binary = mongodb_sink_binary();
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let real_digest = Sha256Digest::of_file(&binary).unwrap();

        let cache_dir = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(cache_dir.path());
        let cached = cache
            .install_from_path(spec, ENGINE_VERSION, Some(&real_digest), &binary)
            .unwrap();

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let mut sink = SinkProcessSink::start_async(
            &owner,
            SinkProcessLaunch {
                name: "mongo_restart".to_owned(),
                binary: cached.clone(),
                // Empty destination yields a deterministic JSON-RPC `permanent` error
                // after `hello` + `sink.probe`, proving live protocol round-trip without
                // requiring a container.
                destination: SecretString::from(String::new()),
                target: "records".to_owned(),
                database: None,
                mode: WriteMode::Append,
                key: None,
                clock: Clock::system(),
                write_timeout: Duration::from_secs(10),
                layer: SettingsLayer::Run,
                masks: goodfetch_engine::mask::Masks::new(),
                accounts: None,
                lease: None,
            },
        )
        .await
        .unwrap();

        let work_dir = sink.work_dir().to_path_buf();
        let pid1 = sink.pid().expect("gen 1 running pid");

        // 1. Generation 1 completes `hello` and serves `sink.probe` (direct `Primitives::probe`
        //    returns `Failure` directly, while `probe_async` preserves typed `PluginSinkError`).
        let (sink, direct_failure1) = owner
            .blocking(move || {
                let failure = sink
                    .probe(&RunCopy {
                        run_id: "restart-gen1-primitives".into(),
                        run_epoch: 1,
                    })
                    .unwrap_err();
                (sink, failure)
            })
            .await;
        assert_eq!(direct_failure1.kind(), FailureKind::Permanent);
        let err1 = probe_expect_err(&sink, "restart-gen1").await;
        assert_eq!(
            map_sink_process_failure("mongo_restart", err1).kind(),
            FailureKind::Permanent
        );

        // 2. Kill generation 1 suddenly (`SIGKILL`) and wait for supervisor exit.
        kill_and_wait_supervisor_exit(&sink, pid1).await;
        assert!(
            work_dir.exists(),
            "work_dir must stay alive across restart generations"
        );

        // 3. Subsequent call queues through backoff, restarts gen 2 with fresh
        //    SHA-256 verification, and serves `sink.probe` cleanly.
        let err2 = probe_expect_err(&sink, "restart-gen2").await;
        let call_err2 = err2.call_error().expect("gen 2 structured CallError");
        assert_ne!(
            call_err2.code(),
            goodfetch_protocol::foxhound::sink::SINK_UNAVAILABLE.name,
            "gen 2 must restart and answer rather than returning sink_unavailable"
        );
        assert_eq!(
            map_sink_process_failure("mongo_restart", err2).kind(),
            FailureKind::Permanent
        );
        let pid2 = sink.pid().expect("gen 2 running pid");
        assert_ne!(pid1, pid2, "restart must spawn a new OS process");

        // 4. Replace the cached binary on disk (unlink + write avoids Linux ETXTBSY
        //    on a running ELF), crash gen 2, and prove gen 3 is refused with
        //    `PLUGIN_NOT_ALLOWED`.
        std::fs::remove_file(cached.path()).unwrap();
        std::fs::write(cached.path(), b"tampered-before-gen3").unwrap();
        kill_and_wait_supervisor_exit(&sink, pid2).await;

        let err3 = probe_expect_err(&sink, "restart-gen3").await;
        let call_err3 = err3.call_error().expect("tampered restart CallError");
        assert_eq!(
            call_err3.code(),
            PLUGIN_NOT_ALLOWED.name,
            "tampered restart must fail closed with PLUGIN_NOT_ALLOWED, got: {call_err3}"
        );
        assert_eq!(
            map_sink_process_failure("mongo_restart", err3).kind(),
            FailureKind::Permanent
        );

        drop(sink);
        owner.stop().await;
        assert!(
            !work_dir.exists(),
            "work_dir must be removed on final SinkProcessSink shutdown"
        );
    });
}

/// Probe-time supersession returned by a Sink Plugin (`superseded_run_epoch`)
/// stops [`Driver`] cleanly across `probe`, `deliver`, `retry_dead_letters`,
/// and `backfill` with zero writes and zero failure Notifications (ADR 0026;
/// #5162).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sink_probe_supersession_stops_driver_cleanly() {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let clock = Clock::system();
    let state = Arc::new(Mutex::new(PluginDestinationState {
        highest_epoch: 2,
        ..PluginDestinationState::default()
    }));
    let sink = start_plugin_sink(&owner, clock, Arc::clone(&state), WriteMode::Append);
    let records = run_file(&[("items", items("k-", 3))]);

    let (probe_out, deliver_out, retry_out, backfill_out, side_effects) = owner
        .blocking(move || {
            let mut d = driver(sink, 1, &["items"]);
            let probe_out = d.probe().unwrap();
            let deliver_out = d.deliver(&records).unwrap();
            let dl = dead_letters::DeadLetter {
                sink: SINK.to_owned(),
                delivery_id: DeliveryId::new("run-1", SINK, "items", 1),
                run: copy(1),
                dataset: "items".to_owned(),
                number: 1,
                committed_at: "2026-12-28T00:00:00Z".to_owned(),
                value: json!({ "item": "k-1" }),
                reason: "prior rejection".to_owned(),
                attempts: 1,
            };
            let retry_out = d.retry_dead_letters(&records, &[dl]).unwrap();
            let backfill_out = d.backfill(&records).unwrap();
            let side_effects = d.drain_side_effects();
            (
                probe_out,
                deliver_out,
                retry_out,
                backfill_out,
                side_effects,
            )
        })
        .await;

    assert_eq!(probe_out, ProbeOutcome::Superseded { run_epoch: 2 });
    assert_eq!(deliver_out, Status::Superseded { run_epoch: 2 });
    assert_eq!(retry_out.delivered, []);
    assert_eq!(retry_out.still_rejected, []);
    assert_eq!(retry_out.status, Status::Superseded { run_epoch: 2 });
    assert_eq!(backfill_out, Status::Superseded { run_epoch: 2 });
    assert_eq!(side_effects.notifications, []);
    assert_eq!(side_effects.dead_letters, []);
    assert!(state.lock().unwrap().rows.is_empty());

    owner.stop().await;
}
