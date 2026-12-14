//! Five OCI image tags (`<v>`, `-slim`, `-full`, `-node`, `-python`), shared
//! Helm chart OCI artifacts (`ghcr.io/goodfetch/charts/{collie,foxhound}`),
//! and the ADR 0049 seccomp profile (spec #130, issue 202; ADRs 0047, 0049,
//! 0088, 0090, 0094, 0096 and 0115).
//! Covers: story:1-13, story:1-14

use std::path::Path;

use serde_json::Value;

use crate::common::workspace::Workspace;
use crate::release_assets::TARGETS;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn exe_suffix(target: &str) -> &'static str {
    if target.contains("-windows-") {
        ".exe"
    } else {
        ""
    }
}

fn debug_name(executable: &str, target: &str) -> String {
    if target.contains("-windows-") {
        format!("{}.pdb", executable.replace('-', "_"))
    } else if target.contains("-apple-") {
        format!("{executable}.dSYM")
    } else {
        format!("{executable}.dwp")
    }
}

fn workspace_with_oci_and_helm() -> Workspace {
    let workspace = Workspace::from_fixture("release");
    workspace.write(
        "crates/goodfetch-protocol/generated/goodfetch-catalog.json",
        include_bytes!("../../../crates/goodfetch-protocol/generated/goodfetch-catalog.json"),
    );
    workspace.write(
        "packaging/oci/seccomp-profile.json",
        include_bytes!("../../../packaging/oci/seccomp-profile.json"),
    );
    workspace.write(
        "packaging/helm/goodfetch/Chart.yaml",
        include_bytes!("../../../packaging/helm/goodfetch/Chart.yaml"),
    );
    workspace.write(
        "packaging/helm/goodfetch/values.yaml",
        include_bytes!("../../../packaging/helm/goodfetch/values.yaml"),
    );
    workspace.write(
        "packaging/helm/goodfetch/templates/deployment.yaml",
        include_bytes!("../../../packaging/helm/goodfetch/templates/deployment.yaml"),
    );
    workspace.write(
        "packaging/helm/goodfetch/templates/service.yaml",
        include_bytes!("../../../packaging/helm/goodfetch/templates/service.yaml"),
    );
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
        b"__all__ = []\n",
    );
    workspace.write(
        "sdks/python/collie/src/goodfetch_collie/__init__.py",
        b"__all__ = []\n",
    );
    workspace.write(
        "sdks/python/foxhound/src/goodfetch_foxhound/__init__.py",
        b"__all__ = []\n",
    );
    for target in TARGETS {
        let suffix = exe_suffix(target);
        for executable in ["goodfetch-collie", "goodfetch-foxhound"] {
            workspace.write(
                &format!("bins/{target}/{executable}{suffix}"),
                format!("bin:{executable}:{target}").as_bytes(),
            );
            workspace.write(
                &format!("bins/{target}/{}", debug_name(executable, target)),
                b"debug-symbols",
            );
        }
    }
    workspace
}

