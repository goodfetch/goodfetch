//! Shared container lifecycle guard, Unicode fixture and zstd-JSONL decoder
//! helpers for Sink conformance integration tests (ADR 0026; issues 1152,
//! 1156, 1159, 1162 and 1163).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test container harness runs docker/podman, polls loopback TCP on the real clock, and locates prebuilt sink binaries from Cargo/test env"
)]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_types,
        reason = "integration test binds ephemeral loopback TCP port and polls loopback TCP readiness"
    )
)]

#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
#[cfg(target_os = "linux")]
use std::process::Command;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use goodfetch_protocol::foxhound::sink::SinkType;
use goodfetch_sink::{default_search_dirs, first_party_sink_process};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    ContainerStartFailure, ContainerState, MAX_CONTAINER_BIND_ATTEMPTS, container_engine,
    container_logs, container_state, detached_run_args, force_remove_container,
    is_bind_conflict_text, published_port, retry_on_bind_conflict,
};
use goodfetch_test_support::{child_cargo, unicode_record};
use serde_json::Value;

const PREBUILT_PROFILES: [&str; 3] = ["ci-test", "debug", "release"];

fn target_roots(workspace_root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(dir));
    }
    let default_target = workspace_root.join("target");
    if !roots.contains(&default_target) {
        roots.push(default_target);
    }
    roots
}

fn looks_like_target_triple(name: &str) -> bool {
    name != "target"
        && name.bytes().filter(|&b| b == b'-').count() >= 2
        && name.split('-').all(|segment| !segment.is_empty())
}

fn is_cargo_target_root(dir: &Path, roots: &[PathBuf]) -> bool {
    if dir.join("CACHEDIR.TAG").is_file() {
        return true;
    }
    let canonical_dir = std::fs::canonicalize(dir).ok();
    roots.iter().any(|root| {
        dir == root
            || canonical_dir
                .as_deref()
                .zip(std::fs::canonicalize(root).ok().as_deref())
                .is_some_and(|(lhs, rhs)| lhs == rhs)
    })
}

/// Infers `(target_triple, profile_dir)` from a test executable's Cargo output
/// path (`.../<target>/<profile>/deps/<bin>` or `.../<profile>/deps/<bin>`),
/// never mistaking a hyphenated Cargo target root (such as a symlinked slot
/// worktree target directory) for a Rust target triple.
fn exe_target_and_profile_from(exe: &Path, roots: &[PathBuf]) -> (Option<String>, Option<String>) {
    let Some(parent) = exe.parent() else {
        return (None, None);
    };
    let profile_dir = if parent.file_name().is_some_and(|name| name == "deps") {
        parent.parent()
    } else {
        Some(parent)
    };
    let Some(profile_dir) = profile_dir else {
        return (None, None);
    };
    let profile = profile_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    let target = profile_dir
        .parent()
        .filter(|dir| !is_cargo_target_root(dir, roots))
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| looks_like_target_triple(name))
        .map(str::to_owned);
    (target, profile)
}

fn exe_target_and_profile(roots: &[PathBuf]) -> (Option<String>, Option<String>) {
    let Ok(exe) = std::env::current_exe() else {
        return (None, None);
    };
    exe_target_and_profile_from(&exe, roots)
}

/// Candidate workspace/Cargo target directories that may hold a prebuilt
/// `goodfetch-plugin-sink-mongodb` executable (including nextest archive runs
/// where `current_exe()` lives under an extracted temp directory).
fn prebuilt_search_dirs(
    roots: &[PathBuf],
    target_triple: Option<&str>,
    exe_profile: Option<&str>,
) -> Vec<PathBuf> {
    let mut profiles: Vec<&str> = Vec::new();
    if let Some(profile) = exe_profile {
        profiles.push(profile);
    }
    for profile in PREBUILT_PROFILES {
        if !profiles.contains(&profile) {
            profiles.push(profile);
        }
    }

    let mut dirs = Vec::new();
    for root in roots {
        if let Some(triple) = target_triple {
            for profile in &profiles {
                dirs.push(root.join(triple).join(profile));
            }
        }
        for profile in &profiles {
            dirs.push(root.join(profile));
        }
    }
    dirs
}

