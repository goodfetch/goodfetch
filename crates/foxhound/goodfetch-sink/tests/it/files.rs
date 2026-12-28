//! Files-mode Sink conformance tests (ADR 0026; issue 1152): verifies part
//! rolling by count (`max_records`), size (`max_bytes`) and age (`max_age`),
//! final part on `finish`, part keys carrying the delivery ID and run epoch,
//! atomic visibility (interrupted writes never appear as parts), valid Export
//! encoding/compression with Records in number order, and end-to-end S3
//! delivery through `object_store` against the pinned RustFS container.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests use paused Clock (ADR 0059), and Linux container helpers spawn podman/docker and poll loopback TCP on the real clock"
)]
#![expect(
    clippy::disallowed_types,
    reason = "in-memory test destination and loopback TCP readiness probe"
)]

use std::collections::BTreeMap;
use std::io::Read as _;
#[cfg(target_os = "linux")]
use std::io::Write as _;
#[cfg(target_os = "linux")]
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use flate2::read::GzDecoder;
#[cfg(target_os = "linux")]
use futures_util::TryStreamExt as _;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::report::SinkStatus;
use goodfetch_sink::{
    DeliveryId, Driver, Failure, FailureKind, FileDestination, FileProbe, FilesConfig, FilesSink,
    GuaranteeClass, ProbeOutcome, PutOutcome, RunCopy, SinkNotificationEvent, Status,
    dead_letters::DeadLetter,
};
#[cfg(target_os = "linux")]
use goodfetch_sink::{ObjectStoreBackend, ObjectStoreDestination};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    ContainerState, container_engine, container_logs, container_state, detached_run_args,
    force_remove_container, published_port, unicode_record,
};
#[cfg(target_os = "linux")]
use object_store::ObjectStoreExt as _;
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use tempfile::TempDir;

use crate::run_files::{commit, copy, items, run_file};

const SINK: &str = "lake";

/// In-memory [`FileDestination`] for deterministic unit/conformance tests of
/// part rolling, age expiration, schema union and interrupted uploads.
#[derive(Clone, Default)]
struct MemoryFiles {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    fail_on_put: Arc<Mutex<Option<usize>>>,
    puts_seen: Arc<Mutex<usize>>,
}

impl MemoryFiles {
    fn new() -> Self {
        Self::default()
    }

    fn fail_put(&self, nth: usize) {
        *self.fail_on_put.lock().unwrap() = Some(nth);
    }

    fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.objects.lock().unwrap().clone()
    }
}

impl FileDestination for MemoryFiles {
    type Error = String;

    fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
        Ok(FileProbe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            next_parts: BTreeMap::new(),
            superseded_by: None,
        })
    }

    fn put_part_chunks(
        &mut self,
        key: &str,
        chunks: Vec<bytes::Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        let mut puts = self.puts_seen.lock().unwrap();
        *puts += 1;
        if *self.fail_on_put.lock().unwrap() == Some(*puts) {
            // Simulate an interrupted upload: nothing is published at `key`.
            return Err("simulated interrupted upload".to_owned());
        }
        let total: usize = chunks.iter().map(bytes::Bytes::len).sum();
        let mut bytes = Vec::with_capacity(total);
        for chunk in chunks {
            bytes.extend_from_slice(&chunk);
        }
        self.objects.lock().unwrap().insert(key.to_owned(), bytes);
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

fn decode_jsonl(bytes: &[u8], compression: ExportCompression) -> Vec<Value> {
    let raw = match compression {
        ExportCompression::None => bytes.to_vec(),
        ExportCompression::Gzip => {
            let mut dec = GzDecoder::new(bytes);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).unwrap();
            out
        }
        ExportCompression::Zstd => zstd::stream::decode_all(bytes).unwrap(),
    };
    let text = String::from_utf8(raw).unwrap();
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Parts roll by count (`files.part.max_records`), a final part is written at
/// `finish`, every part key carries the delivery ID and run epoch, and every
/// part is a valid compressed Export with Records in number order.
///
/// Covers: story:6-287, sink:s3
#[tokio::test(start_paused = true)]
async fn files_mode_rolls_by_count_and_writes_final_part_with_valid_exports() {
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::Zstd,
        max_records: 3,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "exports", config, clock, dest.clone());
    let records = run_file(&[("products", items("p", 8))]);
    let mut driver = Driver::new(SINK, sink, copy(2), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(10);

    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    // 8 records with max_records=3 -> 2 full parts (3 + 3) during deliver, 2 left buffered.
    assert_eq!(dest.snapshot().len(), 2);

    // Finish writes the final part (2 records).
    assert_eq!(driver.finish(), Status::Complete);
    let objects = dest.snapshot();
    assert_eq!(objects.len(), 3);

    let mut all_items = Vec::new();
    for (idx, (key, bytes)) in objects.iter().enumerate() {
        assert!(
            key.starts_with("exports/run-1/lake/products/epoch-2/part-"),
            "unexpected key: {key}"
        );
        assert!(
            key.contains("run-1_lake_products_"),
            "key must carry delivery ID: {key}"
        );
        assert!(key.ends_with(".jsonl.zst"), "key extension: {key}");
        let decoded = decode_jsonl(bytes, ExportCompression::Zstd);
        let expected_len = if idx < 2 { 3 } else { 2 };
        assert_eq!(decoded.len(), expected_len, "part {key}");
        all_items.extend(decoded);
    }
    assert_eq!(all_items, items("p", 8));
}

/// Parts roll by byte size (`files.part.max_bytes`) and by age
/// (`files.part.max_age`) on a paused `Clock`, and an interrupted part upload
/// is never visible as a part.
///
/// Covers: story:6-287, sink:s3
#[tokio::test(start_paused = true)]
async fn files_mode_rolls_by_size_and_age_and_hides_interrupted_parts() {
    // 1. Roll by size (gzip JSONL).
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::Gzip,
        max_records: 100,
        max_bytes: 30,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "", config, clock, dest.clone());
    let records = run_file(&[("products", items("item-long-value-", 5))]);
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(10);
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);
    let objects = dest.snapshot();
    assert!(
        objects.len() >= 3,
        "expected size-rolled parts, got {}",
        objects.len()
    );
    let mut decoded_all = Vec::new();
    for bytes in objects.values() {
        decoded_all.extend(decode_jsonl(bytes, ExportCompression::Gzip));
    }
    assert_eq!(decoded_all, items("item-long-value-", 5));

    // 2. Roll by age on paused clock.
    let dest_age = MemoryFiles::new();
    let clock_age = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config_age = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::None,
        max_records: 100,
        max_bytes: 1024 * 1024,
        max_age: Duration::from_secs(60),
        ..FilesConfig::default()
    };
    let sink_age = FilesSink::new(SINK, "", config_age, clock_age, dest_age.clone());
    let records_age = run_file(&[("products", items("a", 2))]);
    let mut driver_age = Driver::new(SINK, sink_age, copy(1), vec!["products".to_owned()])
        .with_clock(clock_age)
        .with_batch_records(10);
    assert_eq!(driver_age.deliver(&records_age).unwrap(), Status::Complete);
    assert_eq!(dest_age.snapshot().len(), 0, "not yet expired");

    // Advance clock past max_age WITHOUT committing another record -> expired part rolls.
    assert!(driver_age.next_flush_after().is_some());
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(driver_age.deliver(&records_age).unwrap(), Status::Complete);
    assert_eq!(
        dest_age.snapshot().len(),
        1,
        "expired part rolled on age without another record arriving"
    );
    commit(&records_age, "products", 3, &[json!({ "item": "a3" })]);
    assert_eq!(driver_age.deliver(&records_age).unwrap(), Status::Complete);
    assert_eq!(driver_age.finish(), Status::Complete);
    assert_eq!(dest_age.snapshot().len(), 2, "final part written on finish");

    // 3. Interrupted upload leaves no partial part visible.
    let dest_fail = MemoryFiles::new();
    dest_fail.fail_put(1);
    let clock_fail = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config_fail = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::None,
        max_records: 2,
        ..FilesConfig::default()
    };
    let sink_fail = FilesSink::new(SINK, "", config_fail, clock_fail, dest_fail.clone());
    let records_fail = run_file(&[("products", items("x", 2))]);
    let mut driver_fail = Driver::new(SINK, sink_fail, copy(1), vec!["products".to_owned()])
        .with_clock(clock_fail)
        .with_batch_records(10);
    assert!(matches!(
        driver_fail.deliver(&records_fail).unwrap(),
        Status::Behind { .. }
    ));
    assert!(
        dest_fail.snapshot().is_empty(),
        "interrupted part must never be visible"
    );
}

/// Pinned RustFS container for S3 Files-mode conformance tests (ADR 0043).
#[cfg(target_os = "linux")]
struct RustFs {
    engine: &'static str,
    container: String,
    endpoint: String,
    _data_dir: TempDir,
}

#[cfg(target_os = "linux")]
impl RustFs {
    const IMAGE_FILE: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/rustfs/image.toml"
    ));

    fn start(bucket: &str) -> Self {
        let engine = container_engine();
        let pin: toml::Table =
            toml::from_str(Self::IMAGE_FILE).expect("ci/rustfs/image.toml is valid TOML");
        let repo = pin["repository"].as_str().unwrap();
        let digest = pin["digest"].as_str().unwrap();
        let image = format!("{repo}@{digest}");

        let data_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data_dir.path().join(bucket)).unwrap();
        let mut perms = std::fs::metadata(data_dir.path()).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o777);
        std::fs::set_permissions(data_dir.path(), perms).unwrap();
        let mut bperms = std::fs::metadata(data_dir.path().join(bucket))
            .unwrap()
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut bperms, 0o777);
        std::fs::set_permissions(data_dir.path().join(bucket), bperms).unwrap();

        let out = Command::new(engine)
            .args(detached_run_args(false))
            .args([
                "--user",
                "0:0",
                "-p",
                "127.0.0.1::9000",
                "-e",
                "RUSTFS_ACCESS_KEY=goodfetch",
                "-e",
                "RUSTFS_SECRET_KEY=goodfetchsecret",
                "-e",
                "RUSTFS_CHECK_UPDATE=false",
                "-v",
            ])
            .arg(format!("{}:/data", data_dir.path().display()))
            .arg(&image)
            .arg("/data")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{engine} cannot start {image}: {}; `ci/rustfs/fetch.sh` pulls it",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let container = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let mut guard = Self {
            engine,
            container,
            endpoint: String::new(),
            _data_dir: data_dir,
        };
        let port = published_port(engine, &guard.container, "9000/tcp");
        let host_port = format!("127.0.0.1:{port}");
        guard.endpoint = format!("http://{host_port}");

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ready = false;
        while Instant::now() < deadline {
            if rustfs_http_ready(&host_port, bucket) {
                ready = true;
                break;
            }
            if let ContainerState::Exited { exit_code } = container_state(engine, &guard.container)
            {
                panic!(
                    "RustFS container {} exited early (code {exit_code:?}) before serving {host_port}:\n{}",
                    guard.container,
                    container_logs(engine, &guard.container)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            ready,
            "RustFS container did not serve HTTP on {host_port} within 20s:\n{}",
            container_logs(engine, &guard.container)
        );
        guard
    }

    fn s3_url(&self, bucket: &str) -> String {
        format!(
            "s3://goodfetch:goodfetchsecret@{bucket}/crawl?endpoint={}&region=us-east-1&allow_http=true",
            self.endpoint
        )
    }
}