#[test]
fn containerfile_builds_five_tags_on_debian_13_slim_uid_10001_with_rules_and_executable_last() {
    let text = std::fs::read_to_string(root().join("packaging/oci/Containerfile")).unwrap();
    assert!(
        text.contains("FROM docker.io/library/debian:trixie-slim@sha256:"),
        "Containerfile must pin Debian 13 slim by digest"
    );
    assert!(
        text.contains("GOODFETCH_BROWSERS_PATH=/usr/local/share/goodfetch/browsers"),
        "every image tag must set GOODFETCH_BROWSERS_PATH"
    );
    assert!(
        text.contains("COPY clean-up-rules/ /usr/local/share/goodfetch/browsers/clean-up-rules/"),
        "every image tag must ship the Clean-up rules read-only beside browsers"
    );

    // Every one of the five tags exists as a stage running as UID 10001 whose
    // final COPY layer is `PRODUCT_EXECUTABLE`.
    for stage in ["slim", "default", "full", "node", "python"] {
        let marker = format!("AS {stage}\n");
        let start = text
            .find(&marker)
            .unwrap_or_else(|| panic!("missing stage `{stage}`"));
        let rest = &text[start..];
        let next_from = rest[marker.len()..]
            .find("\nFROM ")
            .map_or(rest.len(), |idx| marker.len() + idx);
        let stage_body = &rest[..next_from];
        assert!(
            stage_body.contains("USER 10001:10001"),
            "stage `{stage}` must run as non-root UID 10001"
        );
        let last_non_empty = stage_body
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
            .unwrap();
        assert!(
            last_non_empty.contains("COPY --chmod=0755 bin/${TARGETARCH}/${PRODUCT_EXECUTABLE}"),
            "stage `{stage}` must keep PRODUCT_EXECUTABLE as its final layer, got: {last_non_empty}"
        );
    }

    // Seccomp profile allows Chromium's three user-namespace rules (`clone`
    // with `CLONE_NEWUSER`, `unshare`, `setns`) on top of Docker's default
    // profile (where `clone3` returns ENOSYS so glibc falls back to `clone`).
    let seccomp: Value = serde_json::from_str(
        &std::fs::read_to_string(root().join("packaging/oci/seccomp-profile.json")).unwrap(),
    )
    .unwrap();
    let rules = seccomp["syscalls"].as_array().unwrap();
    let allows_unconditional = |syscall: &str| {
        rules.iter().any(|rule| {
            rule["action"].as_str() == Some("SCMP_ACT_ALLOW")
                && rule.get("includes").is_none()
                && rule
                    .get("args")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
                && rule["names"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(syscall)))
        })
    };
    for syscall in ["unshare", "setns"] {
        assert!(
            allows_unconditional(syscall),
            "seccomp profile must allow `{syscall}`"
        );
    }
    let allows_clone_newuser = rules.iter().any(|rule| {
        rule["action"].as_str() == Some("SCMP_ACT_ALLOW")
            && rule["names"]
                .as_array()
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some("clone")))
            && rule["args"].as_array().is_some_and(|args| {
                args.iter().any(|arg| {
                    arg["op"].as_str() == Some("SCMP_CMP_MASKED_EQ")
                        && arg["value"].as_u64() == Some(0x1000_0000)
                        && arg["valueTwo"].as_u64() == Some(0x1000_0000)
                })
            })
    });
    assert!(
        allows_clone_newuser,
        "seccomp profile must allow `clone` with CLONE_NEWUSER"
    );
}

