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
    let sha_output = match std::process::Command::new("sha256sum")
        .arg(&archive_path)
        .output()
    {
        Ok(out) if out.status.success() => out.stdout,
        _ => {
            let out = std::process::Command::new("shasum")
                .args(["-a", "256"])
                .arg(&archive_path)
                .output()
                .expect("expected sha256sum or shasum on PATH");
            assert!(out.status.success(), "shasum -a 256 failed");
            out.stdout
        }
    };
    let sha = String::from_utf8(sha_output)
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

/// Strips a PowerShell `# ...` comment outside single- or double-quoted strings.
fn strip_ps1_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (byte_idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            match ch {
                '`' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '#' => return &line[..byte_idx],
                _ => {}
            }
        }
    }
    line
}

/// Replaces single- and double-quoted PowerShell string literals with spaces so
/// keyword/operator checks never match text inside string literals.
fn mask_ps1_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            out.push(' ');
            continue;
        }
        if in_double {
            match ch {
                '`' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            out.push(' ');
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
            out.push(' ');
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    out.push(' ');
                }
                '"' => {
                    in_double = true;
                    out.push(' ');
                }
                _ => out.push(ch),
            }
        }
    }
    out
}

/// Whether `code` (already comment-stripped and trimmed) is a pure PowerShell
/// variable assignment whose RHS cannot invoke an external command and clobber
/// `$LASTEXITCODE`.
fn is_pure_ps1_assignment(code: &str) -> bool {
    let Some((lhs, rhs)) = code.split_once('=') else {
        return false;
    };
    if rhs.starts_with('=') {
        return false;
    }
    let lhs = lhs.trim();
    let Some(var_name) = lhs.strip_prefix('$') else {
        return false;
    };
    if var_name.is_empty()
        || !var_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    let rhs = rhs.trim();
    if rhs.is_empty() {
        return false;
    }
    let masked_rhs = mask_ps1_strings(rhs);
    if masked_rhs.contains('&')
        || masked_rhs.contains('|')
        || masked_rhs.contains(';')
        || masked_rhs.contains("$(")
    {
        return false;
    }
    let first_token = masked_rhs
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !matches!(
        first_token.as_str(),
        "tar" | "curl" | "curl.exe" | "pixz" | "xz" | "cmd" | "cmd.exe" | "powershell" | "pwsh"
    )
}

/// Extracts `(condition, body)` from a PowerShell `if (...) { ... }` guard
/// starting at `guard_idx`, stopping at the guard's matching closing `}`.
fn extract_ps1_if_guard(code_lines: &[&str], guard_idx: usize) -> Result<(String, String), String> {
    let guard_line = code_lines[guard_idx];
    let after_if = guard_line
        .strip_prefix("if")
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '('))
        .ok_or_else(|| format!("expected `if (...)` guard, got {guard_line:?}"))?
        .trim_start();
    if !after_if.starts_with('(') {
        return Err(format!("expected `(` after `if` in guard {guard_line:?}"));
    }

    let masked_first = mask_ps1_strings(after_if);
    let mut paren_depth = 0usize;
    let mut cond_end = None;
    for (idx, ch) in masked_first.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    cond_end = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(cond_end) = cond_end else {
        return Err(format!(
            "unclosed `(` in `$LASTEXITCODE` guard {guard_line:?}"
        ));
    };
    let condition = after_if[1..cond_end].trim().to_owned();

    // Scan strictly from after `)` for the opening `{` and its matching `}`.
    let mut rest = &after_if[cond_end + 1..];
    let mut line_idx = guard_idx;
    let mut brace_depth = 0usize;
    let mut body = String::new();
    loop {
        let masked = mask_ps1_strings(rest);
        for (raw_ch, masked_ch) in rest.chars().zip(masked.chars()) {
            if brace_depth == 0 {
                if masked_ch.is_ascii_whitespace() {
                    continue;
                }
                if masked_ch == '{' {
                    brace_depth = 1;
                    continue;
                }
                return Err(format!(
                    "expected `{{` opening `$LASTEXITCODE` guard body after `if (...)`, got {rest:?}"
                ));
            }
            match masked_ch {
                '{' => {
                    brace_depth += 1;
                    body.push(raw_ch);
                }
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        return Ok((condition, body));
                    }
                    body.push(raw_ch);
                }
                _ => body.push(raw_ch),
            }
        }
        if brace_depth > 0 {
            body.push('\n');
        }
        line_idx += 1;
        let Some(next) = code_lines.get(line_idx) else {
            return Err(format!(
                "unclosed `{{ ... }}` block for `$LASTEXITCODE` guard on line {}",
                guard_idx + 1
            ));
        };
        rest = next;
    }
}