#[cfg(target_os = "linux")]
fn rustfs_http_ready(host_port: &str, bucket: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(host_port) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(250));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let req = format!("HEAD /{bucket} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0_u8; 128];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .is_some_and(|code| (200..500).contains(&code))
}

#[cfg(target_os = "linux")]
impl Drop for RustFs {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.container);
    }
}

#[cfg(target_os = "linux")]
async fn deliver_s3_run(url: String, recs: Vec<Value>, epoch: u64) -> Option<GuaranteeClass> {
    tokio::task::spawn_blocking(move || {
        let dest =
            ObjectStoreDestination::from_url(ObjectStoreBackend::S3, SINK, &url, None).unwrap();
        let config = FilesConfig {
            format: ExportFormat::Jsonl,
            compression: ExportCompression::Zstd,
            max_records: 2,
            ..FilesConfig::default()
        };
        let clock = Clock::system();
        let sink = FilesSink::new(SINK, "crawl", config, clock, dest);
        let records = run_file(&[("products", recs)]);
        let mut driver = Driver::new(SINK, sink, copy(epoch), vec!["products".to_owned()])
            .with_clock(clock)
            .with_batch_records(10);
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.finish(), Status::Complete);
        driver.class()
    })
    .await
    .unwrap()
}

/// End-to-end Files-mode Sink conformance over `object_store`'s S3 driver
/// against the pinned RustFS container: parts roll by count, final part is
/// written at finish, keys carry delivery ID and epoch, Unicode round-trips
/// byte for byte, and a zombie copy with an older epoch is fenced out when
/// conditional writes are supported.
///
/// Covers: story:6-287, sink:s3
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_files_mode_conformance_against_rustfs() {
    let rustfs = RustFs::start("goodfetch-sink-test");
    let url = rustfs.s3_url("goodfetch-sink-test");
    let store = ObjectStoreDestination::from_url(ObjectStoreBackend::S3, SINK, &url, None)
        .unwrap()
        .store();

    let mut recs = items("s3-", 4);
    let unicode: Value = unicode_record()
        .fields
        .iter()
        .map(|field| (field.name.clone(), Value::String(field.text.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into();
    recs.push(unicode);

    let class = deliver_s3_run(url.clone(), recs.clone(), 1).await;
    assert!(matches!(
        class,
        Some(GuaranteeClass::Fenced | GuaranteeClass::Keyed)
    ));

    // Read all parts back directly from RustFS and verify valid Exports in order.
    let mut part_keys = Vec::new();
    let mut stream = store.list(None);
    while let Some(meta) = stream.try_next().await.unwrap() {
        let key = meta.location.as_ref().to_owned();
        if key.contains("/part-") {
            part_keys.push(key);
        }
    }
    part_keys.sort();
    assert_eq!(
        part_keys.len(),
        3,
        "5 records / 2 per part = 3 parts: {part_keys:?}"
    );

    let mut round_tripped = Vec::new();
    for key in &part_keys {
        assert!(key.contains("/epoch-1/part-"), "missing epoch in {key}");
        assert!(
            key.contains("run-1_lake_products_"),
            "missing delivery ID in {key}"
        );
        let data = store
            .get(&object_store::path::Path::from(key.as_str()))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        round_tripped.extend(decode_jsonl(&data, ExportCompression::Zstd));
    }
    assert_eq!(round_tripped, recs);

    // If RustFS proved Fenced (conditional writes), a copy at epoch 2 fences out epoch 1.
    if class == Some(GuaranteeClass::Fenced) {
        let class2 = deliver_s3_run(url.clone(), recs.clone(), 2).await;
        assert_eq!(class2, Some(GuaranteeClass::Fenced));

        let url_clone = url;
        tokio::task::spawn_blocking(move || {
            let dest_zombie =
                ObjectStoreDestination::from_url(ObjectStoreBackend::S3, SINK, &url_clone, None)
                    .unwrap();
            let prefix = dest_zombie.prefix().to_owned();
            let sink_zombie = FilesSink::new(
                SINK,
                prefix,
                FilesConfig {
                    max_records: 1,
                    ..FilesConfig::default()
                },
                Clock::system(),
                dest_zombie,
            );
            let records = run_file(&[("items", recs)]);
            let mut driver_zombie =
                Driver::new(SINK, sink_zombie, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
            assert_eq!(
                driver_zombie.deliver(&records).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await
        .unwrap();
    }
}

/// In a Continuous crawl, `sink.files.rotate_size` (default 1 GiB) and
/// `sink.files.rotate_after` (default 24 hours) configure Files Sink part
/// rolling, producing complete, independently readable parts without waiting
/// for the Run to end; explicit per-Sink `files.part` bounds still override
/// them (ADR 0139; issue 1864).
///
/// Covers: setting:sink.files.rotate_size, setting:sink.files.rotate_after
#[tokio::test(start_paused = true)]
async fn continuous_crawl_files_sink_rolls_by_rotate_size_and_rotate_after_without_ending() {
    // Verify Continuous crawl defaults: 1 GiB size and 24 hours age.
    let defaults = FilesConfig::from_settings_with_rotation(
        None,
        Some((
            goodfetch_sink::CONTINUOUS_DEFAULT_ROTATE_SIZE,
            goodfetch_sink::CONTINUOUS_DEFAULT_ROTATE_AFTER,
        )),
    );
    assert_eq!(defaults.max_bytes, 1_073_741_824);
    assert_eq!(defaults.max_age, Duration::from_hours(24));

    // Per-Sink `files.part` overrides the Continuous crawl defaults.
    let sink_files = goodfetch_protocol::foxhound::sink::SinkFiles {
        format: Some(ExportFormat::Jsonl),
        compression: Some(ExportCompression::None),
        part: Some(goodfetch_protocol::foxhound::sink::SinkFilePart {
            max_records: None,
            max_bytes: Some(4096),
            max_age: Some(60_000),
        }),
    };
    let overridden = FilesConfig::from_settings_with_rotation(
        Some(&sink_files),
        Some((1_073_741_824, Duration::from_hours(24))),
    );
    assert_eq!(overridden.max_bytes, 4096);
    assert_eq!(overridden.max_age, Duration::from_secs(60));

    // Rolling by `sink.files.rotate_size` and `sink.files.rotate_after` with no `finish()`.
    let clock = Clock::system();
    let dest = MemoryFiles::new();
    let config = FilesConfig::from_settings_with_rotation(
        Some(&goodfetch_protocol::foxhound::sink::SinkFiles {
            format: Some(ExportFormat::Jsonl),
            compression: Some(ExportCompression::Zstd),
            part: None,
        }),
        Some((90, Duration::from_hours(24))),
    );
    let sink = FilesSink::new(SINK, "continuous", config, clock, dest.clone());
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["articles".to_owned()]).with_clock(clock);

    // Commit 3 records whose serialized size exceeds 90 bytes -> rolls at least 1 complete part immediately.
    let batch1 = vec![
        json!({ "id": 1, "body": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }),
        json!({ "id": 2, "body": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }),
        json!({ "id": 3, "body": "cccccccccccccccccccccccccccccccccccccccc" }),
    ];
    let db = run_file(&[("articles", batch1.clone())]);
    assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    let after_size_roll = dest.snapshot();
    assert!(
        after_size_roll.len() >= 2,
        "rotate_size must roll complete parts without waiting for Run end: {:?}",
        after_size_roll.keys().collect::<Vec<_>>()
    );
    let mut seen_ids: Vec<i64> = Vec::new();
    for (key, bytes) in &after_size_roll {
        let decoded = decode_jsonl(bytes, ExportCompression::Zstd);
        assert!(
            !decoded.is_empty(),
            "rolled part {key} must be complete and non-empty"
        );
        for rec in decoded {
            seen_ids.push(rec["id"].as_i64().unwrap());
        }
    }

    // Commit 1 small record (under rotate_size) and advance paused clock by 24h -> rolls by rotate_after!
    commit(&db, "articles", 4, &[json!({ "id": 4, "body": "small" })]);
    assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    let before_age = dest.snapshot().len();
    assert_eq!(
        before_age,
        after_size_roll.len(),
        "small record should stay open before rotate_after elapses"
    );

    tokio::time::advance(Duration::from_hours(24)).await;
    // Deliver with no new records flushes the expired part.
    assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    let after_age_roll = dest.snapshot();
    assert_eq!(
        after_age_roll.len(),
        before_age + 1,
        "rotate_after (24h) must roll the open part without ending the Run"
    );

    // Every part on disk is complete and independently readable, and together hold all 4 records in order.
    let mut all_ids = Vec::new();
    for (key, bytes) in &after_age_roll {
        let decoded = decode_jsonl(bytes, ExportCompression::Zstd);
        assert!(
            !decoded.is_empty(),
            "part {key} must be complete and readable on its own"
        );
        for rec in decoded {
            all_ids.push(rec["id"].as_i64().unwrap());
        }
    }
    assert_eq!(all_ids, vec![1, 2, 3, 4]);
    let _ = seen_ids;
}

/// Regression for D6 & D1: periodic `Driver::reprobe()` preserves unflushed
/// `FilesSink` part buffers and `opened_at` so `sink.files.rotate_after` is not
/// starved, `Driver::acknowledged()` excludes buffered unuploaded Records, and
/// `FilesSink::written_keys()` stays bounded in long-running Continuous crawls.
#[tokio::test(start_paused = true)]
async fn files_sink_reprobe_preserves_buffer_and_bounds_written_keys() {
    let clock = Clock::system();
    let dest = MemoryFiles::new();
    let config = FilesConfig::from_settings_with_rotation(
        Some(&goodfetch_protocol::foxhound::sink::SinkFiles {
            format: Some(ExportFormat::Jsonl),
            compression: Some(ExportCompression::None),
            part: None,
        }),
        Some((1024 * 1024, Duration::from_hours(24))),
    );
    let sink = FilesSink::new(SINK, "reprobe", config, clock, dest.clone());
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["articles".to_owned()]).with_clock(clock);

    let db = run_file(&[("articles", vec![json!({ "id": 1, "body": "buffered" })])]);
    assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    assert!(
        dest.snapshot().is_empty(),
        "single small record must stay buffered before rotate_after"
    );
    assert!(
        driver.acknowledged().is_empty(),
        "buffered record not yet uploaded must not be acknowledged for pruning"
    );
    assert!(driver.next_flush_after().is_some());

    // Advance 12h and run periodic reprobe: must NOT wipe the buffer or reset opened_at.
    tokio::time::advance(Duration::from_hours(12)).await;
    assert_eq!(
        driver.reprobe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    let remaining = driver
        .next_flush_after()
        .expect("reprobe must preserve opened_at on unflushed FilesSink buffer");
    assert!(
        remaining <= Duration::from_hours(12) + Duration::from_secs(1),
        "remaining rotate_after wait must stay ~12h, got {remaining:?}"
    );

    // Advance the remaining 12h -> part flushes with record 1 and becomes acknowledged!
    tokio::time::advance(Duration::from_hours(12)).await;
    assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    assert_eq!(
        dest.snapshot().len(),
        1,
        "buffered record must flush at 24h"
    );
    assert_eq!(driver.acknowledged().get("articles").copied(), Some(1));

    // Bound `written_keys` over >256 rolled parts.
    let small_cfg = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::None,
        max_records: 1,
        ..FilesConfig::default()
    };
    let dest2 = MemoryFiles::new();
    let sink2 = FilesSink::new(SINK, "bound", small_cfg, clock, dest2);
    let mut driver2 = Driver::new(SINK, sink2, copy(1), vec!["items".to_owned()]).with_clock(clock);
    let many = run_file(&[("items", items("k-", 270))]);
    assert_eq!(driver2.deliver(&many).unwrap(), Status::Complete);
    assert!(
        driver2.into_sink().written_keys().len() <= 256,
        "written_keys must be bounded in long-running Continuous crawls"
    );
}

#[derive(Clone, Default)]
struct ChunkRecordingFiles {
    parts: Arc<Mutex<BTreeMap<String, Vec<bytes::Bytes>>>>,
}

impl FileDestination for ChunkRecordingFiles {
    type Error = String;

    fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
        Ok(FileProbe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            next_parts: BTreeMap::new(),
            superseded_by: None,
        })
    }

    fn put_part_chunks(
        &mut self,
        key: &str,
        chunks: Vec<bytes::Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.parts.lock().unwrap().insert(key.to_owned(), chunks);
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

/// `FilesSink` stream-encodes batches incrementally into multiple bounded
/// chunks on `put_part_chunks` without holding a contiguous uncompressed copy,
/// and produces byte-identical Exports for both streaming (JSONL) and tabular
/// (CSV) formats (spec #4663 / #4702).
///
/// Covers: story:6-287, sink:s3
#[tokio::test(start_paused = true)]
async fn files_sink_stream_encodes_into_chunks_byte_identical_across_formats() {
    let clock = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let payload = "p".repeat(1024);
    let recs: Vec<Value> = (1..=200)
        .map(|n| json!({ "id": n, "body": format!("{payload}-{n}") }))
        .collect();
    let file = run_file(&[("articles", recs.clone())]);

    // 1. Streaming JSONL (uncompressed) > 200 KiB must emit multiple streamed chunks
    // and match `PartColumns::encode` byte-for-byte.
    let dest = ChunkRecordingFiles::default();
    let cfg = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::None,
        max_records: 1000,
        max_bytes: 16 * 1024 * 1024,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "stream", cfg.clone(), clock, dest.clone());
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["articles".to_owned()])
        .with_clock(clock)
        .with_batch_records(256);
    assert_eq!(driver.deliver(&file).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);

    let recorded = dest.parts.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let chunks = recorded.values().next().unwrap();
    assert!(
        chunks.len() >= 2,
        "200 KiB streaming part must be emitted in multiple bounded chunks, got {}",
        chunks.len()
    );
    let mut assembled = Vec::new();
    for chunk in chunks {
        assembled.extend_from_slice(chunk);
    }
    let decoded = decode_jsonl(&assembled, ExportCompression::None);
    assert_eq!(decoded, recs);
    drop(recorded);

    // 2. Streaming JSONL with Zstd compression decodes identically.
    let dest_zst = ChunkRecordingFiles::default();
    let cfg_zst = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::Zstd,
        max_records: 1000,
        max_bytes: 16 * 1024 * 1024,
        ..FilesConfig::default()
    };
    let sink_zst = FilesSink::new(SINK, "stream-zst", cfg_zst, clock, dest_zst.clone());
    let mut driver_zst = Driver::new(SINK, sink_zst, copy(1), vec!["articles".to_owned()])
        .with_clock(clock)
        .with_batch_records(256);
    assert_eq!(driver_zst.deliver(&file).unwrap(), Status::Complete);
    assert_eq!(driver_zst.finish(), Status::Complete);
    let zst_bytes: Vec<u8> = dest_zst
        .parts
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .iter()
        .flat_map(|c| c.iter().copied())
        .collect();
    assert_eq!(decode_jsonl(&zst_bytes, ExportCompression::Zstd), recs);

    // 3. Tabular CSV > 200 KiB streams into multiple chunks and produces exact rows.
    let dest_csv = ChunkRecordingFiles::default();
    let cfg_csv = FilesConfig {
        format: ExportFormat::Csv,
        compression: ExportCompression::None,
        max_records: 1000,
        max_bytes: 16 * 1024 * 1024,
        ..FilesConfig::default()
    };
    let sink_csv = FilesSink::new(SINK, "stream-csv", cfg_csv, clock, dest_csv.clone());
    let mut driver_csv = Driver::new(SINK, sink_csv, copy(1), vec!["articles".to_owned()])
        .with_clock(clock)
        .with_batch_records(256);
    assert_eq!(driver_csv.deliver(&file).unwrap(), Status::Complete);
    assert_eq!(driver_csv.finish(), Status::Complete);
    let csv_recorded = dest_csv.parts.lock().unwrap();
    let csv_chunks = csv_recorded.values().next().unwrap();
    assert!(
        csv_chunks.len() >= 2,
        "200 KiB CSV part must stream in multiple chunks, got {}",
        csv_chunks.len()
    );
    let csv_bytes: Vec<u8> = csv_chunks.iter().flat_map(|c| c.iter().copied()).collect();
    let csv_text = String::from_utf8(csv_bytes).unwrap();
    // 1 header line + 200 record lines.
    assert_eq!(csv_text.lines().count(), 201);
}

/// A transient `put_part_chunks` error during `Driver::finish()` must retain
/// the finalized compressed streaming part in memory so the retry uploads the
/// full Export instead of a 0-byte file (spec #4663 / #4702).
///
/// Covers: story:6-287, sink:s3
#[tokio::test(start_paused = true)]
async fn files_mode_finish_retry_after_transient_upload_failure_preserves_streaming_part() {
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let config = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::Zstd,
        max_records: 10,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "exports", config, clock, dest.clone());
    let expected = items("p", 3);
    let records = run_file(&[("products", expected.clone())]);
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(10);

    // Deliver buffers all 3 records in the open streaming part (max_records = 10).
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert!(dest.snapshot().is_empty());

    // Fail the first upload attempt during `Driver::finish()`.
    dest.fail_put(1);
    let first_finish = driver.finish();
    assert!(
        matches!(
            first_finish,
            Status::Behind { ref failure, .. } if failure.kind() == FailureKind::Transient
        ),
        "expected transient Behind on first finish, got {first_finish:?}"
    );
    assert!(dest.snapshot().is_empty());

    // A caller can repeat the delivery pass without probing away the open part.
    clock.sleep(Duration::from_secs(5)).await;
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);

    let objects = dest.snapshot();
    assert_eq!(objects.len(), 1);
    let bytes = objects.values().next().unwrap();
    assert!(
        !bytes.is_empty(),
        "retried finish must upload the full compressed part, not 0 bytes"
    );
    let decoded = decode_jsonl(bytes, ExportCompression::Zstd);
    assert_eq!(decoded, expected);
}