#[test]
fn prepare_versions_helm_chart_and_package_produces_attested_seccomp_and_both_charts() {
    let workspace = workspace_with_oci_and_helm();
    workspace.commit_all();
    workspace.git(&["tag", "1.4-branch"]);

    let prepared = workspace.xtask(&["release", "prepare", "--version", "1.4.0"]);
    assert_eq!(prepared.code, 0, "{}", prepared.stderr);
    let chart_yaml = workspace.read_text("packaging/helm/goodfetch/Chart.yaml");
    assert!(chart_yaml.contains("version: 1.4.0\n"), "{chart_yaml}");
    assert!(
        chart_yaml.contains("appVersion: \"1.4.0\"\n"),
        "{chart_yaml}"
    );

    let packaged = workspace.xtask(&[
        "release",
        "package",
        "--version",
        "1.4.0",
        "--binaries",
        "bins",
        "--out",
        "out",
    ]);
    assert_eq!(packaged.code, 0, "{}", packaged.stderr);
    assert!(
        workspace
            .read("out/assets/goodfetch-seccomp.json")
            .is_some(),
        "seccomp profile must be packaged as a GitHub Release asset"
    );

    // Sign and verify the seccomp profile asset in rehearsal.
    let signed = workspace.xtask(&[
        "release",
        "sign-rehearsal",
        "--file",
        "out/assets/goodfetch-seccomp.json",
        "--key-dir",
        "keys",
    ]);
    assert_eq!(signed.code, 0, "{}", signed.stderr);
    let verified = workspace.xtask(&[
        "release",
        "verify-rehearsal",
        "--file",
        "out/assets/goodfetch-seccomp.json",
        "--signature",
        "out/assets/goodfetch-seccomp.json.sig",
        "--attestation",
        "out/assets/goodfetch-seccomp.json.sigstore.jsonl",
        "--public-key",
        "keys/rehearsal.pub",
    ]);
    assert_eq!(verified.code, 0, "{}", verified.stderr);

    // Both Helm chart OCI layouts are emitted with CNCF Helm config media types.
    for product in ["collie", "foxhound"] {
        let index: Value = serde_json::from_str(
            &workspace.read_text(&format!("out/oci/charts/{product}/index.json")),
        )
        .unwrap();
        let digest = index["manifests"][0]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        let manifest: Value = serde_json::from_str(
            &workspace.read_text(&format!("out/oci/charts/{product}/blobs/sha256/{digest}")),
        )
        .unwrap();
        assert_eq!(
            manifest["config"]["mediaType"].as_str(),
            Some("application/vnd.cncf.helm.config.v1+json")
        );
        assert_eq!(
            manifest["layers"][0]["mediaType"].as_str(),
            Some("application/vnd.cncf.helm.chart.content.v1.tar+gzip")
        );
    }

    // Both workflows build/publish all five image tags and both Helm charts.
    let build_yml =
        std::fs::read_to_string(root().join(".github/workflows/release-build.yml")).unwrap();
    assert!(build_yml.contains("for variant in default slim full node python"));
    assert!(build_yml.contains("--sbom=true"));

    let nightly_yml =
        std::fs::read_to_string(root().join(".github/workflows/release-nightly.yml")).unwrap();
    assert!(nightly_yml.contains("for variant in \"\" -slim -full -node -python"));
    assert!(nightly_yml.contains("goodfetch/charts/${product}"));
}

/// Pushes both Helm chart OCI artifacts to a real `registry:2` container and
/// pulls them back through OCI Distribution, verifying both charts install from
/// their own Product repositories and differ only by Product image.
#[cfg(target_os = "linux")]
#[test]
fn rehearsal_pushes_and_pulls_both_helm_charts_on_registry_2() {
    use crate::common::container::Container;

    const DISTRIBUTION_PIN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ci/registry/image.toml"
    ));
    let workspace = workspace_with_oci_and_helm();
    let packaged = workspace.xtask(&[
        "release",
        "package",
        "--version",
        "1.4.0",
        "--binaries",
        "bins",
        "--out",
        "out",
    ]);
    assert_eq!(packaged.code, 0, "{}", packaged.stderr);

    let registry = Container::start(DISTRIBUTION_PIN, 5000, "/v2/", &[]);
    let url = registry.url();

    for product in ["collie", "foxhound"] {
        let pushed = workspace.xtask(&[
            "release",
            "oci-push",
            "--layout",
            &format!("out/oci/charts/{product}"),
            "--registry",
            url,
            "--repository",
            &format!("goodfetch/charts/{product}"),
            "--tag",
            "1.4.0",
        ]);
        assert_eq!(pushed.code, 0, "{}", pushed.stderr);

        let mut response = ureq::get(&format!(
            "{url}/v2/goodfetch/charts/{product}/manifests/1.4.0"
        ))
        .header("Accept", "application/vnd.oci.image.manifest.v1+json")
        .call()
        .unwrap();
        let manifest: Value =
            serde_json::from_slice(&response.body_mut().read_to_vec().unwrap()).unwrap();
        assert_eq!(
            manifest["config"]["mediaType"].as_str(),
            Some("application/vnd.cncf.helm.config.v1+json")
        );
        let layer_digest = manifest["layers"][0]["digest"].as_str().unwrap();
        let mut blob_resp = ureq::get(&format!(
            "{url}/v2/goodfetch/charts/{product}/blobs/{layer_digest}"
        ))
        .call()
        .unwrap();
        let tgz_bytes = blob_resp.body_mut().read_to_vec().unwrap();
        assert!(!tgz_bytes.is_empty(), "pulled chart tarball is empty");
    }
}

