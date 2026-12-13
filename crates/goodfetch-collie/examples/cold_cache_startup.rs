//! On-demand cold-cache (`POSIX_FADV_DONTNEED`) executable and Daemon-to-`/readyz`
//! startup benchmark (Spec #4662 / ticket #4701).
//!
//! Measures real OS process startup latency after evicting the `goodfetch-collie`
//! executable's page cache on Linux (`posix_fadvise(..., POSIX_FADV_DONTNEED)`):
//! 1. `executable_version_cold_ms`: cold `goodfetch-collie --version` to exit 0.
//! 2. `attached_hello_cold_ms`: cold `goodfetch-collie attached-engine` through
//!    JSON-RPC `hello` reply and clean shutdown.
//! 3. `daemon_ops_bound_cold_ms` & `daemon_readyz_cold_ms`: cold
//!    `goodfetch-collie daemon run` until the ops listener binds and HTTP
//!    `GET /readyz` returns `200 OK`, plus warm sequential `/readyz` probe latency.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs live Daemon startup loops under Valgrind and fast PR merge gates stay
//! fast. Does not touch `crates/goodfetch-collie/src/executable/**` or
//! `benches/startup.rs`.
#![expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand cold-cache startup benchmark spawns real Collie processes, evicts binary page cache on Linux, measures wall-clock latency, and prints JSON summary to stdout (ADR 0071)"
)]

#[path = "support/collie_bench.rs"]
mod collie_bench;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use collie_bench::{resolve_collie_binary, summarize_unit};
use goodfetch_protocol::catalog::Product;
use goodfetch_test_client::{Attached, hello};
use goodfetch_test_support::{Foreground, MESSAGE_DEADLINE, TestEnv, browser_cache, ops_get};
use serde_json::json;

const DEFAULT_SAMPLES: usize = 5;
const DEFAULT_WARM_PROBES: usize = 25;

struct Config {
    samples: usize,
    warm_probes: usize,
    bin: Option<PathBuf>,
}

fn parse_args() -> Config {
    let mut samples = DEFAULT_SAMPLES;
    let mut warm_probes = DEFAULT_WARM_PROBES;
    let mut bin = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                samples = 2;
                warm_probes = 5;
            }
            "--samples" => {
                let raw = args.next().expect("--samples requires an integer value");
                samples = raw.parse().expect("--samples must be a positive integer");
            }
            "--warm-probes" => {
                let raw = args
                    .next()
                    .expect("--warm-probes requires an integer value");
                warm_probes = raw
                    .parse()
                    .expect("--warm-probes must be a positive integer");
            }
            "--bin" => {
                let raw = args.next().expect("--bin requires a path");
                bin = Some(PathBuf::from(raw));
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(samples > 0, "--samples must be > 0");
    assert!(warm_probes > 0, "--warm-probes must be > 0");
    Config {
        samples,
        warm_probes,
        bin,
    }
}

/// Drops the executable's clean file-backed pages from the Linux OS page cache
/// via `posix_fadvise(POSIX_FADV_DONTNEED)` so each sample exercises cold-cache
/// binary loading without needing root `drop_caches`.
#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "Linux posix_fadvise(POSIX_FADV_DONTNEED) has no safe std wrapper and is required for unprivileged cold-cache page eviction"
)]
fn evict_page_cache(path: &Path) -> &'static str {
    use std::os::fd::AsRawFd as _;

    let file = std::fs::File::open(path).expect("invariant: Collie executable opens read-only");
    // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file` for
    // the duration of this synchronous call; offset 0 and length 0 advise the
    // kernel over the whole file with no pointers passed across the FFI boundary.
    let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    assert_eq!(
        rc,
        0,
        "posix_fadvise(POSIX_FADV_DONTNEED) failed on {} with errno {rc}",
        path.display()
    );
    "posix_fadvise_dontneed"
}

#[cfg(not(target_os = "linux"))]
fn evict_page_cache(_path: &Path) -> &'static str {
    "unsupported"
}