/// Locates the built `goodfetch-plugin-sink-mongodb` executable beside the
/// test binary or in the workspace's target directories (falling back to a
/// sanitized `child_cargo` build if absent).
pub(crate) fn mongodb_sink_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let spec = first_party_sink_process(SinkType::Mongodb).expect("mongodb spec");
        let filename = spec.executable_filename();
        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
        let workspace_root = manifest_dir
            .ancestors()
            .nth(3)
            .expect("workspace root")
            .to_path_buf();
        let roots = target_roots(&workspace_root);
        let (exe_target, exe_profile) = exe_target_and_profile(&roots);
        let target_triple = std::env::var("TARGET")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var("CARGO_BUILD_TARGET")
                    .ok()
                    .filter(|v| !v.is_empty())
            })
            .or(exe_target);

        let search_dirs = || {
            default_search_dirs()
                .into_iter()
                .chain(prebuilt_search_dirs(
                    &roots,
                    target_triple.as_deref(),
                    exe_profile.as_deref(),
                ))
        };
        for dir in search_dirs() {
            let candidate = dir.join(&filename);
            if candidate.is_file() {
                return candidate;
            }
        }

        let use_ci_test = exe_profile.as_deref() == Some("ci-test")
            || roots.iter().any(|root| {
                target_triple
                    .as_deref()
                    .is_some_and(|triple| root.join(triple).join("ci-test").is_dir())
                    || root.join("ci-test").is_dir()
            });
        let use_offline = use_ci_test
            || std::env::var_os("CARGO_NET_OFFLINE").is_some_and(|v| !v.is_empty())
            || std::env::var_os("GOODFETCH_TEST_TOOLS").is_some_and(|v| !v.is_empty());

        let cargo_bin = std::env::var_os("CARGO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| OsString::from("cargo"));
        let mut cmd = child_cargo::command(cargo_bin);
        cmd.current_dir(&workspace_root).args(["build", "--locked"]);
        if use_offline {
            cmd.arg("--offline");
        }
        if use_ci_test {
            cmd.args(["--profile", "ci-test"]);
        } else if exe_profile.as_deref() == Some("release") {
            cmd.arg("--release");
        }
        if let Some(triple) = target_triple.as_deref() {
            cmd.args(["--target", triple]);
        }
        cmd.args(["-p", spec.binary_name(), "--bin", spec.binary_name()]);
        let output = cmd.output().expect("spawn cargo build for mongodb sink");
        assert!(
            output.status.success(),
            "failed to build {}: {}",
            spec.binary_name(),
            String::from_utf8_lossy(&output.stderr)
        );
        for dir in search_dirs() {
            let candidate = dir.join(&filename);
            if candidate.is_file() {
                return candidate;
            }
        }
        let fallback = workspace_root.join("target/debug").join(&filename);
        assert!(
            fallback.is_file(),
            "built {} not found in search dirs or {}",
            spec.binary_name(),
            fallback.display()
        );
        fallback
    })
    .clone()
}

/// Builds a URL with RFC 3986 percent-encoded `user` and `pass` credentials
/// so Secret canaries containing reserved URL characters (`:`, `@`, `/`, `+`)
/// parse cleanly.
pub(crate) fn url_with_credentials(base_url: &str, user: &str, pass: &str) -> String {
    let mut parsed = url::Url::parse(base_url).expect("valid base URL");
    parsed.set_username(user).expect("set username");
    parsed.set_password(Some(pass)).expect("set password");
    parsed.into()
}

/// Builds the ADR 0067 Unicode test record as a JSON object.
pub(crate) fn unicode_value() -> Value {
    unicode_record()
        .fields
        .iter()
        .map(|field| (field.name.clone(), Value::String(field.text.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Decodes a zstd-compressed JSONL Export part into JSON values.
#[cfg(target_os = "linux")]
pub(crate) fn decode_zstd_jsonl(bytes: &[u8]) -> Vec<Value> {
    let mut decoder = zstd::stream::read::Decoder::new(bytes).unwrap();
    let mut text = String::new();
    decoder.read_to_string(&mut text).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Minimum bind-conflict retry attempts for fixed-port container launches
/// (such as passive FTP where container and host port must match).
#[cfg(target_os = "linux")]
const CONTAINER_BIND_RETRY_ATTEMPTS: usize = 8;

/// Allocates a single free ephemeral loopback TCP port (only for fixed-port
/// container launches wrapped in [`ContainerGuard::spawn_with_bind_retry`],
/// such as single-port passive FTP). Avoids handing back a recently allocated
/// port within the same process so consecutive retry attempts pick fresh ports.
#[cfg(target_os = "linux")]
pub(crate) fn allocate_ephemeral_port() -> u16 {
    static RECENT_PORTS: OnceLock<Mutex<VecDeque<u16>>> = OnceLock::new();
    const MAX_RECENT: usize = 32;
    const MAX_PROBES: usize = 16;

    let recent = RECENT_PORTS.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_RECENT)));
    let mut held = Vec::new();
    let port = loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let candidate = listener.local_addr().unwrap().port();
        let mut guard = recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let duplicate = guard.contains(&candidate);
        if !duplicate || held.len() >= MAX_PROBES {
            if !duplicate {
                if guard.len() >= MAX_RECENT {
                    guard.pop_front();
                }
                guard.push_back(candidate);
            }
            drop(guard);
            drop(listener);
            break candidate;
        }
        drop(guard);
        held.push(listener);
    };
    drop(held);
    port
}

#[cfg(target_os = "linux")]
fn is_container_port_conflict(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    is_bind_conflict_text(stderr) || lower.contains("port is already in use")
}

/// HTTP method for [`HttpReadiness`] container probes.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(crate) enum HttpProbeMethod {
    Get,
    Head,
}