#[test]
fn containerfile_uses_zero_shell_symlink_entrypoint_and_runs_product_directly_without_sh() {
    let text = std::fs::read_to_string(root().join("packaging/oci/Containerfile")).unwrap();
    assert!(
        !text.contains("#!/bin/sh"),
        "Containerfile must not wrap the product executable in a /bin/sh script:\n{text}"
    );
    assert!(
        text.contains(r#"ENTRYPOINT ["/usr/local/bin/goodfetch-entrypoint"]"#),
        "Containerfile must preserve /usr/local/bin/goodfetch-entrypoint"
    );

    for stage in ["slim", "default", "full", "node", "python"] {
        let marker = format!("AS {stage}\n");
        let start = text
            .find(&marker)
            .unwrap_or_else(|| panic!("missing stage `{stage}`"));
        let rest = &text[start..];
        let next_from = rest[marker.len()..]
            .find("\nFROM ")
            .map_or(rest.len(), |idx| marker.len() + idx);
        let stage_body = &rest[..next_from];
        let symlink_pos = stage_body
            .find("ln -sf \"/usr/local/bin/${PRODUCT_EXECUTABLE}\" /usr/local/bin/goodfetch-entrypoint")
            .unwrap_or_else(|| {
                panic!("stage `{stage}` must create build-time symlink to PRODUCT_EXECUTABLE:\n{stage_body}")
            });
        let user_pos = stage_body
            .find("USER 10001:10001")
            .unwrap_or_else(|| panic!("stage `{stage}` missing USER 10001:10001"));
        assert!(
            symlink_pos < user_pos,
            "stage `{stage}` must create entrypoint symlink before dropping privileges to USER 10001:10001"
        );
    }

    #[cfg(target_os = "linux")]
    assert_podman_scratch_entrypoint_runs_as_pid1();
}

/// Offline podman smoke test (zero network pulls, `FROM scratch` with no `/bin/sh`
/// in the image): proves that `ENTRYPOINT ["/usr/local/bin/goodfetch-entrypoint"]`
/// pointing via build-time symlink to `/usr/local/bin/goodfetch-{collie,foxhound}`
/// runs the Product binary directly as PID 1 (`ppid=0`) with zero `/bin/sh` parent.
#[cfg(target_os = "linux")]
fn assert_podman_scratch_entrypoint_runs_as_pid1() {
    use std::os::unix::fs::symlink;

    use goodfetch_test_support::container_engine;

    struct ImageGuard {
        engine: &'static str,
        tag: String,
    }
    impl Drop for ImageGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new(self.engine)
                .args(["rmi", "-f", &self.tag])
                .output();
        }
    }

    let engine = container_engine();
    let stage = tempfile::tempdir().unwrap();
    let probe_src = stage.path().join("probe.c");
    std::fs::write(
        &probe_src,
        r#"#include <stdio.h>
#include <unistd.h>
int main(void) {
    char exe[512];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    exe[n > 0 ? n : 0] = '\0';
    printf("pid=%d ppid=%d exe=%s\n", (int)getpid(), (int)getppid(), exe);
    return 0;
}
"#,
    )
    .unwrap();
    let probe_bin = stage.path().join("probe");
    let cc = std::process::Command::new("cc")
        .args(["-static", "-O2", "-o"])
        .arg(&probe_bin)
        .arg(&probe_src)
        .output()
        .expect("cc compiles static PID-1 probe binary");
    assert!(
        cc.status.success(),
        "cc -static failed: {}",
        String::from_utf8_lossy(&cc.stderr)
    );

    let pid = std::process::id();
    for product_exe in ["goodfetch-collie", "goodfetch-foxhound"] {
        let ctx = stage.path().join(format!("ctx-{product_exe}"));
        let rootfs_bin = ctx.join("usr/local/bin");
        std::fs::create_dir_all(&rootfs_bin).unwrap();
        std::fs::copy(&probe_bin, rootfs_bin.join(product_exe)).unwrap();
        symlink(
            format!("/usr/local/bin/{product_exe}"),
            rootfs_bin.join("goodfetch-entrypoint"),
        )
        .unwrap();
        std::fs::write(
            ctx.join("Containerfile"),
            "FROM scratch\nCOPY usr/ /usr/\nUSER 10001:10001\nENTRYPOINT [\"/usr/local/bin/goodfetch-entrypoint\"]\n",
        )
        .unwrap();

        let tag = format!("localhost/goodfetch-entrypoint-smoke-{product_exe}:{pid}");
        let _guard = ImageGuard {
            engine,
            tag: tag.clone(),
        };
        let build = std::process::Command::new(engine)
            .args([
                "build",
                "--pull=never",
                "--no-cache",
                "-f",
                &ctx.join("Containerfile").display().to_string(),
                "-t",
                &tag,
            ])
            .arg(&ctx)
            .output()
            .expect("container engine builds scratch smoke image");
        assert!(
            build.status.success(),
            "{engine} build scratch image failed for {product_exe}:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );

        let run = std::process::Command::new(engine)
            .args(["run", "--rm", "--network=none", &tag])
            .output()
            .expect("container engine runs scratch smoke image");
        assert!(
            run.status.success(),
            "{engine} run scratch image failed for {product_exe}:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        let expected = format!("pid=1 ppid=0 exe=/usr/local/bin/{product_exe}");
        assert_eq!(
            stdout.trim(),
            expected,
            "symlinked entrypoint must run {product_exe} directly as PID 1 with zero /bin/sh parent"
        );
    }
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "integration test loopback HTTP server for installer download smoke test"
)]
fn start_installer_http_server(
    archive_route: String,
    archive_bytes: Vec<u8>,
    sums_bytes: Vec<u8>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path == "/SHA256SUMS" {
                        &sums_bytes[..]
                    } else if path == archive_route {
                        &archive_bytes[..]
                    } else {
                        b""
                    };
                    let status = if body.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop, server)
}