fn measure_version_cold(bin: &Path) -> f64 {
    let _ = evict_page_cache(bin);
    let t_ver = Instant::now();
    let output = std::process::Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("invariant: goodfetch-collie --version executes");
    let elapsed = t_ver.elapsed().as_secs_f64() * 1_000.0;
    assert!(
        output.status.success(),
        "`goodfetch-collie --version` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    elapsed
}

fn measure_attached_hello_cold(bin: &Path, bin_str: &str) -> f64 {
    let attached_env = TestEnv::new();
    let _ = evict_page_cache(bin);
    let t_attached = Instant::now();
    let mut command = attached_env.process_command(bin_str);
    command.arg("attached-engine");
    let mut engine = Attached::spawned(&attached_env, MESSAGE_DEADLINE, &mut command);
    engine.send(&hello(Product::Collie));
    let reply = engine
        .next()
        .expect("invariant: attached-engine answers hello");
    let elapsed = t_attached.elapsed().as_secs_f64() * 1_000.0;
    assert!(
        reply.get("result").is_some(),
        "attached-engine hello failed: {reply}"
    );
    let (_, exited) = engine.finish();
    assert!(exited, "attached-engine did not exit 0");
    elapsed
}

fn measure_daemon_readyz_cold(
    bin: &Path,
    bin_str: &str,
    warm_probes: usize,
    readyz_warm_us: &mut Vec<f64>,
) -> (f64, f64) {
    let daemon_env = TestEnv::new();
    daemon_env
        .user_configuration("daemon.address = \"127.0.0.1:0\"\nops.address = \"127.0.0.1:0\"\n");
    let cache = browser_cache(&daemon_env)
        .expect("pinned Chrome for Testing must be installed for /readyz 200 OK");
    let cache_str = cache
        .to_str()
        .expect("invariant: Browser cache path is valid UTF-8");

    let _ = evict_page_cache(bin);
    let t_daemon = Instant::now();
    let mut daemon = Foreground::start(
        &daemon_env,
        bin_str,
        &[("GOODFETCH_BROWSERS_PATH", cache_str)],
    );
    let ops_addr: SocketAddr = daemon.record("the ops listener serves")["address"]
        .as_str()
        .expect("invariant: ops listener logs bound address")
        .parse()
        .expect("invariant: ops listener address parses");
    let ops_bound = t_daemon.elapsed().as_secs_f64() * 1_000.0;

    let (status, body) = ops_get(ops_addr, "/readyz", None);
    let ready_elapsed = t_daemon.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        (status, body.as_str()),
        (200, ""),
        "expected `/readyz` 200 OK on cold Daemon startup"
    );

    for _ in 0..warm_probes {
        let t_probe = Instant::now();
        let (probe_status, _) = ops_get(ops_addr, "/readyz", None);
        let probe_us = t_probe.elapsed().as_secs_f64() * 1_000_000.0;
        assert_eq!(probe_status, 200, "warm `/readyz` probe returned non-200");
        readyz_warm_us.push(probe_us);
    }

    assert!(daemon.terminate(), "foreground Daemon did not exit 0");
    (ops_bound, ready_elapsed)
}

fn main() {
    let config = parse_args();
    let bin = resolve_collie_binary(config.bin);
    let bin_str = bin
        .to_str()
        .expect("invariant: Collie executable path is valid UTF-8");
    let bin_bytes = std::fs::metadata(&bin)
        .expect("invariant: Collie executable metadata reads")
        .len();

    let mut version_cold_ms = Vec::with_capacity(config.samples);
    let mut attached_hello_cold_ms = Vec::with_capacity(config.samples);
    let mut daemon_ops_bound_ms = Vec::with_capacity(config.samples);
    let mut daemon_readyz_cold_ms = Vec::with_capacity(config.samples);
    let mut readyz_warm_us = Vec::with_capacity(config.samples * config.warm_probes);
    let eviction_mode = evict_page_cache(&bin);

    for _ in 0..config.samples {
        version_cold_ms.push(measure_version_cold(&bin));
        attached_hello_cold_ms.push(measure_attached_hello_cold(&bin, bin_str));
        let (ops_bound, ready_elapsed) =
            measure_daemon_readyz_cold(&bin, bin_str, config.warm_probes, &mut readyz_warm_us);
        daemon_ops_bound_ms.push(ops_bound);
        daemon_readyz_cold_ms.push(ready_elapsed);
    }

    let report = json!({
        "benchmark": "cold-cache-startup",
        "executable": bin.display().to_string(),
        "executable_bytes": bin_bytes,
        "page_cache_eviction": eviction_mode,
        "samples": config.samples,
        "warm_probes_per_sample": config.warm_probes,
        "metrics": {
            "executable_version_cold": summarize_unit(version_cold_ms, "ms"),
            "attached_hello_cold": summarize_unit(attached_hello_cold_ms, "ms"),
            "daemon_ops_bound_cold": summarize_unit(daemon_ops_bound_ms, "ms"),
            "daemon_readyz_cold": summarize_unit(daemon_readyz_cold_ms, "ms"),
            "daemon_readyz_warm_probe": summarize_unit(readyz_warm_us, "us"),
        }
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
