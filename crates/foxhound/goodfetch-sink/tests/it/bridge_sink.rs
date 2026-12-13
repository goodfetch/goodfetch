//! End-to-end rootless Podman Bridge Sink delivery integration tests
//! (ADRs 0026, 0033, 0067 and 0127; issue 1134):
//! - Airbyte destination & Singer target delivery inside rootless Podman
//!   across multiple batches and a retry (verifying `catalog.json` replacement
//!   on repeated Airbyte writes without `EACCES`).
#![cfg(target_os = "linux")]
#![expect(
    clippy::disallowed_methods,
    reason = "Linux container integration test queries local Podman images and writes a shim script"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::foxhound::sink::WriteMode;
use goodfetch_sink::{
    Batch, BridgeProtocol, BridgeSink, BridgeSinkConfig, ContainerRuntime, Delivered, DeliveryId,
    GuaranteeClass, ImageRef, Primitives as _, RunCopy, RuntimeKind, Written,
};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::json;

/// Resolves a locally available digest-pinned Alpine image in rootless Podman
/// (preferring the repo's pinned `ci/sftp/image.toml` or `ci/ftp/image.toml`).
fn probe_alpine_image(runtime: &ContainerRuntime) -> ImageRef {
    for image_toml in [
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../ci/sftp/image.toml"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../ci/ftp/image.toml"
        )),
    ] {
        let pin: toml::Table = toml::from_str(image_toml).expect("valid image.toml");
        let repo = pin["repository"].as_str().unwrap();
        let digest = pin["digest"].as_str().unwrap();
        let candidate = format!("{repo}@{digest}");
        if Command::new(&runtime.program)
            .args(["image", "exists", &candidate])
            .status()
            .is_ok_and(|s| s.success())
        {
            return ImageRef::parse(&candidate).expect("valid pinned digest");
        }
        if let Ok(output) = Command::new(&runtime.program)
            .args([
                "images",
                "--digests",
                "--format",
                "{{.Repository}}@{{.Digest}}",
                repo,
            ])
            .output()
            && output.status.success()
        {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Ok(parsed) = ImageRef::parse(line.trim()) {
                    return parsed;
                }
            }
        }
    }
    panic!("no locally cached pinned Alpine image found in rootless Podman");
}

const PODMAN_CONNECTOR_WRAPPER: &str = r#"#!/bin/sh
if [ "$1" = "info" ]; then
  exec podman "$@"
fi
ARGS=""
IMAGE=""
SUBCMD=""
FOUND_IMAGE=0
for arg in "$@"; do
  if [ "$FOUND_IMAGE" = "1" ]; then
    SUBCMD="$SUBCMD $arg"
  elif echo "$arg" | grep -q '@sha256:'; then
    IMAGE="$arg"
    FOUND_IMAGE=1
  else
    ARGS="$ARGS $arg"
  fi
done
case "$ARGS" in
  *--read-only*--cap-drop=ALL*--security-opt=no-new-privileges*) ;;
  *) echo "missing confinement flags: $ARGS" >&2; exit 2 ;;
esac
exec podman $ARGS --entrypoint /bin/sh "$IMAGE" -c '
  if [ "$1" = "check" ]; then
    test -r /goodfetch/config.json || exit 3
    echo "{\"type\":\"CONNECTION_STATUS\",\"connectionStatus\":{\"status\":\"SUCCEEDED\"}}"
    exit 0
  fi
  if [ "$1" = "write" ]; then
    test -r /goodfetch/config.json || exit 3
    test -r /goodfetch/catalog.json || exit 4
    COUNT=0
    while IFS= read -r line; do
      case "$line" in
        *\"type\":\"RECORD\"*) COUNT=$((COUNT + 1)) ;;
        *\"type\":\"STATE\"*) echo "$line" ;;
      esac
    done
    test "$COUNT" -ge 1 || exit 5
    exit 0
  fi
  test -r /goodfetch/config.json || exit 6
  while IFS= read -r line; do
    case "$line" in
      *\"type\":\"STATE\"*) echo "$line" ;;
    esac
  done
' _ $SUBCMD
"#;

/// End-to-end Airbyte and Singer Bridge Sink delivery inside rootless Podman
/// across multiple batches and a retry, verifying repeated Airbyte catalog
/// writes succeed without `EACCES`.
///
/// Covers: story:7-214, story:7-215
#[rstest]
#[case::airbyte(BridgeProtocol::Airbyte)]
#[case::singer(BridgeProtocol::Singer)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rootless_podman_runs_bridge_sink_across_multiple_batches_and_retry(
    #[case] protocol: BridgeProtocol,
) {
    let runtime = BridgeSink::detect_default_runtime("bridge_e2e", &Masks::default())
        .await
        .expect("rootless Podman must be available on this Linux host");
    let image = probe_alpine_image(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("podman-airbyte-shim");
    std::fs::write(&wrapper, PODMAN_CONNECTOR_WRAPPER).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let wrapped_runtime = ContainerRuntime {
        kind: RuntimeKind::Podman,
        program: wrapper,
    };
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let blocking = owner.blocking_threads();
    let base_dir = dir.path().join("bridge-mounts");

    let run_copy = RunCopy {
        run_id: "run_bridge_e2e_1".to_owned(),
        run_epoch: 3,
    };
    let batch_1 = Batch {
        run: run_copy.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([Delivered {
            delivery_id: DeliveryId::new("run_bridge_e2e_1", "bridge", "products", 1),
            number: 1,
            committed_at: "2026-11-29T00:00:00Z".to_owned(),
            value: json!({ "sku": "WIDGET-1", "price": 42 }),
            key: Some(json!(["WIDGET-1"])),
        }]),
    };
    let batch_2 = Batch {
        run: run_copy.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([Delivered {
            delivery_id: DeliveryId::new("run_bridge_e2e_1", "bridge", "products", 2),
            number: 2,
            committed_at: "2026-11-29T00:00:01Z".to_owned(),
            value: json!({ "sku": "WIDGET-2", "price": 99 }),
            key: Some(json!(["WIDGET-2"])),
        }]),
    };

    let config = BridgeSinkConfig {
        name: format!("bridge_{protocol:?}"),
        protocol,
        image,
        runtime: wrapped_runtime,
        mode: WriteMode::Upsert,
        key: Some(vec!["sku".to_owned()]),
        config_json: SecretString::from(r#"{"token":"fake-bridge-test-token"}"#),
        base_dir,
        blocking,
        masks: Masks::default(),
        clock: Clock::system(),
        write_timeout: Duration::from_secs(30),
        offline: true,
        accounts: None,
    };

    let outcome = owner
        .blocking(move || {
            let mut sink = BridgeSink::new(config).expect("bridge sink created");
            let probe = sink.probe(&run_copy).expect("bridge sink probe succeeds");
            let first = sink.write(&batch_1).expect("first batch write succeeds");
            let second = sink.write(&batch_2).expect("second batch write succeeds");
            let retry = sink.write(&batch_1).expect("retry of first batch succeeds");
            (probe.class, first, second, retry)
        })
        .await;

    assert_eq!(outcome.0, GuaranteeClass::Keyed);
    assert_eq!(outcome.1, Written::Delivered);
    assert_eq!(outcome.2, Written::Delivered);
    assert_eq!(outcome.3, Written::Delivered);
}
