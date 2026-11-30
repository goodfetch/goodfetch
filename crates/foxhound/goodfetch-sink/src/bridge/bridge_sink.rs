//! Linux rootless Podman confinement probes and rootful-runtime refusal tests
//! (ADRs 0026, 0033, 0067 and 0127; issue 1134). Kept inside `bridge` so
//! `launcher` internals and `detect_runtime_with` stay `pub(crate)` and
//! production `ContainerInvocation` carries no test-only `--entrypoint` field.
#![expect(
    clippy::disallowed_methods,
    reason = "Linux container probes run rootless Podman and inspect namespaces on the real OS"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use goodfetch_engine::mask::Masks;
use goodfetch_engine::plugin_host::process::{Ended, PluginProcess};
use goodfetch_protocol::plugin::CONFINEMENT_UNAVAILABLE;
use tokio::io::AsyncReadExt as _;

use super::launcher::{
    ContainerInvocation, ContainerRuntime, HostOs, ReadOnlyMount, RuntimeCandidate, RuntimeKind,
    build_run_args, detect_runtime,
};
use super::{BridgeSink, ImageRef};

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
        let repo = pin["repository"].as_str().expect("image.toml repository");
        let digest = pin["digest"].as_str().expect("image.toml digest");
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

async fn require_rootless_podman() -> ContainerRuntime {
    let candidates = vec![RuntimeCandidate {
        kind: RuntimeKind::Podman,
        program: PathBuf::from("podman"),
    }];
    detect_runtime(&candidates, HostOs::Linux, &Masks::default())
        .await
        .expect("rootless Podman must be available on this Linux host")
}

/// Runs `script` inside `image` with the exact confinement flags
/// `build_run_args` generates, splicing `--entrypoint /bin/sh` immediately
/// before the image solely inside this test helper.
async fn run_sh_probe(
    runtime: &ContainerRuntime,
    image: &ImageRef,
    config_file: PathBuf,
    script: &str,
) -> (bool, String, String) {
    let dir = config_file
        .parent()
        .expect("config file has parent dir")
        .to_path_buf();
    let invocation = ContainerInvocation {
        image: image.as_str().to_owned(),
        mounts: vec![ReadOnlyMount {
            source: config_file,
            destination: "/goodfetch/config.json".to_owned(),
        }],
        container_args: vec!["-c".to_owned(), script.to_owned()],
        offline: true,
    };
    let mut args = build_run_args(&invocation);
    let image_pos = args
        .iter()
        .position(|arg| arg == image.as_str())
        .expect("build_run_args includes image");
    args.splice(
        image_pos..image_pos,
        ["--entrypoint".to_owned(), "/bin/sh".to_owned()],
    );

    let mut command = tokio::process::Command::new(&runtime.program);
    command.args(&args);
    let (mut process, mut pipes) =
        PluginProcess::start_command(command, dir, runtime.program.clone()).expect("start probe");
    drop(pipes.stdin);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (o, e) = tokio::join!(
        pipes.stdout.read_to_end(&mut stdout),
        pipes.stderr.read_to_end(&mut stderr),
    );
    o.expect("read probe stdout");
    e.expect("read probe stderr");
    let ended = process.ended().await.expect("probe process exit");
    let ok = matches!(ended, Ended::Exited(Some(0)));
    (
        ok,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

fn write_probe_config(dir: &Path) -> PathBuf {
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{"probe":"ok"}"#).expect("write probe config");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
        .expect("chmod probe config");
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

    let invocation = ContainerInvocation {
        image: image.as_str().to_owned(),
        mounts: vec![ReadOnlyMount {
            source: cfg.clone(),
            destination: "/goodfetch/config.json".to_owned(),
        }],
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
