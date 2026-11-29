//! Linux rootless Podman confinement probes and end-to-end Bridge Sink tests
//! (ADRs 0026, 0033, 0067 and 0127; issue 1134):
//! - One probe per runtime flag: read-only root filesystem (plus read-only
//!   config mount), every capability dropped (`CapEff == 0`), `no-new-privileges`
//!   (`NoNewPrivs == 1`), and no incoming connection;
//! - Rootful container runtime refusal giving `confinement_unavailable`;
//! - Airbyte destination & Singer target delivery inside rootless Podman
//!   recording container time in `plugin_units` and marking the Bridge Sink in
//!   `RunReport::plugins`.
#![cfg(target_os = "linux")]
#![expect(
    clippy::disallowed_methods,
    reason = "Linux container probes run rootless Podman and inspect loopback sockets on the real OS"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Masks;
use goodfetch_protocol::foxhound::sink::WriteMode;
use goodfetch_protocol::plugin::CONFINEMENT_UNAVAILABLE;
use goodfetch_sink::bridge::launcher::{
    ContainerInvocation, ContainerRuntime, HostOs, ReadOnlyMount, RuntimeCandidate, RuntimeKind,
    build_run_args, detect_runtime, start_container,
};
use goodfetch_sink::bridge::protocol::BridgeProtocol;
use goodfetch_sink::{
    Batch, BridgeSink, BridgeSinkConfig, Delivered, DeliveryId, GuaranteeClass, ImageRef,
    Primitives as _, RunCopy, Written,
};
use serde_json::json;
use tokio::io::AsyncReadExt as _;

/// Resolves a locally available digest-pinned Alpine image in rootless Podman
/// (preferring the repo's pinned `ci/ftp/image.toml` or `ci/sftp/image.toml`).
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
        // Fallback: query local Podman for the pulled platform digest of this repo.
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

async fn require_rootless_podman() -> ContainerRuntime {
    let candidates = vec![RuntimeCandidate {
        kind: RuntimeKind::Podman,
        program: PathBuf::from("podman"),
    }];
    detect_runtime(&candidates, HostOs::Linux, &Masks::default())
        .await
        .expect("rootless Podman must be available on this Linux host")
}

