//! Shared ops-listener HTTP and Prometheus storage-metric scrape helpers
//! (ADRs 0050, 0062 and 0122).
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_methods,
        reason = "test helper polling the local ops listener and reading filesystem stats"
    )
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::Command;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crate::tmpfs::inside_mount;

/// How long a test waits for the storage metrics to reflect a filesystem
/// change; a failure, never a measure.
#[cfg(target_os = "linux")]
const METRICS_DEADLINE: Duration = Duration::from_secs(30);

/// A series of a Prometheus text: its name, its labels and its value.
pub type Series = (String, BTreeMap<String, String>, String);

/// The `goodfetch_storage_*` series of `/metrics`, keyed by `(metric_name, holds)`.
pub type StorageMetrics = BTreeMap<(String, String), String>;

/// The status and body of `GET path` at `address`, with `token` as a
/// bearer token when given.
pub fn ops_get(address: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut request = agent.get(format!("http://{address}{path}"));
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let mut answer = request.call().expect("HTTP GET to ops listener");
    let status = answer.status().as_u16();
    (
        status,
        answer
            .body_mut()
            .read_to_string()
            .expect("read ops listener response body"),
    )
}

/// Each series of a Prometheus text.
pub fn prometheus_series(text: &str) -> Vec<Series> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let (series, value) = line
                .rsplit_once(' ')
                .expect("Prometheus sample line has space before value");
            let (name, labels) = match series.split_once('{') {
                Some((name, labels)) => (name, labels.trim_end_matches('}')),
                None => (series, ""),
            };
            let labels = labels
                .split(',')
                .filter(|label| !label.is_empty())
                .map(|label| {
                    let (key, value) = label
                        .split_once('=')
                        .expect("Prometheus label pair has '='");
                    (key.to_owned(), value.trim_matches('"').to_owned())
                })
                .collect();
            (name.to_owned(), labels, value.to_owned())
        })
        .collect()
}

/// The `goodfetch_storage_*` series of `/metrics` at `address`.
pub fn scrape_storage_metrics(address: SocketAddr, token: &str) -> StorageMetrics {
    let (status, text) = ops_get(address, "/metrics", Some(token));
    assert_eq!(status, 200, "GET /metrics failed: {text}");
    prometheus_series(&text)
        .into_iter()
        .filter(|(name, _, _)| name.starts_with("goodfetch_storage_"))
        .map(|(name, labels, value)| {
            let holds = labels.get("holds").cloned().unwrap_or_default();
            ((name, holds), value)
        })
        .collect()
}

/// What the filesystem holding `path` has left to an unprivileged user, as
/// `stat --file-system` reads it: its bytes and its inodes.
#[cfg(target_os = "linux")]
pub fn filesystem_left(path: &Path) -> (String, String) {
    let output = Command::new("stat")
        .args(["--file-system", "--format", "%a %S %d"])
        .arg(path)
        .output()
        .expect("run stat --file-system");
    let read = String::from_utf8(output.stdout).expect("stat output is UTF-8");
    let fields: Vec<u64> = read
        .split_whitespace()
        .map(|field| field.parse().expect("stat numeric field"))
        .collect();
    ((fields[0] * fields[1]).to_string(), fields[2].to_string())
}

/// The storage series once `holds`'s read `level` and what the filesystem
/// holding `folder`, as `pid` sees it, has left; fails the test past the
/// deadline with the last series read.
#[cfg(target_os = "linux")]
pub fn wait_storage_metrics_at(
    address: SocketAddr,
    token: &str,
    pid: u32,
    folder: &Path,
    holds: &str,
    level: &str,
) -> StorageMetrics {
    let deadline = Instant::now() + METRICS_DEADLINE;
    loop {
        let read = scrape_storage_metrics(address, token);
        let (bytes, inodes) = filesystem_left(&inside_mount(pid, folder));
        let of = |name: &str| read.get(&(name.to_owned(), holds.to_owned())).cloned();
        if (
            of("goodfetch_storage_level"),
            of("goodfetch_storage_available_bytes"),
            of("goodfetch_storage_inodes_available"),
        ) == (Some(level.to_owned()), Some(bytes), Some(inodes))
        {
            return read;
        }
        assert!(
            Instant::now() < deadline,
            "the storage metrics for holds={holds} never read level {level} and what the filesystem has left: {read:#?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