#[cfg(target_os = "linux")]
impl HttpProbeMethod {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
        }
    }
}

/// Loopback HTTP readiness probe parameters for [`ContainerGuard::wait_http`].
#[cfg(target_os = "linux")]
pub(crate) struct HttpReadiness<'a> {
    pub(crate) service: &'a str,
    pub(crate) port: u16,
    pub(crate) method: HttpProbeMethod,
    pub(crate) path: &'a str,
}

#[cfg(target_os = "linux")]
fn parse_http_status_line(status_line: &str) -> Result<u16, String> {
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line:?}"))
}

#[cfg(target_os = "linux")]
fn probe_http_status(probe: &HttpReadiness<'_>) -> Result<u16, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, probe.port));
    let timeout = Duration::from_millis(500);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|err| err.to_string())?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        probe.method.as_str(),
        probe.path,
        probe.port
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut status_line = String::new();
    let n = BufReader::new(stream.take(256))
        .read_line(&mut status_line)
        .map_err(|err| err.to_string())?;
    if n == 0 {
        return Err("EOF before HTTP status line".to_owned());
    }
    parse_http_status_line(&status_line)
}

/// Detached container handle that removes the container on drop, constructed
/// immediately after `run --detach` so port-lookup or readiness panics never
/// leak containers.
#[cfg(target_os = "linux")]
pub(crate) struct ContainerGuard {
    pub(crate) engine: &'static str,
    pub(crate) id: String,
}

#[cfg(target_os = "linux")]
impl ContainerGuard {
    /// Resolves `repository@digest` from a pinned `image.toml` text.
    fn pinned_image(image_toml: &str) -> String {
        let pin: toml::Table = toml::from_str(image_toml).expect("valid image.toml");
        format!(
            "{}@{}",
            pin["repository"].as_str().unwrap(),
            pin["digest"].as_str().unwrap()
        )
    }

    /// Starts a pinned container from `image_toml` with `run_args` and
    /// optional trailing `cmd_args`, returning the RAII guard immediately.
    /// Passes `auto_remove = false` so readiness helpers can inspect exit
    /// state and logs on early exit before [`Drop`] force-removes the container.
    pub(crate) fn spawn(image_toml: &str, run_args: &[&str], cmd_args: &[&str]) -> Self {
        let engine = container_engine();
        let image = Self::pinned_image(image_toml);
        let mut cmd = Command::new(engine);
        cmd.args(detached_run_args(false));
        cmd.args(run_args);
        cmd.arg(&image);
        cmd.args(cmd_args);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{engine} failed to start {image}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Self { engine, id }
    }