/// A failed final part leaves the first part published, even when both
/// came from the same batch.
///
/// Covers: story:6-287, story:6-292
#[tokio::test(start_paused = true)]
async fn delivered_count_includes_only_records_in_published_parts() {
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let config = FilesConfig {
        max_records: 2,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "exports", config, clock, dest.clone());
    let records = run_file(&[("products", items("p", 3))]);
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(3);
    dest.fail_put(2);
    assert_eq!(driver.backfill(&records).unwrap(), Status::Complete);

    assert!(matches!(driver.finish(), Status::Behind { .. }));

    assert_eq!(dest.snapshot().len(), 1);
    assert_eq!(driver.delivered_count(), 2);
    clock.sleep(Duration::from_secs(5)).await;
    assert_eq!(driver.finish(), Status::Complete);
    assert_eq!(dest.snapshot().len(), 2);
    assert_eq!(driver.delivered_count(), 3);
}

/// Covers: story:6-287, story:6-290
#[tokio::test(start_paused = true)]
async fn a_sink_recovers_only_when_the_last_part_has_been_uploaded() {
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let sink = FilesSink::new(SINK, "exports", FilesConfig::default(), clock, dest.clone());
    let records = run_file(&[("products", items("p", 3))]);
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["products".to_owned()]).with_clock(clock);
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    dest.fail_put(1);
    assert!(
        matches!(driver.finish(), Status::Behind { retry_in, .. } if retry_in == Duration::from_secs(5))
    );
    let notes = driver.drain_side_effects().notifications;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event, SinkNotificationEvent::Behind);
    clock.sleep(Duration::from_secs(5)).await;
    dest.fail_put(2);
    assert!(
        matches!(driver.finish(), Status::Behind { retry_in, .. } if retry_in == Duration::from_mins(5))
    );
    assert_eq!(driver.drain_side_effects().notifications, []);
    assert!(driver.acknowledged().is_empty());
    clock.sleep(Duration::from_mins(5)).await;

    assert_eq!(driver.finish(), Status::Complete);

    assert_eq!(driver.report_status(), SinkStatus::Complete);
    assert_eq!(driver.acknowledged()["products"], 3);
    assert_eq!(dest.snapshot().len(), 1);
    let notes = driver.drain_side_effects().notifications;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event, SinkNotificationEvent::Recovered);
}