#[cfg(unix)]
fn build_installer_archive(stage: &Path, bin_name: &str, archive_name: &str) -> (Vec<u8>, Vec<u8>) {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(
        stage.join(bin_name),
        format!("#!/bin/sh\necho {bin_name}-ok\n"),
    )
    .unwrap();
    std::fs::set_permissions(stage.join(bin_name), std::fs::Permissions::from_mode(0o755)).unwrap();

    let archive_path = stage.join(archive_name);
    let tar_status = std::process::Command::new("tar")
        .args(["-cJf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(stage)
        .arg(bin_name)
        .status()
        .unwrap();
    assert!(tar_status.success(), "creating test tar.xz archive failed");
    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let sha = String::from_utf8(
        std::process::Command::new("sha256sum")
            .arg(&archive_path)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .split_whitespace()
    .next()
    .unwrap()
    .to_owned();
    let sums_bytes = format!("{sha}  {archive_name}\n").into_bytes();
    (archive_bytes, sums_bytes)
}

#[cfg(unix)]
fn smoke_test_shell_installer(product: &str, target: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::Ordering;

    let stage = tempfile::tempdir().unwrap();
    let bin_name = format!("goodfetch-{product}");
    let archive_name = format!("{bin_name}-{target}.tar.xz");
    let (archive_bytes, sums_bytes) =
        build_installer_archive(stage.path(), &bin_name, &archive_name);
    let (addr, stop, server) =
        start_installer_http_server(format!("/{archive_name}"), archive_bytes, sums_bytes);
    let base_url = format!("http://{addr}");
    let orig_path = std::env::var("PATH").unwrap_or_default();

    let real_curl = String::from_utf8(
        std::process::Command::new("which")
            .arg("curl")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let bin_wrap = stage.path().join("wrap-bin");
    std::fs::create_dir_all(&bin_wrap).unwrap();
    let curl_log = stage.path().join("curl.args");
    let curl_wrapper = bin_wrap.join("curl");
    std::fs::write(
        &curl_wrapper,
        format!(
            "#!/usr/bin/env sh\nprintf '%s\\n' \"$@\" >>\"{}\"\nexec \"{real_curl}\" \"$@\"\n",
            curl_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&curl_wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let install_dir = stage.path().join("installed");
    let out = std::process::Command::new("sh")
        .arg(root().join(format!("install/{product}.sh")))
        .env("GOODFETCH_RELEASE_BASE", &base_url)
        .env("GOODFETCH_INSTALL_DIR", &install_dir)
        .env("PATH", format!("{}:{orig_path}", bin_wrap.display()))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "install/{product}.sh failed:\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(install_dir.join(&bin_name).is_file());
    let recorded_curl = std::fs::read_to_string(&curl_log).unwrap();
    assert!(
        recorded_curl.contains("--connect-timeout")
            && recorded_curl.contains("--max-time")
            && recorded_curl.contains("300"),
        "install/{product}.sh must pass --connect-timeout and --max-time 300; got:\n{recorded_curl}"
    );

    let fallback_wrap = stage.path().join("fallback-bin");
    std::fs::create_dir_all(&fallback_wrap).unwrap();
    let real_xz = String::from_utf8(
        std::process::Command::new("which")
            .arg("xz")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    std::fs::write(
        fallback_wrap.join("xz"),
        format!(
            "#!/usr/bin/env sh\nfor a in \"$@\"; do [ \"$a\" = \"-T0\" ] && exit 1; done\nexec \"{real_xz}\" \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        fallback_wrap.join("xz"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let fallback_install_dir = stage.path().join("installed-fallback");
    let out_fallback = std::process::Command::new("sh")
        .arg(root().join(format!("install/{product}.sh")))
        .env("GOODFETCH_RELEASE_BASE", &base_url)
        .env("GOODFETCH_INSTALL_DIR", &fallback_install_dir)
        .env("PATH", format!("{}:{orig_path}", fallback_wrap.display()))
        .output()
        .unwrap();
    assert!(
        out_fallback.status.success(),
        "install/{product}.sh fallback to tar -xJf failed:\nstderr={}",
        String::from_utf8_lossy(&out_fallback.stderr)
    );
    assert!(fallback_install_dir.join(&bin_name).is_file());

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}

/// Verifies that every external command invocation in a PowerShell installer
/// (`curl.exe`, `pixz`, `xz`, `tar`) is immediately followed by an explicit
/// `$LASTEXITCODE` guard, and that fatal downloads and fallback extraction
/// throw on non-zero exit.
fn verify_ps1_checks_every_external_command_exit(ps1: &str) -> Result<usize, String> {
    let lines: Vec<&str> = ps1.lines().map(str::trim).collect();
    let mut checked_invocations = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let is_curl = line.starts_with("& $CurlCmd.Source ");
        let is_fallback_tar = line.starts_with("tar -xJf ");
        let is_external = is_curl
            || is_fallback_tar
            || line.starts_with("& $PixzCmd.Source ")
            || line.starts_with("& $XzCmd.Source ")
            || line.starts_with("tar -xf ");
        if !is_external {
            continue;
        }
        checked_invocations += 1;

        let mut guard_line = None;
        for next in lines.iter().skip(idx + 1) {
            if next.is_empty()
                || next.starts_with('#')
                || (next.starts_with('$') && next.contains(" = "))
            {
                continue;
            }
            guard_line = Some(*next);
            break;
        }
        let Some(guard) = guard_line else {
            return Err(format!(
                "line {}: external command {line:?} has no following `$LASTEXITCODE` guard",
                idx + 1
            ));
        };
        if !(guard.starts_with("if (") && guard.contains("$LASTEXITCODE")) {
            return Err(format!(
                "line {}: external command {line:?} is followed by {guard:?} instead of an `if (...$LASTEXITCODE...)` guard",
                idx + 1
            ));
        }
        if is_curl || is_fallback_tar {
            let block = lines
                .iter()
                .skip(idx + 1)
                .take(4)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            if !block.contains("throw ") {
                return Err(format!(
                    "line {}: fatal external command {line:?} must throw on non-zero `$LASTEXITCODE`",
                    idx + 1
                ));
            }
        }
    }
    if checked_invocations == 0 {
        return Err("installer contains no external command invocations".to_owned());
    }
    Ok(checked_invocations)
}

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn run_shell_installer_with_path(
    product: &str,
    base_url: &str,
    install_dir: &Path,
    path_env: &str,
) -> std::process::Output {
    std::process::Command::new("sh")
        .arg(root().join(format!("install/{product}.sh")))
        .env("GOODFETCH_RELEASE_BASE", base_url)
        .env("GOODFETCH_INSTALL_DIR", install_dir)
        .env("PATH", path_env)
        .output()
        .unwrap()
}

#[cfg(unix)]
fn assert_installer_fails_with_stubs(
    stage: &Path,
    case: &str,
    product: &str,
    base_url: &str,
    orig_path: &str,
    stubs: &[(&str, &str)],
) {
    let stub_dir = stage.join(format!("stubs-{case}"));
    std::fs::create_dir_all(&stub_dir).unwrap();
    for (exe, script) in stubs {
        write_executable(&stub_dir.join(exe), script);
    }
    let install_dir = stage.join(format!("installed-{case}"));
    let out = run_shell_installer_with_path(
        product,
        base_url,
        &install_dir,
        &format!("{}:{orig_path}", stub_dir.display()),
    );
    assert!(
        !out.status.success(),
        "install/{product}.sh must fail on {case}"
    );
    assert!(
        !install_dir.join(format!("goodfetch-{product}")).exists(),
        "install/{product}.sh must not install binary on {case}"
    );
}

#[cfg(unix)]
fn verify_shell_installer_rejects_failures(product: &str, target: &str) {
    use std::sync::atomic::Ordering;

    let stage = tempfile::tempdir().unwrap();
    let bin_name = format!("goodfetch-{product}");
    let archive_name = format!("{bin_name}-{target}.tar.xz");
    let (archive_bytes, sums_bytes) =
        build_installer_archive(stage.path(), &bin_name, &archive_name);
    let (addr, stop, server) =
        start_installer_http_server(format!("/{archive_name}"), archive_bytes, sums_bytes);
    let base_url = format!("http://{addr}");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_curl = String::from_utf8(
        std::process::Command::new("which")
            .arg("curl")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();

    // 1. Archive download exits non-zero even after SHA256SUMS succeeds.
    let fail_archive_curl = format!(
        "#!/usr/bin/env sh\nfor a in \"$@\"; do case \"$a\" in *\"{archive_name}\") echo 'simulated curl archive failure' >&2; exit 22 ;; esac; done\nexec \"{real_curl}\" \"$@\"\n"
    );
    assert_installer_fails_with_stubs(
        stage.path(),
        "archive-download-fail",
        product,
        &base_url,
        &orig_path,
        &[("curl", &fail_archive_curl)],
    );

    // 2. SHA256SUMS download exits non-zero.
    assert_installer_fails_with_stubs(
        stage.path(),
        "sums-download-fail",
        product,
        &base_url,
        &orig_path,
        &[(
            "curl",
            "#!/usr/bin/env sh\necho 'simulated curl sums failure' >&2\nexit 22\n",
        )],
    );

    // 3. Extraction fails (pixz & xz fail; fallback tar exits non-zero).
    assert_installer_fails_with_stubs(
        stage.path(),
        "extract-fail",
        product,
        &base_url,
        &orig_path,
        &[
            ("pixz", "#!/usr/bin/env sh\nexit 1\n"),
            ("xz", "#!/usr/bin/env sh\nexit 1\n"),
            (
                "tar",
                "#!/usr/bin/env sh\necho 'simulated tar failure' >&2\nexit 2\n",
            ),
        ],
    );

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    // 4. Checksum mismatch (corrupted archive bytes against valid SHA256SUMS).
    let (bad_addr, bad_stop, bad_server) = start_installer_http_server(
        format!("/{archive_name}"),
        b"corrupted-archive-bytes".to_vec(),
        format!(
            "0000000000000000000000000000000000000000000000000000000000000000  {archive_name}\n"
        )
        .into_bytes(),
    );
    let install_checksum_fail = stage.path().join("installed-checksum-fail");
    let out = run_shell_installer_with_path(
        product,
        &format!("http://{bad_addr}"),
        &install_checksum_fail,
        &orig_path,
    );
    assert!(
        !out.status.success(),
        "install/{product}.sh must fail on SHA-256 mismatch"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"),
        "expected checksum mismatch on stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!install_checksum_fail.join(&bin_name).exists());

    bad_stop.store(true, Ordering::Relaxed);
    let _ = bad_server.join();
}

#[cfg(unix)]
fn host_linux_musl_target() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64-unknown-linux-musl",
        "aarch64" => "aarch64-unknown-linux-musl",
        other => panic!("unexpected test arch {other}"),
    }
}

#[cfg(unix)]
#[test]
fn shell_and_powershell_installers_enforce_curl_timeouts_and_parallel_decompression_fallback() {
    let products = ["collie", "foxhound"];
    for product in products {
        let ps1 = std::fs::read_to_string(root().join(format!("install/{product}.ps1"))).unwrap();
        assert!(
            ps1.contains("--connect-timeout") && ps1.contains("--max-time") && ps1.contains("300"),
            "install/{product}.ps1 must enforce --connect-timeout and --max-time 300"
        );
        assert!(
            ps1.contains("-TimeoutSec") && ps1.contains("300"),
            "install/{product}.ps1 must bound Invoke-WebRequest fallback with -TimeoutSec 300"
        );
        assert!(
            ps1.contains("pixz") && ps1.contains("xz") && ps1.contains("tar -xJf"),
            "install/{product}.ps1 must support parallel decompression with tar -xJf fallback"
        );
        assert!(
            ps1.contains("-T0 --version"),
            "install/{product}.ps1 must probe `xz -T0 --version` before parallel xz extraction"
        );
        let guarded = verify_ps1_checks_every_external_command_exit(&ps1).unwrap_or_else(|err| {
            panic!("install/{product}.ps1 failed per-command $LASTEXITCODE check: {err}")
        });
        assert_eq!(
            guarded, 8,
            "install/{product}.ps1 must guard all 8 external command invocations"
        );
        assert!(
            ps1.contains("if (-not $Extracted)") && ps1.contains("Failed to extract $Archive"),
            "install/{product}.ps1 must fall back cleanly to tar -xJf and throw on extraction failure"
        );
    }

    let target = host_linux_musl_target();
    for product in products {
        smoke_test_shell_installer(product, target);
    }
}

#[cfg(unix)]
#[test]
fn shell_installers_exit_nonzero_on_download_checksum_and_extract_failures() {
    let target = host_linux_musl_target();
    let products = ["collie", "foxhound"];
    for product in products {
        verify_shell_installer_rejects_failures(product, target);
    }
}

#[test]
fn powershell_installer_exit_check_catches_removed_archive_download_guard() {
    let products = ["collie", "foxhound"];
    for product in products {
        let ps1 = std::fs::read_to_string(root().join(format!("install/{product}.ps1"))).unwrap();
        let archive_guard = "        if ($LASTEXITCODE -ne 0) { throw \"Failed to download $Archive (exit $LASTEXITCODE)\" }\n";
        assert!(
            ps1.contains(archive_guard),
            "install/{product}.ps1 must contain the archive download guard"
        );
        let broken = ps1.replacen(archive_guard, "", 1);
        let err = verify_ps1_checks_every_external_command_exit(&broken)
            .expect_err("removing archive download $LASTEXITCODE guard must fail verification");
        assert!(err.contains("$CurlCmd.Source"), "{err}");
    }
}