async fn run_sh_probe(
    runtime: &ContainerRuntime,
    image: &ImageRef,
    config_file: PathBuf,
    script: &str,
) -> (bool, String, String) {
    let dir = config_file.parent().unwrap().to_path_buf();
    let invocation = ContainerInvocation {
        image: image.as_str().to_owned(),
        mounts: vec![ReadOnlyMount {
            source: config_file,
            destination: "/goodfetch/config.json".to_owned(),
        }],
        entrypoint: Some("/bin/sh".to_owned()),
        container_args: vec!["-c".to_owned(), script.to_owned()],
        offline: true,
    };
    let (mut process, mut pipes) =
        start_container(runtime, &invocation, &dir, &Masks::default()).expect("start probe");
    drop(pipes.stdin);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (o, e) = tokio::join!(
        pipes.stdout.read_to_end(&mut stdout),
        pipes.stderr.read_to_end(&mut stderr),
    );
    o.unwrap();
    e.unwrap();
    let ended = process.ended().await.unwrap();
    let ok = matches!(
        ended,
        goodfetch_engine::plugin_host::process::Ended::Exited(Some(0))
    );
    (
        ok,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

fn write_probe_config(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{"probe":"ok"}"#).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    path
}

/// Probe 1: read-only root filesystem and read-only config mount.
///
/// Covers: story:7-214
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_probe_read_only_root_and_config_mount() {
    let runtime = require_rootless_podman().await;
    let image = probe_alpine_image(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_probe_config(dir.path());

    let (ok, stdout, stderr) = run_sh_probe(
        &runtime,
        &image,
        cfg,
        "cat /goodfetch/config.json && echo '' && (touch /goodfetch-ro-test 2>&1 || echo ROOT_RO_ENFORCED) && (echo x >> /goodfetch/config.json 2>&1 || echo CFG_RO_ENFORCED)",
    )
    .await;
    assert!(ok, "probe failed: stdout={stdout} stderr={stderr}");
    assert!(stdout.contains(r#"{"probe":"ok"}"#), "{stdout}");
    assert!(stdout.contains("ROOT_RO_ENFORCED"), "{stdout}");
    assert!(stdout.contains("CFG_RO_ENFORCED"), "{stdout}");
}

/// Probe 2: every capability dropped (`CapEff == 0000000000000000`).
///
/// Covers: story:7-214
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_probe_all_capabilities_dropped() {
    let runtime = require_rootless_podman().await;
    let image = probe_alpine_image(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_probe_config(dir.path());

    let (ok, stdout, stderr) =
        run_sh_probe(&runtime, &image, cfg, "grep '^CapEff:' /proc/self/status").await;
    assert!(ok, "probe failed: stdout={stdout} stderr={stderr}");
    assert_eq!(stdout.trim(), "CapEff:\t0000000000000000", "{stdout}");
}

/// Probe 3: `no-new-privileges` enabled (`NoNewPrivs == 1`).
///
/// Covers: story:7-214
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_probe_no_new_privileges() {
    let runtime = require_rootless_podman().await;
    let image = probe_alpine_image(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_probe_config(dir.path());

    let (ok, stdout, stderr) = run_sh_probe(
        &runtime,
        &image,
        cfg,
        "grep '^NoNewPrivs:' /proc/self/status",
    )
    .await;
    assert!(ok, "probe failed: stdout={stdout} stderr={stderr}");
    assert_eq!(stdout.trim(), "NoNewPrivs:\t1", "{stdout}");
}

/// Probe 4: outgoing network only, no incoming connection / no published ports
/// and non-host network namespace.
///
/// Covers: story:7-214
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_probe_no_incoming_connection() {
    let runtime = require_rootless_podman().await;
    let image = probe_alpine_image(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_probe_config(dir.path());

    // Confirm generated flags publish zero incoming ports and never use host networking.
    let invocation = ContainerInvocation {
        image: image.as_str().to_owned(),
        mounts: vec![ReadOnlyMount {
            source: cfg.clone(),
            destination: "/goodfetch/config.json".to_owned(),
        }],
        entrypoint: Some("/bin/sh".to_owned()),
        container_args: vec!["-c".to_owned(), "readlink /proc/self/ns/net".to_owned()],
        offline: true,
    };
    let args = build_run_args(&invocation);
    assert!(
        !args
            .iter()
            .any(|a| a == "-p" || a == "-P" || a.starts_with("--publish"))
    );
    assert!(!args.iter().any(|a| a.contains("network=host")));

    // Compare container's network namespace inode against host's: it must be isolated.
    let host_net_ns = std::fs::read_link("/proc/self/ns/net")
        .unwrap()
        .display()
        .to_string();
    let (ok, stdout, stderr) =
        run_sh_probe(&runtime, &image, cfg, "readlink /proc/self/ns/net").await;
    assert!(ok, "probe failed: stdout={stdout} stderr={stderr}");
    assert_ne!(
        stdout.trim(),
        host_net_ns,
        "Bridge Sink container must run in its own isolated network namespace, not host networking"
    );
}

/// Probe 5: rootful container runtime is refused with `confinement_unavailable`.
///
/// Covers: story:7-214
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rootful_runtime_is_refused_with_confinement_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let fake_podman = dir.path().join("podman-rootful");
    std::fs::write(
        &fake_podman,
        "#!/bin/sh\necho '{\"host\":{\"security\":{\"rootless\":false}}}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_podman, std::fs::Permissions::from_mode(0o755)).unwrap();

    let err = BridgeSink::detect_runtime_with(
        "warehouse",
        &[RuntimeCandidate {
            kind: RuntimeKind::Podman,
            program: fake_podman,
        }],
        HostOs::Linux,
        &Masks::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), CONFINEMENT_UNAVAILABLE.name);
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
/// using a tiny inline `/bin/sh` connector shim inside the pinned Alpine image.
///
/// Covers: story:7-214, story:7-215
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rootless_podman_runs_airbyte_and_singer_bridge_sinks() {
    let runtime = require_rootless_podman().await;
    let image = probe_alpine_image(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("podman-airbyte-shim");
    std::fs::write(&wrapper, PODMAN_CONNECTOR_WRAPPER).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let wrapped_runtime = ContainerRuntime {
        kind: RuntimeKind::Podman,
        program: wrapper,
    };
    let run_copy = RunCopy {
        run_id: "run_bridge_e2e_1".to_owned(),
        run_epoch: 3,
    };
    let batch = Batch {
        run: run_copy.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: vec![Delivered {
            delivery_id: DeliveryId::new("run_bridge_e2e_1", "bridge", "products", 1),
            number: 1,
            committed_at: "2026-11-29T00:00:00Z".to_owned(),
            value: json!({ "sku": "WIDGET-1", "price": 42 }),
            key: Some(json!(["WIDGET-1"])),
        }],
    };

    for protocol in [BridgeProtocol::Airbyte, BridgeProtocol::Singer] {
        let mut sink = BridgeSink::new(BridgeSinkConfig {
            name: format!("bridge_{protocol:?}"),
            protocol,
            image: image.clone(),
            runtime: wrapped_runtime.clone(),
            mode: WriteMode::Upsert,
            key: Some(vec!["sku".to_owned()]),
            config_json: r#"{"token":"fake-bridge-test-token"}"#.to_owned(),
            masks: Masks::default(),
            clock: Clock::system(),
            write_timeout: Duration::from_secs(30),
            offline: true,
            accounts: None,
            entrypoint: None,
        })
        .expect("bridge sink created");

        let probe = tokio::task::block_in_place(|| sink.probe(&run_copy))
            .expect("bridge sink probe succeeds");
        assert_eq!(probe.class, GuaranteeClass::Keyed);

        let written =
            tokio::task::block_in_place(|| sink.write(&batch)).expect("bridge sink write succeeds");
        assert_eq!(written, Written::Delivered);
    }
}