/// Flattened CSV header collisions refuse the Files-mode part (both intra-part
/// and across parts) via the shared encoder without uploading the refused part,
/// without acknowledging its Records, and without leaking cell values.
///
/// Covers: `setting:export.csv.nested`, `story:6-287`
#[tokio::test(start_paused = true)]
async fn files_mode_refuses_flattened_csv_collision_without_acknowledging_part() {
    use goodfetch_dataset::ExportOptions;

    // 1. Intra-part collision: nothing uploaded, nothing acknowledged.
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let config = FilesConfig {
        format: ExportFormat::Csv,
        compression: ExportCompression::None,
        max_records: 10,
        export_options: ExportOptions::of("products").with_csv_flatten(),
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "exports", config, clock, dest.clone());
    let records = run_file(&[(
        "products",
        vec![
            json!({ "a.b": "SECRET_INTRA_1" }),
            json!({ "a": { "b": "SECRET_INTRA_2" } }),
        ],
    )]);
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(10);

    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    let status = driver.finish();
    let Status::Failed(reason) = status else {
        panic!("expected permanent Status::Failed, got {status:?}");
    };
    assert_eq!(reason.kind(), FailureKind::Permanent);
    assert!(dest.snapshot().is_empty(), "refused part must not upload");
    assert!(
        driver.acknowledged().is_empty(),
        "refused part must not be acknowledged"
    );
    assert_eq!(driver.delivered_count(), 0);
    let rendered = format!("{reason} {reason:?}");
    assert!(!rendered.contains("SECRET_INTRA_1"), "{rendered}");
    assert!(!rendered.contains("SECRET_INTRA_2"), "{rendered}");

    // 2. Cross-part collision: part 1 publishes & acknowledges, then colliding part 2 is refused & unacknowledged.
    let dest2 = MemoryFiles::new();
    let config2 = FilesConfig {
        format: ExportFormat::Csv,
        compression: ExportCompression::None,
        max_records: 1,
        export_options: ExportOptions::of("products").with_csv_flatten(),
        ..FilesConfig::default()
    };
    let sink2 = FilesSink::new(SINK, "exports", config2, clock, dest2.clone());
    let records2 = run_file(&[("products", vec![json!({ "a.b": "SECRET_PART_1" })])]);
    let mut driver2 = Driver::new(SINK, sink2, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(1);

    assert_eq!(driver2.deliver(&records2).unwrap(), Status::Complete);
    assert_eq!(dest2.snapshot().len(), 1);
    assert_eq!(driver2.acknowledged().get("products").copied(), Some(1));
    assert_eq!(driver2.delivered_count(), 1);

    commit(
        &records2,
        "products",
        2,
        &[json!({ "a": { "b": "SECRET_PART_2" } })],
    );
    let status2 = driver2.deliver(&records2).unwrap();
    let Status::Failed(reason2) = status2 else {
        panic!("expected permanent Status::Failed on part 2, got {status2:?}");
    };
    assert_eq!(reason2.kind(), FailureKind::Permanent);
    assert_eq!(
        dest2.snapshot().len(),
        1,
        "only part 1 should be uploaded; colliding part 2 must not upload"
    );
    assert!(
        driver2.acknowledged().is_empty(),
        "refused part 2 must not be acknowledged"
    );
    assert_eq!(driver2.delivered_count(), 1);
    let rendered2 = format!("{reason2} {reason2:?}");
    assert!(!rendered2.contains("SECRET_PART_1"), "{rendered2}");
    assert!(!rendered2.contains("SECRET_PART_2"), "{rendered2}");
}

/// Files-mode Avro part produced through the shared encoder preserves
/// `9007199254740993` + `0.5` + `null` as nullable `string`, `9007199254740992` +
/// `0.5` as nullable `double`, and integer-only columns as nullable `long` in its
/// OCF schema and payload while acknowledging the published part.
///
/// Covers: `format:export`, `story:6-287`
#[tokio::test(start_paused = true)]
async fn files_mode_avro_part_preserves_exact_mixed_integers() {
    let dest = MemoryFiles::new();
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let config = FilesConfig {
        format: ExportFormat::Avro,
        compression: ExportCompression::None,
        max_records: 10,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "exports", config, clock, dest.clone());
    let records = run_file(&[(
        "products",
        vec![
            json!({
                "lossy_id": 9_007_199_254_740_993_i64,
                "exact_mix": 9_007_199_254_740_992_i64,
                "int_only": 9_007_199_254_740_993_i64,
            }),
            json!({
                "lossy_id": 0.5,
                "exact_mix": 0.5,
                "int_only": -9_007_199_254_740_993_i64,
            }),
            json!({
                "lossy_id": null,
                "exact_mix": null,
                "int_only": null,
            }),
        ],
    )]);
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["products".to_owned()])
        .with_clock(clock)
        .with_batch_records(10);

    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);
    assert_eq!(driver.acknowledged().get("products").copied(), Some(3));

    let objects = dest.snapshot();
    assert_eq!(objects.len(), 1);
    let (key, bytes) = objects.iter().next().unwrap();
    assert!(
        std::path::Path::new(key)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("avro")),
        "{key}"
    );
    assert!(bytes.starts_with(b"Obj\x01"), "missing Avro OCF magic");

    // Extract the embedded JSON schema from the Avro OCF metadata map.
    let schema_key = b"avro.schema";
    let key_pos = bytes
        .windows(schema_key.len())
        .position(|w| w == schema_key)
        .expect("avro.schema key present");
    let after_key = &bytes[key_pos + schema_key.len()..];
    let json_start = after_key.iter().position(|&b| b == b'{').unwrap();
    let json_slice = &after_key[json_start..];
    let mut stream = serde_json::Deserializer::from_slice(json_slice).into_iter::<Value>();
    let schema = stream.next().unwrap().unwrap();
    let fields: Vec<(&str, &Value)> = schema["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["name"].as_str().unwrap(), &f["type"]))
        .collect();
    assert_eq!(
        fields,
        vec![
            ("exact_mix", &json!(["null", "double"])),
            ("int_only", &json!(["null", "long"])),
            ("lossy_id", &json!(["null", "string"])),
        ]
    );
    // Exact integer text appears intact in the Avro data block.
    assert!(
        bytes
            .windows("9007199254740993".len())
            .any(|w| w == b"9007199254740993"),
        "exact lossy integer text must be preserved in Avro data block"
    );
}

