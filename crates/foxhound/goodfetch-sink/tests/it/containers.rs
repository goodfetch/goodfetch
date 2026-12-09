//! Shared container lifecycle guard, Unicode fixture and zstd-JSONL decoder
//! helpers for Sink conformance integration tests (ADR 0026; issues 1152,
//! 1156, 1159, 1162 and 1163).
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_methods,
        reason = "integration test container harness runs docker/podman and binds ephemeral loopback ports"
    )
)]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_types,
        reason = "integration test binds ephemeral loopback TCP port"
    )
)]

#[cfg(target_os = "linux")]
use std::io::Read as _;
#[cfg(target_os = "linux")]
use std::net::TcpListener;
#[cfg(target_os = "linux")]
use std::process::Command;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use goodfetch_protocol::foxhound::sink::SinkType;
use goodfetch_sink::{default_search_dirs, first_party_sink_process};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    ContainerStartFailure, MAX_CONTAINER_BIND_ATTEMPTS, container_engine, detached_run_args,
    force_remove_container, is_bind_conflict_text, published_port, retry_on_bind_conflict,
};
use goodfetch_test_support::{child_cargo, unicode_record};
use serde_json::Value;

/// Locates a built first-party Sink process executable beside the test binary
/// (or builds it once via sanitized `child_cargo` if absent).
#[expect(
    clippy::disallowed_types,
    reason = "integration test once-per-process binary location cache"
)]
pub(crate) fn sink_process_binary(sink_type: SinkType) -> PathBuf {
    static BINS: OnceLock<Mutex<BTreeMap<String, PathBuf>>> = OnceLock::new();
    let spec = first_party_sink_process(sink_type).expect("first-party sink process spec");
    let cache = BINS.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(path) = cache.lock().unwrap().get(spec.binary_name()).cloned() {
        return path;
    }
    let filename = spec.executable_filename();
    for dir in default_search_dirs() {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            cache
                .lock()
                .unwrap()
                .insert(spec.binary_name().to_owned(), candidate.clone());
            return candidate;
        }
    }
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("workspace root")
        .to_path_buf();
    let mut cmd = child_cargo::command("cargo");
    cmd.current_dir(&workspace_root).args([
        "build",
        "-p",
        spec.binary_name(),
        "--bin",
        spec.binary_name(),
    ]);
    let output = cmd.output().expect("spawn cargo build for sink process");
    assert!(
        output.status.success(),
        "failed to build {}: {}",
        spec.binary_name(),
        String::from_utf8_lossy(&output.stderr)
    );
    let found = default_search_dirs()
        .into_iter()
        .map(|dir| dir.join(&filename))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| workspace_root.join("target/debug").join(&filename));
    assert!(
        found.is_file(),
        "built {} not found at {}",
        spec.binary_name(),
        found.display()
    );
    cache
        .lock()
        .unwrap()
        .insert(spec.binary_name().to_owned(), found.clone());
    found
}

/// Locates the built `goodfetch-plugin-sink-mongodb` executable beside the
/// test binary (or builds it once via sanitized `child_cargo` if absent).
pub(crate) fn mongodb_sink_binary() -> PathBuf {
    sink_process_binary(SinkType::Mongodb)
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

/// Allocates a single free ephemeral loopback TCP port (for single-port
/// passive FTP containers without hardcoded port collisions).
#[cfg(target_os = "linux")]
pub(crate) fn allocate_ephemeral_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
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
    pub(crate) fn spawn(image_toml: &str, run_args: &[&str], cmd_args: &[&str]) -> Self {
        let engine = container_engine();
        let image = Self::pinned_image(image_toml);
        let mut cmd = Command::new(engine);
        cmd.args(detached_run_args(true));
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
    /// port (such as passive FTP or `fake-gcs-server -external-url`), retrying
    /// up to [`MAX_CONTAINER_BIND_ATTEMPTS`] times when host port binding hits
    /// a TOCTOU conflict.
    pub(crate) fn spawn_with_bind_retry<T>(
        image_toml: &str,
        mut prepare: impl FnMut() -> (T, Vec<String>, Vec<String>),
    ) -> (Self, T) {
        let engine = container_engine();
        let image = Self::pinned_image(image_toml);
        retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |_attempt| {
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
                return Err(if is_bind_conflict_text(&stderr) {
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
}

#[cfg(target_os = "linux")]
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.id);
    }
}