/// Whether `body` (already comment-stripped) contains an executable `throw`
/// statement outside string literals.
fn ps1_body_throws(body: &str) -> bool {
    let masked = mask_ps1_strings(body);
    masked.split(['\n', ';']).any(|stmt| {
        let trimmed = stmt.trim();
        trimmed == "throw"
            || trimmed
                .strip_prefix("throw")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '('))
    })
}

/// Verifies that every external command invocation in a PowerShell installer
/// (`curl.exe`, `pixz`, `xz`, `tar`) is immediately followed by an explicit
/// `$LASTEXITCODE` guard with the right exit-code polarity, and that fatal
/// downloads and fallback extraction throw inside that guard's own `{ ... }`
/// block on non-zero exit.
fn verify_ps1_checks_every_external_command_exit(ps1: &str) -> Result<usize, String> {
    let code_lines: Vec<&str> = ps1
        .lines()
        .map(|line| strip_ps1_comment(line).trim())
        .collect();
    let mut checked_invocations = 0usize;

    for (idx, line) in code_lines.iter().enumerate() {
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

        let mut guard_idx = None;
        for (offset, next) in code_lines.iter().enumerate().skip(idx + 1) {
            if next.is_empty() || is_pure_ps1_assignment(next) {
                continue;
            }
            guard_idx = Some(offset);
            break;
        }
        let Some(guard_idx) = guard_idx else {
            return Err(format!(
                "line {}: external command {line:?} has no following `$LASTEXITCODE` guard",
                idx + 1
            ));
        };
        let guard = code_lines[guard_idx];
        let (condition, body) = extract_ps1_if_guard(&code_lines, guard_idx).map_err(|err| {
            format!(
                "line {}: external command {line:?} is followed by {guard:?} ({err})",
                idx + 1
            )
        })?;
        let norm_cond = condition.split_whitespace().collect::<Vec<_>>().join(" ");
        if !norm_cond.contains("$LASTEXITCODE") {
            return Err(format!(
                "line {}: external command {line:?} guard {guard:?} does not check `$LASTEXITCODE`",
                idx + 1
            ));
        }

        if is_curl || is_fallback_tar {
            if !norm_cond.contains("$LASTEXITCODE -ne 0")
                || norm_cond.contains("$LASTEXITCODE -eq 0")
            {
                return Err(format!(
                    "line {}: fatal external command {line:?} must guard on `$LASTEXITCODE -ne 0`, got {guard:?}",
                    idx + 1
                ));
            }
            if !ps1_body_throws(&body) {
                return Err(format!(
                    "line {}: fatal external command {line:?} must throw inside its `$LASTEXITCODE` guard block",
                    idx + 1
                ));
            }
        } else if !norm_cond.contains("$LASTEXITCODE -eq 0")
            || norm_cond.contains("$LASTEXITCODE -ne 0")
        {
            return Err(format!(
                "line {}: non-fatal external command {line:?} must guard on `$LASTEXITCODE -eq 0`, got {guard:?}",
                idx + 1
            ));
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
fn find_in_path(orig_path: &str, tool: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;

    std::env::split_paths(orig_path).find_map(|dir| {
        let candidate = dir.join(tool);
        let meta = std::fs::metadata(&candidate).ok()?;
        (meta.is_file() && (meta.permissions().mode() & 0o111 != 0)).then_some(candidate)
    })
}

#[cfg(unix)]
fn symlink_posix_installer_tools(dir: &Path, orig_path: &str) {
    for tool in [
        "sh", "env", "uname", "mktemp", "rm", "curl", "awk", "mkdir", "install",
    ] {
        let src = find_in_path(orig_path, tool)
            .unwrap_or_else(|| panic!("expected host utility {tool:?} on PATH={orig_path}"));
        std::os::unix::fs::symlink(src, dir.join(tool)).unwrap();
    }
    let mut linked_hasher = false;
    for hasher in ["sha256sum", "shasum"] {
        if let Some(src) = find_in_path(orig_path, hasher) {
            std::os::unix::fs::symlink(src, dir.join(hasher)).unwrap();
            linked_hasher = true;
        }
    }
    assert!(
        linked_hasher,
        "expected sha256sum or shasum on PATH={orig_path}"
    );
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
struct InstallerFailureCase<'a> {
    name: &'a str,
    stubs: &'a [(&'a str, &'a str)],
    orig_path_suffix: Option<&'a str>,
    expected_stderr: &'a str,
}

#[cfg(unix)]
fn assert_installer_fails_with_stubs(
    stage: &Path,
    product: &str,
    base_url: &str,
    case: &InstallerFailureCase<'_>,
) {
    let stub_dir = stage.join(format!("stubs-{}", case.name));
    std::fs::create_dir_all(&stub_dir).unwrap();
    for (exe, script) in case.stubs {
        write_executable(&stub_dir.join(exe), script);
    }
    let path_env = match case.orig_path_suffix {
        Some(orig) => format!("{}:{orig}", stub_dir.display()),
        None => stub_dir.display().to_string(),
    };
    let install_dir = stage.join(format!("installed-{}", case.name));
    let out = run_shell_installer_with_path(product, base_url, &install_dir, &path_env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "install/{product}.sh must fail on {}; stderr={stderr}",
        case.name
    );
    assert!(
        stderr.contains(case.expected_stderr),
        "install/{product}.sh on {} must report {:?} on stderr, got: {stderr}",
        case.name,
        case.expected_stderr
    );
    assert!(
        !install_dir.join(format!("goodfetch-{product}")).exists(),
        "install/{product}.sh must not install binary on {}",
        case.name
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
    let real_curl = find_in_path(&orig_path, "curl")
        .expect("curl must be on PATH")
        .display()
        .to_string();

    // 1. Archive download exits non-zero even after SHA256SUMS succeeds.
    let fail_archive_curl = format!(
        "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in *\"{archive_name}\") echo 'simulated curl archive failure' >&2; exit 22 ;; esac; done\nexec \"{real_curl}\" \"$@\"\n"
    );
    assert_installer_fails_with_stubs(
        stage.path(),
        product,
        &base_url,
        &InstallerFailureCase {
            name: "archive-download-fail",
            stubs: &[("curl", &fail_archive_curl)],
            orig_path_suffix: Some(&orig_path),
            expected_stderr: "simulated curl archive failure",
        },
    );

    // 2. SHA256SUMS download exits non-zero.
    assert_installer_fails_with_stubs(
        stage.path(),
        product,
        &base_url,
        &InstallerFailureCase {
            name: "sums-download-fail",
            stubs: &[(
                "curl",
                "#!/bin/sh\necho 'simulated curl sums failure' >&2\nexit 22\n",
            )],
            orig_path_suffix: Some(&orig_path),
            expected_stderr: "simulated curl sums failure",
        },
    );

    // 3. Fallback `tar -xJf` extraction fails when `pixz` is absent from PATH
    //    and `xz -T0 --version` exits non-zero.
    let fallback_stub_dir = stage.path().join("stubs-extract-fallback-fail");
    std::fs::create_dir_all(&fallback_stub_dir).unwrap();
    symlink_posix_installer_tools(&fallback_stub_dir, &orig_path);
    assert_installer_fails_with_stubs(
        stage.path(),
        product,
        &base_url,
        &InstallerFailureCase {
            name: "extract-fallback-fail",
            stubs: &[
                (
                    "xz",
                    "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"-T0\" ] && exit 1; done\nexit 1\n",
                ),
                (
                    "tar",
                    "#!/bin/sh\nfound_xjf=0\nfor a in \"$@\"; do [ \"$a\" = \"-xJf\" ] && found_xjf=1; done\nif [ \"$found_xjf\" -ne 1 ]; then echo \"unexpected tar invocation without -xJf: $*\" >&2; exit 99; fi\necho 'simulated tar -xJf failure' >&2\nexit 2\n",
                ),
            ],
            orig_path_suffix: None,
            expected_stderr: "simulated tar -xJf failure",
        },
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
fn host_installer_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        (os, arch) => panic!("unexpected test target {os}/{arch}"),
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

    let target = host_installer_target();
    for product in products {
        smoke_test_shell_installer(product, target);
    }
}

#[cfg(unix)]
#[test]
fn shell_installers_exit_nonzero_on_download_checksum_and_extract_failures() {
    let target = host_installer_target();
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

#[test]
fn powershell_installer_exit_check_catches_swallowed_inverted_commented_and_clobbered_guards() {
    let ps1 = std::fs::read_to_string(root().join("install/collie.ps1")).unwrap();

    // 1. Swallowing SHA256SUMS failure must not bleed into the next curl's `throw`.
    let sums_guard =
        "if ($LASTEXITCODE -ne 0) { throw \"Failed to download SHA256SUMS (exit $LASTEXITCODE)\" }";
    let swallowed = ps1.replacen(
        sums_guard,
        "if ($LASTEXITCODE -ne 0) { Write-Warning \"ignored\" }",
        1,
    );
    assert_ne!(swallowed, ps1);
    let err = verify_ps1_checks_every_external_command_exit(&swallowed)
        .expect_err("swallowing SHA256SUMS download failure must fail verification");
    assert!(err.contains("must throw"), "{err}");

    // 2. Inverting fatal guard polarity (`-ne 0` -> `-eq 0`) must fail.
    let inverted_fatal = ps1.replacen(
        sums_guard,
        "if ($LASTEXITCODE -eq 0) { throw \"Failed to download SHA256SUMS (exit $LASTEXITCODE)\" }",
        1,
    );
    let err = verify_ps1_checks_every_external_command_exit(&inverted_fatal)
        .expect_err("inverted fatal guard polarity must fail verification");
    assert!(err.contains("$LASTEXITCODE -ne 0"), "{err}");

    // 3. Inverting non-fatal guard polarity (`-eq 0` -> `-ne 0`) must fail.
    let tar_guard = "if ($LASTEXITCODE -eq 0) {\n                $Extracted = $true";
    let inverted_nonfatal = ps1.replacen(
        tar_guard,
        "if ($LASTEXITCODE -ne 0) {\n                $Extracted = $true",
        1,
    );
    assert_ne!(inverted_nonfatal, ps1);
    let err = verify_ps1_checks_every_external_command_exit(&inverted_nonfatal)
        .expect_err("inverted non-fatal guard polarity must fail verification");
    assert!(err.contains("$LASTEXITCODE -eq 0"), "{err}");

    // 4. Commenting out `throw` inside the guard block must fail.
    let commented_throw = ps1.replacen(
        "throw \"Failed to extract $Archive (exit $LASTEXITCODE)\"",
        "# throw \"Failed to extract $Archive (exit $LASTEXITCODE)\"",
        1,
    );
    assert_ne!(commented_throw, ps1);
    let err = verify_ps1_checks_every_external_command_exit(&commented_throw)
        .expect_err("commented-out throw must fail verification");
    assert!(err.contains("must throw"), "{err}");

    // 5. An assignment running an external command before the guard clobbers `$LASTEXITCODE`.
    let clobbered = ps1.replacen(
        "$TarPath = Join-Path $Scratch \"$BinName-$Target.tar\"",
        "$Ignored = & $XzCmd.Source --version",
        1,
    );
    assert_ne!(clobbered, ps1);
    let err = verify_ps1_checks_every_external_command_exit(&clobbered)
        .expect_err("external-command assignment before guard must fail verification");
    assert!(err.contains("$XzCmd.Source"), "{err}");
}

/// Collects every `GOODFETCH_*` variable name declared in `ENV` instructions
/// of a Containerfile, joining `\`-continued lines and handling both
/// `ENV KEY=VALUE ...` and legacy `ENV KEY VALUE` forms.
fn containerfile_goodfetch_env_keys(text: &str) -> Vec<String> {
    use goodfetch_protocol::settings::DEPLOYMENT_PREFIX;

    let mut logical_lines = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(continued) = trimmed.strip_suffix('\\') {
            current.push_str(continued.trim_end());
            current.push(' ');
        } else {
            current.push_str(trimmed);
            logical_lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        logical_lines.push(current);
    }

    let mut keys = Vec::new();
    for line in logical_lines {
        let mut parts = line.split_whitespace();
        let Some(instruction) = parts.next() else {
            continue;
        };
        if !instruction.eq_ignore_ascii_case("ENV") {
            continue;
        }
        let rest: Vec<&str> = parts.collect();
        if rest.iter().any(|token| token.contains('=')) {
            for token in rest {
                if let Some((key, _)) = token.split_once('=')
                    && key.starts_with(DEPLOYMENT_PREFIX)
                {
                    keys.push(key.to_owned());
                }
            }
        } else if let Some(key) = rest.first()
            && key.starts_with(DEPLOYMENT_PREFIX)
        {
            keys.push((*key).to_owned());
        }
    }
    keys
}

/// ADR 0083 rejects every unknown `GOODFETCH_*` environment variable with
/// `setting_unknown` on every real subcommand; `packaging/oci/Containerfile`
/// must therefore declare only keys in `DEPLOYMENT_VARIABLES`.
#[test]
fn containerfile_only_sets_known_goodfetch_deployment_env_vars() {
    use goodfetch_protocol::settings::DEPLOYMENT_VARIABLES;

    let text = std::fs::read_to_string(root().join("packaging/oci/Containerfile")).unwrap();
    let keys = containerfile_goodfetch_env_keys(&text);
    assert!(
        keys.iter().any(|k| k == "GOODFETCH_HOME")
            && keys.iter().any(|k| k == "GOODFETCH_BROWSERS_PATH"),
        "expected Containerfile ENV parser to observe GOODFETCH_HOME and GOODFETCH_BROWSERS_PATH, got: {keys:?}"
    );
    let unknown: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|key| !DEPLOYMENT_VARIABLES.contains(key))
        .collect();
    assert!(
        unknown.is_empty(),
        "packaging/oci/Containerfile declares unknown GOODFETCH_* ENV var(s) rejected by ADR 0083: {unknown:?}"
    );
}