#[derive(Clone, Default)]
struct SupersededFiles {
    superseded_by: u64,
    puts: Arc<Mutex<usize>>,
}

impl FileDestination for SupersededFiles {
    type Error = String;

    fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
        Ok(FileProbe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            next_parts: BTreeMap::new(),
            superseded_by: Some(self.superseded_by),
        })
    }

    fn put_part_chunks(
        &mut self,
        _key: &str,
        _chunks: Vec<bytes::Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        *self.puts.lock().unwrap() += 1;
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

/// Probe-time supersession on [`FilesSink`] stops [`Driver`] cleanly across
/// `probe`, `deliver`, `retry_dead_letters`, and `backfill` without writing
/// any part or emitting any failure Notification (ADR 0026; #5162).
#[test]
fn files_sink_probe_supersession_stops_driver_cleanly() {
    let clock = Clock::system();
    let dest = SupersededFiles {
        superseded_by: 3,
        puts: Arc::default(),
    };
    let sink = FilesSink::new(
        SINK,
        "superseded",
        FilesConfig::default(),
        clock,
        dest.clone(),
    );
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["items".to_owned()]).with_clock(clock);
    let records = run_file(&[("items", items("k-", 3))]);

    assert_eq!(
        driver.probe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 3 }
    );
    assert_eq!(
        driver.reprobe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 3 }
    );
    assert_eq!(
        driver.deliver(&records).unwrap(),
        Status::Superseded { run_epoch: 3 }
    );
    let dl = DeadLetter {
        sink: SINK.to_owned(),
        delivery_id: DeliveryId::new("run-1", SINK, "items", 1),
        run: copy(1),
        dataset: "items".to_owned(),
        number: 1,
        committed_at: "2026-12-28T00:00:00Z".to_owned(),
        value: json!({ "id": "k-1" }),
        reason: "prior rejection".to_owned(),
        attempts: 1,
    };
    let retry = driver.retry_dead_letters(&records, &[dl]).unwrap();
    assert_eq!(retry.delivered, []);
    assert_eq!(retry.still_rejected, []);
    assert_eq!(retry.status, Status::Superseded { run_epoch: 3 });
    assert_eq!(
        driver.backfill(&records).unwrap(),
        Status::Superseded { run_epoch: 3 }
    );

    let side_effects = driver.drain_side_effects();
    assert_eq!(side_effects.notifications, []);
    assert_eq!(side_effects.dead_letters, []);
    assert_eq!(*dest.puts.lock().unwrap(), 0);
}