    /// Starts a pinned container whose arguments depend on a pre-allocated host
    /// port (such as passive FTP), retrying when host port binding hits a
    /// TOCTOU conflict.
    pub(crate) fn spawn_with_bind_retry<T>(
        image_toml: &str,
        mut prepare: impl FnMut() -> (T, Vec<String>, Vec<String>),
    ) -> (Self, T) {
        let engine = container_engine();
        let image = Self::pinned_image(image_toml);
        let attempts = MAX_CONTAINER_BIND_ATTEMPTS.max(CONTAINER_BIND_RETRY_ATTEMPTS);
        retry_on_bind_conflict(attempts, |_attempt| {
            let (state, run_args, cmd_args) = prepare();
            let mut cmd = Command::new(engine);
            cmd.args(detached_run_args(true));
            cmd.args(&run_args);
            cmd.arg(&image);
            cmd.args(&cmd_args);
            let out = cmd.output().unwrap();
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                let detail = format!("{engine} failed to start {image}: {stderr}");
                return Err(if is_container_port_conflict(&stderr) {
                    ContainerStartFailure::BindConflict { detail }
                } else {
                    ContainerStartFailure::Fatal { detail }
                });
            }
            let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            Ok((Self { engine, id }, state))
        })
        .unwrap_or_else(|failure| panic!("{}", failure.detail()))
    }

    /// Queries the published host port for `container_port` (e.g. `"22/tcp"`).
    pub(crate) fn published_port(&self, container_port: &str) -> u16 {
        published_port(self.engine, &self.id, container_port)
    }

    /// Polls a loopback HTTP endpoint until `accept_status` returns `true`,
    /// failing fast with container logs if the container exits early.
    pub(crate) fn wait_http(&self, probe: &HttpReadiness<'_>, accept_status: impl Fn(u16) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last_err = String::new();
        while Instant::now() < deadline {
            match probe_http_status(probe) {
                Ok(status) if accept_status(status) => return,
                Ok(status) => last_err = format!("HTTP {status}"),
                Err(err) => last_err = err,
            }
            if let ContainerState::Exited { exit_code } = container_state(self.engine, &self.id) {
                panic!(
                    "{} container {} exited early (code {exit_code:?}) before serving 127.0.0.1:{}:\n{}",
                    probe.service,
                    self.id,
                    probe.port,
                    container_logs(self.engine, &self.id)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "{} container {} did not pass HTTP readiness ({} {}) on 127.0.0.1:{} within 20s (last: {last_err}):\n{}",
            probe.service,
            self.id,
            probe.method.as_str(),
            probe.path,
            probe.port,
            container_logs(self.engine, &self.id)
        );
    }
}

#[cfg(target_os = "linux")]
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goodfetch_test_support::TestEnv;

    #[test]
    fn exe_target_ignores_hyphenated_slot_and_configured_target_roots() {
        let slot_exe = Path::new("/mnt/vol/agent-targets/slot-19/debug/deps/it-abc");
        assert_eq!(
            exe_target_and_profile_from(slot_exe, &[]),
            (None, Some("debug".to_owned()))
        );

        let multi_hyphen_root = PathBuf::from("/tmp/my-custom-target-root");
        let multi_hyphen_exe = multi_hyphen_root.join("debug/deps/it-abc");
        assert_eq!(
            exe_target_and_profile_from(&multi_hyphen_exe, &[multi_hyphen_root]),
            (None, Some("debug".to_owned()))
        );
    }

    #[test]
    fn exe_target_ignores_directory_containing_cachedir_tag() {
        let env = TestEnv::new();
        let target_root = env.folder().join("my-custom-target-root");
        std::fs::create_dir_all(target_root.join("debug/deps")).unwrap();
        std::fs::write(
            target_root.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let exe = target_root.join("debug/deps/it-abc");
        assert_eq!(
            exe_target_and_profile_from(&exe, &[]),
            (None, Some("debug".to_owned()))
        );
    }

    #[test]
    fn exe_target_detects_cross_target_triple() {
        let musl_exe = Path::new("/tmp/target/x86_64-unknown-linux-musl/ci-test/deps/it-abc");
        assert_eq!(
            exe_target_and_profile_from(musl_exe, &[PathBuf::from("/tmp/target")]),
            (
                Some("x86_64-unknown-linux-musl".to_owned()),
                Some("ci-test".to_owned()),
            )
        );

        let win_exe = Path::new("/tmp/target/x86_64-pc-windows-msvc/ci-test/deps/it-abc.exe");
        assert_eq!(
            exe_target_and_profile_from(win_exe, &[PathBuf::from("/tmp/target")]),
            (
                Some("x86_64-pc-windows-msvc".to_owned()),
                Some("ci-test".to_owned()),
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_http_status_line_accepts_valid_codes_and_rejects_malformed_lines() {
        assert_eq!(parse_http_status_line("HTTP/1.1 200 OK\r\n"), Ok(200));
        assert_eq!(
            parse_http_status_line("HTTP/1.0 403 Forbidden\r\n"),
            Ok(403)
        );
        assert!(parse_http_status_line("").is_err());
        assert!(parse_http_status_line("garbage").is_err());
        assert!(parse_http_status_line("HTTP/1.1 notacode OK\r\n").is_err());
    }
}