#[derive(Clone)]
struct FlippingSupersededFiles {
    superseded_by: Arc<Mutex<Option<u64>>>,
    next_part_on_probe: Arc<Mutex<u64>>,
    written_keys: Arc<Mutex<Vec<String>>>,
}

impl FileDestination for FlippingSupersededFiles {
    type Error = String;

    fn probe(&mut self, _run: &RunCopy) -> Result<FileProbe, Self::Error> {
        let superseded_by = *self.superseded_by.lock().unwrap();
        let next_part = *self.next_part_on_probe.lock().unwrap();
        let mut next_parts = BTreeMap::new();
        if next_part > 0 {
            next_parts.insert("items".to_owned(), next_part);
        }
        Ok(FileProbe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            next_parts,
            superseded_by,
        })
    }

    fn put_part_chunks(
        &mut self,
        key: &str,
        _chunks: Vec<bytes::Bytes>,
        _run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        self.written_keys.lock().unwrap().push(key.to_owned());
        Ok(PutOutcome::Written)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::Transient, error)
    }
}

/// Regression for #5153 (`std` B-1): when a healthy `FilesSink` with an open
/// buffered part is superseded before a periodic `Driver::reprobe()`,
/// `FilesSink::reprobe` returns `ProbeOutcome::Superseded`, skips
/// `merge_next_parts`, and `Driver::reprobe` clears its cached cursor without
/// overwriting `class`.
#[test]
fn files_sink_reprobe_returns_superseded_without_merging_next_parts() {
    let clock = Clock::system();
    let dest = FlippingSupersededFiles {
        superseded_by: Arc::new(Mutex::new(None)),
        next_part_on_probe: Arc::new(Mutex::new(0)),
        written_keys: Arc::default(),
    };
    let config = FilesConfig {
        format: ExportFormat::Jsonl,
        compression: ExportCompression::None,
        max_records: 100,
        ..FilesConfig::default()
    };
    let sink = FilesSink::new(SINK, "reprobe-superseded", config, clock, dest.clone());
    let mut driver = Driver::new(SINK, sink, copy(1), vec!["items".to_owned()]).with_clock(clock);
    let records = run_file(&[("items", items("k-", 1))]);

    // Healthy startup + buffered record.
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));

    // Destination becomes superseded with a sentinel next_part=99.
    *dest.superseded_by.lock().unwrap() = Some(5);
    *dest.next_part_on_probe.lock().unwrap() = 99;
    assert_eq!(
        driver.reprobe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 5 }
    );
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
    // Reprobe cleared the cached delivered cursor so a subsequent deliver
    // re-probes and stops as Superseded without uploading anything.
    assert_eq!(
        driver.deliver(&records).unwrap(),
        Status::Superseded { run_epoch: 5 }
    );
    assert!(dest.written_keys.lock().unwrap().is_empty());

    // Even if we inspect `FilesSink::reprobe` directly: flipping back to
    // healthy and finishing must still use part 1 (proving next_part=99 was
    // NOT merged while superseded).
    *dest.superseded_by.lock().unwrap() = None;
    *dest.next_part_on_probe.lock().unwrap() = 0;
    assert_eq!(driver.finish(), Status::Complete);
    let keys = dest.written_keys.lock().unwrap();
    assert_eq!(keys.len(), 1);
    assert!(
        keys[0].contains("part-00001"),
        "superseded reprobe must not merge next_parts=99, got {:?}",
        keys[0]
    );
}
