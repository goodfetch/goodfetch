//! Strictly held-out PGO training workloads for `xtask pgo` (spec #4144,
//! ticket #4174; spec #4659, tickets #4453 and #4454; ADR 0057's note of
//! 2026-11-14).
//!
//! Trains exclusively on dedicated local `.pgo-train.invalid` / `/pgo-train/` /
//! `PGO_TRAINING_SEED_BASE` corpora served over loopback HTTP/1.1 plus Collie's
//! attached-engine IPC pass, mechanically verified disjoint from the
//! published Layer 3 hosts and paths and from [`HELD_OUT`].
//!
//! Size: one concern — PGO training and held-out workload definitions, their
//! fail-closed disjointness invariants, and the loopback `.pgo-train.invalid`
//! HTTP/1.1 corpus server and Foxhound/Collie runners that execute them.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: PGO training runs blocking child workloads and a loopback HTTP/1.1 corpus server (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is synchronous and not under loom: PGO training uses std loopback sockets and an AtomicBool stop flag (STYLE.md)"
)]

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::rss;

/// Reserved seed namespace (`"PGO\0..."`) for held-out PGO training workloads
/// (mirrors `goodfetch_bench::pgo::PGO_TRAINING_SEED_BASE`).
pub(crate) const PGO_TRAINING_SEED_BASE: u64 = 0x5047_4F00_0000_0000;

/// Reserved RFC 2606 host suffix for held-out PGO training workloads
/// (mirrors `goodfetch_bench::pgo::PGO_TRAINING_HOST_SUFFIX`).
pub(crate) const PGO_TRAINING_HOST_SUFFIX: &str = ".pgo-train.invalid";

/// Reserved URL path prefix for held-out PGO training workloads
/// (mirrors `goodfetch_bench::pgo::PGO_TRAINING_PATH_PREFIX`).
pub(crate) const PGO_TRAINING_PATH_PREFIX: &str = "/pgo-train/";

/// The same data file drives the benchmark's development workloads. Keep
/// the include literal so Cargo and the workspace change detector track it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layer3Exclusions<'a> {
    #[serde(borrow)]
    hosts: Vec<&'a str>,
    #[serde(borrow)]
    paths: Vec<&'a str>,
}

/// Metadata descriptor for one PGO training or held-out validation workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WorkloadDescriptor {
    /// Stable workload identifier.
    pub(crate) id: &'static str,
    /// Product exercised (`"foxhound"` or `"collie"`).
    pub(crate) product: &'static str,
    /// Host exercised by this workload (empty for IPC-only probes with no HTTP host).
    pub(crate) host: &'static str,
    /// URL path prefix exercised by this workload (empty for IPC-only probes).
    pub(crate) path_prefix: &'static str,
    /// Deterministic workload seed inside [`PGO_TRAINING_SEED_BASE`] for training.
    pub(crate) seed: u64,
    /// Workload scale units (pages or probe passes).
    pub(crate) units: u64,
}

/// The executables a PGO training or validation workload runs.
#[derive(Clone, Copy)]
pub(crate) struct Executables<'a> {
    pub(crate) proving_ground: &'a Path,
    /// Foxhound's and Collie's Attached engines.
    pub(crate) foxhound: &'a Path,
    pub(crate) collie: &'a Path,
    /// Chrome for Testing's folder.
    pub(crate) browser: &'a Path,
    /// xtask's own `GOODFETCH_*` variables, which the tools run without.
    pub(crate) goodfetch_variables: &'a [OsString],
}

/// PGO training and strictly out-of-sample held-out validation workloads.
///
/// [`TRAINING`] and [`HELD_OUT`] are mechanically enforced to be disjoint
/// (`HELD_OUT ∩ TRAINING == ∅`, ticket #4454), and [`TRAINING`] never touches
/// `scale.test` or another published Layer 3 host (ticket #4453).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Workload {
    /// Foxhound 1,000-page HTTP mesh training crawl on `.pgo-train.invalid` (`formats: {}`).
    HttpMesh,
    /// Foxhound 400-page HTML extraction training crawl on `.pgo-train.invalid`
    /// (`formats: {"text": true, "metadata": true}`).
    ExtractCorpus,
    /// Collie attached-engine IPC training pass (zero HTTP hosts).
    CollieAttached,
    /// Strictly held-out Foxhound 100-page crawl (never executed during training).
    HeldOutCrawl100,
    /// Strictly held-out Collie daemon lifecycle probe (never executed during training).
    HeldOutCollieDaemon,
}

/// Workloads the PGO profile is trained on (`xtask pgo train`).
pub(crate) const TRAINING: [Workload; 3] = [
    Workload::HttpMesh,
    Workload::ExtractCorpus,
    Workload::CollieAttached,
];

/// Primary training crawl workload used as the non-gating in-sample diagnostic.
pub(crate) const SCENARIO_1: Workload = Workload::HttpMesh;

/// Non-gating in-sample diagnostic workloads reported separately during validation.
pub(crate) const IN_SAMPLE_DIAGNOSTICS: [Workload; 1] = [SCENARIO_1];

/// Strictly out-of-sample held-out validation workloads (`HELD_OUT ∩ TRAINING == ∅`).
pub(crate) const HELD_OUT: [Workload; 2] =
    [Workload::HeldOutCrawl100, Workload::HeldOutCollieDaemon];

/// Foxhound training crawls mapped for symbol ordering (`TOUCHING ⊆ TRAINING`,
/// strictly disjoint from [`HELD_OUT`]).
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "touch mapping runs on Linux; TOUCHING is still verified by disjointness checks on all platforms"
    )
)]
pub(crate) const TOUCHING: [Workload; 2] = [Workload::HttpMesh, Workload::ExtractCorpus];

impl Workload {
    /// Structured descriptor for disjointness checks and manifest recording.
    pub(crate) const fn descriptor(self) -> WorkloadDescriptor {
        match self {
            Self::HttpMesh => WorkloadDescriptor {
                id: "foxhound-pgo-http-mesh",
                product: "foxhound",
                host: "mesh-http.pgo-train.invalid",
                path_prefix: "/pgo-train/http-mesh/",
                seed: PGO_TRAINING_SEED_BASE | 0x0001,
                units: 1_000,
            },
            Self::ExtractCorpus => WorkloadDescriptor {
                id: "foxhound-pgo-extract-corpus",
                product: "foxhound",
                host: "extract-heldout.pgo-train.invalid",
                path_prefix: "/pgo-train/extract/",
                seed: PGO_TRAINING_SEED_BASE | 0x0003,
                units: 400,
            },
            Self::CollieAttached => WorkloadDescriptor {
                id: "collie-pgo-attached-session",
                product: "collie",
                host: "",
                path_prefix: "",
                seed: PGO_TRAINING_SEED_BASE | 0x0004,
                units: 1,
            },
            Self::HeldOutCrawl100 => WorkloadDescriptor {
                id: "foxhound-heldout-crawl-100",
                product: "foxhound",
                host: rss::crawl::HOST,
                path_prefix: "/sites/",
                seed: 1574,
                units: 100,
            },
            Self::HeldOutCollieDaemon => WorkloadDescriptor {
                id: "collie-heldout-daemon-idle",
                product: "collie",
                host: "",
                path_prefix: "",
                seed: 0,
                units: 1,
            },
        }
    }

    /// Human-readable name printed by `xtask pgo`.
    pub(crate) fn name(self) -> String {
        match self {
            Self::HttpMesh => "foxhound training 1000-page HTTP mesh crawl".to_owned(),
            Self::ExtractCorpus => "foxhound training 400-page extract corpus crawl".to_owned(),
            Self::CollieAttached => "collie training attached-engine probe".to_owned(),
            Self::HeldOutCrawl100 => "foxhound held-out 100-page crawl".to_owned(),
            Self::HeldOutCollieDaemon => "collie held-out daemon probe".to_owned(),
        }
    }

    /// Runs the workload once against the instrumented/candidate
    /// `executables` and returns its wall time in seconds.
    pub(crate) fn run(self, executables: &Executables<'_>) -> Result<f64> {
        match self {
            Self::HttpMesh => run_pgo_crawl(self.descriptor(), false, executables),
            Self::ExtractCorpus => run_pgo_crawl(self.descriptor(), true, executables),
            Self::CollieAttached => {
                run_collie_probe(rss::scenario::Scenario::IdleAttachedEngine, executables)
            }
            Self::HeldOutCrawl100 => run_rss_crawl(rss::scenario::Scenario::Crawl100, executables),
            Self::HeldOutCollieDaemon => {
                run_collie_probe(rss::scenario::Scenario::IdleDaemon, executables)
            }
        }
    }
}

/// Verifies that `training`, `held_out`, and `touching` workload sets are
/// non-empty, duplicate-free, strictly disjoint (`HELD_OUT ∩ TRAINING == ∅`
/// across IDs, non-empty hosts, non-empty paths, and seeds), and that every
/// page-touch workload stays inside `training`.
pub(crate) fn verify_workload_sets_disjoint(
    training: &[Workload],
    held_out: &[Workload],
    touching: &[Workload],
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    if training.is_empty() {
        violations.push("PGO TRAINING workload set must not be empty".to_owned());
    }
    if held_out.is_empty() {
        violations.push("PGO HELD_OUT workload set must not be empty".to_owned());
    }
    if touching.is_empty() {
        violations.push("PGO TOUCHING workload set must not be empty".to_owned());
    }

    let mut train_set = HashSet::new();
    let mut train_ids = HashSet::new();
    let mut train_descs = Vec::with_capacity(training.len());
    for &workload in training {
        let desc = workload.descriptor();
        if !train_set.insert(workload) {
            violations.push(format!(
                "PGO TRAINING contains duplicate workload `{}`",
                desc.id
            ));
        }
        if !train_ids.insert(desc.id) {
            violations.push(format!(
                "PGO TRAINING contains duplicate workload id `{}`",
                desc.id
            ));
        }
        train_descs.push(desc);
    }

    let mut held_out_set = HashSet::new();
    let mut held_out_ids = HashSet::new();
    for &workload in held_out {
        let desc = workload.descriptor();
        if !held_out_set.insert(workload) {
            violations.push(format!(
                "PGO HELD_OUT contains duplicate workload `{}`",
                desc.id
            ));
        }
        if !held_out_ids.insert(desc.id) {
            violations.push(format!(
                "PGO HELD_OUT contains duplicate workload id `{}`",
                desc.id
            ));
        }
        if train_set.contains(&workload) || train_ids.contains(desc.id) {
            violations.push(format!(
                "PGO HELD_OUT workload `{}` overlaps TRAINING (train-on-test leakage)",
                desc.id
            ));
        }
        for train in &train_descs {
            if !desc.host.is_empty()
                && !train.host.is_empty()
                && host_overlaps_reserved(train.host, desc.host)
            {
                violations.push(format!(
                    "PGO HELD_OUT workload `{}` host `{}` overlaps TRAINING workload `{}` host `{}`",
                    desc.id, desc.host, train.id, train.host
                ));
            }
            if !desc.path_prefix.is_empty()
                && !train.path_prefix.is_empty()
                && paths_overlap(train.path_prefix, desc.path_prefix)
            {
                violations.push(format!(
                    "PGO HELD_OUT workload `{}` path `{}` overlaps TRAINING workload `{}` path `{}`",
                    desc.id, desc.path_prefix, train.id, train.path_prefix
                ));
            }
            if desc.seed != 0 && train.seed == desc.seed {
                violations.push(format!(
                    "PGO HELD_OUT workload `{}` seed `{:#x}` overlaps TRAINING workload `{}`",
                    desc.id, desc.seed, train.id
                ));
            }
        }
    }

    for &workload in touching {
        let desc = workload.descriptor();
        if !train_set.contains(&workload) {
            violations.push(format!(
                "PGO TOUCHING workload `{}` is not in TRAINING",
                desc.id
            ));
        }
        if held_out_set.contains(&workload) || held_out_ids.contains(desc.id) {
            violations.push(format!(
                "PGO TOUCHING workload `{}` overlaps HELD_OUT (order-file leakage)",
                desc.id
            ));
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Verifies that every training workload descriptor stays strictly inside the
/// reserved `.pgo-train.invalid` / `/pgo-train/` / `PGO_TRAINING_SEED_BASE`
/// namespace (or IPC-only Collie with empty host and path) and never overlaps
/// any published Layer 3 host or path.
fn verify_training_descriptors_disjoint(
    training: &[WorkloadDescriptor],
) -> Result<(), Vec<String>> {
    let exclusions = Layer3Exclusions::published().map_err(|error| vec![error.to_string()])?;
    let mut violations = Vec::new();
    if training.is_empty() {
        violations.push("PGO training workload list must not be empty".to_owned());
    }
    let mut seen_ids = HashSet::new();
    let mut http_count = 0usize;
    for desc in training {
        if !seen_ids.insert(desc.id) {
            violations.push(format!(
                "PGO training workload `{}` appears more than once",
                desc.id
            ));
        }
        if (desc.seed & 0xFFFF_FF00_0000_0000) != PGO_TRAINING_SEED_BASE {
            violations.push(format!(
                "PGO training workload `{}` seed `{:#x}` falls outside PGO_TRAINING_SEED_BASE",
                desc.id, desc.seed
            ));
        }
        if desc.host.is_empty() && desc.path_prefix.is_empty() {
            if desc.product != "collie" {
                violations.push(format!(
                    "PGO training workload `{}` (`{}`) must declare a `{PGO_TRAINING_HOST_SUFFIX}` host and `{PGO_TRAINING_PATH_PREFIX}` path",
                    desc.id, desc.product
                ));
            }
            continue;
        }
        http_count += 1;
        violations.extend(exclusions.violations(desc.id, desc.host, desc.path_prefix));
    }
    if !training.is_empty() && http_count == 0 {
        violations.push(
            "PGO training workload list must include at least one HTTP workload under `.pgo-train.invalid`"
                .to_owned(),
        );
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

impl Layer3Exclusions<'static> {
    pub(super) fn published() -> Result<Self> {
        let exclusions: Self =
            serde_json::from_str(include_str!("../../../bench/layer3-reserved.json"))
                .context("reading Layer 3 exclusions for PGO training")?;
        ensure!(
            !exclusions.hosts.is_empty()
                && exclusions.hosts.iter().all(|host| !host.trim().is_empty()),
            "Layer 3 exclusions require published hosts"
        );
        ensure!(
            !exclusions.paths.is_empty()
                && exclusions.paths.iter().all(|path| path.starts_with('/')),
            "Layer 3 exclusions require absolute URL paths"
        );
        Ok(exclusions)
    }

    pub(super) fn violations(&self, id: &str, host: &str, path: &str) -> Vec<String> {
        let mut violations = Vec::new();
        if !host.ends_with(PGO_TRAINING_HOST_SUFFIX) || host.len() <= PGO_TRAINING_HOST_SUFFIX.len()
        {
            violations.push(format!(
                "PGO training workload `{id}` host `{host}` must reside under `{PGO_TRAINING_HOST_SUFFIX}`"
            ));
        }
        if !path.starts_with(PGO_TRAINING_PATH_PREFIX) {
            violations.push(format!(
                "PGO training workload `{id}` path `{path}` must start with `{PGO_TRAINING_PATH_PREFIX}`"
            ));
        }
        for &reserved in &self.hosts {
            if host_overlaps_reserved(host, reserved) {
                violations.push(format!(
                    "PGO training workload `{id}` host `{host}` overlaps reserved Layer 3 host `{reserved}`"
                ));
            }
        }
        for &reserved_path in &self.paths {
            if paths_overlap(path, reserved_path) {
                violations.push(format!(
                    "PGO training workload `{id}` path `{path}` overlaps reserved Layer 3 path `{reserved_path}`"
                ));
            }
        }
        violations
    }
}

fn host_overlaps_reserved(host: &str, reserved: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    let reserved_lower = reserved.to_ascii_lowercase();
    if let Some((prefix, suffix)) = reserved_lower.split_once('*') {
        host_lower.starts_with(prefix) && host_lower.ends_with(suffix)
    } else {
        host_lower == reserved_lower || host_lower.contains(&reserved_lower)
    }
}

fn paths_overlap(path: &str, reserved: &str) -> bool {
    path.starts_with(reserved) || reserved.starts_with(path)
}

/// Fail-closed PGO disjointness check invoked by every `xtask pgo` command.
pub(crate) fn verify_workload_disjointness() -> Result<()> {
    let mut violations = Vec::new();
    if let Err(errs) = verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &TOUCHING) {
        violations.extend(errs);
    }
    if let Err(errs) = verify_training_descriptors_disjoint(&TRAINING.map(Workload::descriptor)) {
        violations.extend(errs);
    }
    if !violations.is_empty() {
        bail!(
            "PGO workload disjointness violation: {}",
            violations.join("; ")
        );
    }
    Ok(())
}

/// Synchronous local loopback HTTP/1.1 server serving strictly held-out
/// `.pgo-train.invalid` corpora for PGO training crawls (never `scale.test`).
pub(crate) struct PgoTrainingServer {
    addr: SocketAddr,
    desc: WorkloadDescriptor,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PgoTrainingServer {
    /// Binds a loopback listener serving `desc`'s synthetic HTML corpus after
    /// verifying `desc` is strictly disjoint from all Layer 3 reserved hosts
    /// and paths.
    pub(crate) fn start(desc: WorkloadDescriptor, rich_extract: bool) -> Result<Self> {
        if let Err(errs) = verify_training_descriptors_disjoint(&[desc]) {
            bail!(
                "refusing to start PGO training server for `{}`: {}",
                desc.id,
                errs.join("; ")
            );
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .context("binding loopback PGO training HTTP server")?;
        let addr = listener
            .local_addr()
            .context("reading PGO training server address")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let accept_thread = thread::Builder::new()
            .name(format!("pgo-http-{}", desc.id))
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while let Ok((stream, _peer)) = listener.accept() {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let worker_stop = Arc::clone(&stop_flag);
                    if let Ok(handle) = thread::Builder::new()
                        .name("pgo-http-conn".to_owned())
                        .spawn(move || {
                            serve_connection(stream, desc, rich_extract, &worker_stop);
                        })
                    {
                        workers.push(handle);
                    }
                }
                for handle in workers {
                    let _ = handle.join();
                }
            })
            .context("spawning PGO training HTTP accept thread")?;
        Ok(Self {
            addr,
            desc,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub(crate) fn ip(&self) -> String {
        self.addr.ip().to_string()
    }

    #[cfg(test)]
    pub(crate) fn port(&self) -> u16 {
        self.addr.port()
    }

    pub(crate) fn start_url(&self) -> String {
        format!(
            "http://{}:{}{}page-0.html",
            self.desc.host,
            self.addr.port(),
            self.desc.path_prefix
        )
    }
}

impl Drop for PgoTrainingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

struct ParsedRequest {
    method: String,
    target: String,
    host: Option<String>,
    close_conn: bool,
}

enum ReadRequest {
    Parsed(ParsedRequest),
    BadRequest,
    Eof,
}

fn read_http_request(
    reader: &mut BufReader<std::net::TcpStream>,
    request_line: &mut String,
    header_line: &mut String,
) -> ReadRequest {
    loop {
        request_line.clear();
        match reader.read_line(request_line) {
            Ok(0) | Err(_) => return ReadRequest::Eof,
            Ok(_) => {}
        }
        let trimmed = request_line.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            break;
        }
    }
    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let (Some(method), Some(raw_target), Some(version)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return ReadRequest::BadRequest;
    };
    let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");
    let mut host = None;
    loop {
        header_line.clear();
        match reader.read_line(header_line) {
            Ok(0) => {
                close_conn = true;
                break;
            }
            Err(_) => return ReadRequest::Eof,
            Ok(_) => {
                let header = header_line.trim_end_matches(['\r', '\n']);
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    let (name, value) = (name.trim(), value.trim());
                    if name.eq_ignore_ascii_case("connection") {
                        if value.eq_ignore_ascii_case("close") {
                            close_conn = true;
                        } else if value.eq_ignore_ascii_case("keep-alive") {
                            close_conn = false;
                        }
                    } else if name.eq_ignore_ascii_case("host") {
                        host = Some(value.to_owned());
                    }
                }
            }
        }
    }
    ReadRequest::Parsed(ParsedRequest {
        method: method.to_owned(),
        target: raw_target.to_owned(),
        host,
        close_conn,
    })
}

fn serve_connection(
    mut stream: std::net::TcpStream,
    desc: WorkloadDescriptor,
    rich_extract: bool,
    stop: &AtomicBool,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut request_line = String::new();
    let mut header_line = String::new();

    while !stop.load(Ordering::Acquire) {
        let req = match read_http_request(&mut reader, &mut request_line, &mut header_line) {
            ReadRequest::Parsed(req) => req,
            ReadRequest::BadRequest => {
                let _ = write_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    b"bad request",
                    true,
                    false,
                );
                break;
            }
            ReadRequest::Eof => break,
        };

        let is_head = req.method.eq_ignore_ascii_case("HEAD");
        if !req.method.eq_ignore_ascii_case("GET") && !is_head {
            if write_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                b"",
                req.close_conn,
                is_head,
            )
            .is_err()
                || req.close_conn
            {
                break;
            }
            continue;
        }

        if let Some(ref host_val) = req.host {
            let host_only = host_val.split(':').next().unwrap_or(host_val.as_str());
            if !host_only.eq_ignore_ascii_case(desc.host) {
                let _ = write_response(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    b"host outside PGO training namespace",
                    true,
                    is_head,
                );
                break;
            }
        }

        let path = req.target.split('?').next().unwrap_or(req.target.as_str());
        let write_result = if path == "/robots.txt" {
            write_response(
                &mut stream,
                "200 OK",
                "text/plain; charset=utf-8",
                b"User-agent: *\nAllow: /\n",
                req.close_conn,
                is_head,
            )
        } else if let Some(page_num) = parse_training_page(path, desc.path_prefix, desc.units) {
            let body = render_training_page(desc, page_num, rich_extract);
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                body.as_bytes(),
                req.close_conn,
                is_head,
            )
        } else {
            write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"",
                req.close_conn,
                is_head,
            )
        };

        if write_result.is_err() || req.close_conn {
            break;
        }
    }
}

fn parse_training_page(path: &str, prefix: &str, units: u64) -> Option<u64> {
    let rest = path.strip_prefix(prefix)?;
    let digits = rest.strip_prefix("page-")?.strip_suffix(".html")?;
    let page: u64 = digits.parse().ok()?;
    (page < units).then_some(page)
}

fn write_response(
    writer: &mut impl std::io::Write,
    status: &str,
    content_type: &str,
    body: &[u8],
    close: bool,
    head_only: bool,
) -> std::io::Result<()> {
    let conn = if close { "close" } else { "keep-alive" };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    writer.write_all(header.as_bytes())?;
    if !head_only && !body.is_empty() {
        writer.write_all(body)?;
    }
    writer.flush()
}

const PGO_CORPUS_TERMS: [&str; 16] = [
    "scheduler",
    "frontier",
    "pipeline",
    "snapshot",
    "allocator",
    "tokenizer",
    "normalizer",
    "checkpoint",
    "transport",
    "buffer",
    "manifest",
    "digest",
    "lattice",
    "journal",
    "codec",
    "horizon",
];

fn next_splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn next_corpus_term(state: &mut u64) -> &'static str {
    PGO_CORPUS_TERMS[usize::try_from(next_splitmix64(state) % 16).unwrap_or(0)]
}

/// Generates a deterministic HTML page for `desc` at `page` (`0..desc.units`)
/// strictly inside `.pgo-train.invalid` / `/pgo-train/` with zero Layer 3
/// reserved hosts or page markers.
pub(crate) fn render_training_page(
    desc: WorkloadDescriptor,
    page: u64,
    rich_extract: bool,
) -> String {
    let mut state = desc
        .seed
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(page.wrapping_mul(0xBF58_476D_1CE4_E5B9));

    let mut targets = Vec::with_capacity(4);
    let mut push_unique = |candidate: u64| {
        if candidate < desc.units && candidate != page && !targets.contains(&candidate) {
            targets.push(candidate);
        }
    };
    if desc.units > 1 {
        push_unique((page + 1) % desc.units);
        push_unique(page.saturating_mul(2).saturating_add(1));
        push_unique(page.saturating_mul(2).saturating_add(2));
        push_unique(next_splitmix64(&mut state) % desc.units);
    }

    let mut html = String::with_capacity(if rich_extract { 2048 } else { 768 });
    let _ = writeln!(
        html,
        "<!doctype html>\n<html lang=\"en\" data-gf-pgo-train=\"1\" data-pgo-workload=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n<title>PGO Training {} Page {page}</title>",
        desc.id, desc.id
    );
    if rich_extract {
        let _ = writeln!(
            html,
            "<meta name=\"description\" content=\"Synthetic held-out PGO extraction document {page} for {}.\">\n<meta property=\"og:title\" content=\"PGO Document {page}\">\n<meta name=\"author\" content=\"PGO Corpus Generator\">",
            desc.id
        );
    }
    html.push_str("</head>\n<body>\n");
    if rich_extract {
        render_extract_body(&mut html, desc, page, &targets, &mut state);
    } else {
        render_mesh_body(&mut html, desc, page, &targets, &mut state);
    }
    html.push_str("</body>\n</html>\n");
    html
}

fn render_extract_body(
    html: &mut String,
    desc: WorkloadDescriptor,
    page: u64,
    targets: &[u64],
    state: &mut u64,
) {
    let _ = writeln!(
        html,
        "<article class=\"pgo-doc\" data-page=\"{page}\">\n<h1>PGO Corpus Document {page}</h1>"
    );
    for para in 0..6u64 {
        let w0 = next_corpus_term(state);
        let w1 = next_corpus_term(state);
        let w2 = next_corpus_term(state);
        let w3 = next_corpus_term(state);
        if para == 3 {
            let _ = writeln!(html, "<h2>Section {page}.{para}: {w0} and {w1}</h2>");
        }
        let _ = writeln!(
            html,
            "<p data-para=\"{para}\">Held-out PGO training paragraph {para} on page {page} exercises {w0}, {w1}, {w2}, and {w3} with deterministic synthetic prose for profile collection.</p>"
        );
    }
    let _ = writeln!(
        html,
        "<table><thead><tr><th>Metric</th><th>Value</th></tr></thead><tbody><tr><td>Page</td><td>{page}</td></tr><tr><td>Seed</td><td>{:#x}</td></tr></tbody></table>",
        desc.seed
    );
    html.push_str("<ul>");
    for target in targets {
        let _ = write!(
            html,
            "<li><a href=\"{}page-{target}.html\">Related document {target}</a></li>",
            desc.path_prefix
        );
    }
    html.push_str("</ul>\n</article>\n");
}

fn render_mesh_body(
    html: &mut String,
    desc: WorkloadDescriptor,
    page: u64,
    targets: &[u64],
    state: &mut u64,
) {
    let w0 = next_corpus_term(state);
    let w1 = next_corpus_term(state);
    let _ = writeln!(
        html,
        "<section class=\"pgo-mesh\" data-page=\"{page}\">\n<h1>PGO HTTP Mesh Node {page}</h1>\n<p>Synthetic held-out training node {page} covering {w0} and {w1}.</p>\n<nav class=\"pgo-links\">"
    );
    for target in targets {
        let _ = writeln!(
            html,
            "<a href=\"{}page-{target}.html\">Node {target}</a>",
            desc.path_prefix
        );
    }
    html.push_str("</nav>\n</section>\n");
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_pgo_crawl(
    desc: WorkloadDescriptor,
    rich_extract: bool,
    executables: &Executables<'_>,
) -> Result<f64> {
    let server = PgoTrainingServer::start(desc, rich_extract)?;
    let home = tempfile::Builder::new()
        .prefix("goodfetch-pgo-train-")
        .tempdir()
        .context("creating temporary home for PGO training crawl")?;
    let started = Instant::now();
    let mut cmd = Command::new(executables.foxhound);
    rss::scenario::as_shipped(&mut cmd, home.path(), executables.goodfetch_variables);
    let mut child = cmd
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawning Foxhound for PGO training `{}`", desc.id))?;
    let stdin = child.stdin.take().context("Foxhound's stdin is piped")?;
    let stdout = child.stdout.take().context("Foxhound's stdout is piped")?;
    let mut guard = ChildGuard::new(child);

    let mut engine = rss::crawl::Client::open(stdin, stdout, rss::crawl::ReadFailure::Reported)?;
    let concurrency = rss::crawl::CONCURRENCY;
    let run_settings = json!({
        "network": { "resolve": { desc.host: [server.ip()] } },
        "egress": { "private_ranges": [desc.host] },
        "fetch": { "tier": "http" },
        "politeness": {
            "sharing": "run",
            "domain": { "delay": 0, "concurrency": concurrency },
        },
        "crawl": { "handler": { "concurrency": concurrency } },
    });
    let formats = if rich_extract {
        json!({ "text": true, "metadata": true })
    } else {
        json!({})
    };
    engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": "crawl",
            "seeds": [{ "url": server.start_url(), "label": "page" }],
            "datasets": [],
            "extraction": { "formats": formats, "follow": "scope" },
            "settings": run_settings,
        }),
    )?;
    let report = engine.call("finish", "run.finish", &json!({ "run_id": "crawl" }))?;
    if report["lifecycle"] != "finished" || report["completeness"] != "complete" {
        bail!(
            "Foxhound PGO training crawl `{}` did not finish complete: {report}",
            desc.id
        );
    }
    let requests = report["usage"]["requests"].as_u64().unwrap_or_default();
    if requests < desc.units {
        bail!(
            "Foxhound PGO training crawl `{}` sent {requests} requests, fewer than {} pages",
            desc.id,
            desc.units
        );
    }
    engine.close()?;
    let mut child = guard.take().context("Foxhound child handle present")?;
    let status = child
        .wait()
        .with_context(|| format!("waiting for Foxhound PGO training `{}` to exit", desc.id))?;
    let seconds = started.elapsed().as_secs_f64();
    drop(server);
    if !status.success() {
        bail!(
            "Foxhound PGO training crawl `{}` exited with {status}",
            desc.id
        );
    }
    Ok(seconds)
}

fn run_rss_crawl(scenario: rss::scenario::Scenario, executables: &Executables<'_>) -> Result<f64> {
    let serving = rss::crawl::serve(executables.proving_ground, "none")?;
    let probe = std::env::current_exe().context("finding xtask's own executable")?;
    let started = Instant::now();
    let mut cmd = Command::new(probe);
    for var in executables.goodfetch_variables {
        cmd.env_remove(var);
    }
    let status = cmd
        .args(["rss", "probe", "--scenario", scenario.name()])
        .args(["--needs", "foxhound", "--address", &serving.address, "--"])
        .arg(executables.foxhound)
        .args(scenario.arguments())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .context("running xtask rss probe for held-out PGO validation")?;
    let seconds = started.elapsed().as_secs_f64();
    drop(serving);
    if !status.success() {
        bail!("xtask rss probe of {} failed", scenario.name());
    }
    Ok(seconds)
}

fn run_collie_probe(
    scenario: rss::scenario::Scenario,
    executables: &Executables<'_>,
) -> Result<f64> {
    let probe = std::env::current_exe().context("finding xtask's own executable")?;
    let started = Instant::now();
    let mut cmd = Command::new(probe);
    for var in executables.goodfetch_variables {
        cmd.env_remove(var);
    }
    cmd.env("GOODFETCH_BROWSERS_PATH", executables.browser);
    let status = cmd
        .args(["rss", "probe", "--scenario", scenario.name()])
        .args(["--needs", "collie", "--"])
        .arg(executables.collie)
        .args(scenario.arguments())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| {
            format!(
                "running xtask rss probe for Collie PGO ({})",
                scenario.name()
            )
        })?;
    let seconds = started.elapsed().as_secs_f64();
    if !status.success() {
        bail!("xtask rss probe of {} failed", scenario.name());
    }
    Ok(seconds)
}

/// Locates Chrome for Testing in the local cache if present.
pub(crate) fn browser() -> PathBuf {
    if let Some(explicit) = std::env::var_os("GOODFETCH_BROWSERS_PATH").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cache = PathBuf::from(&home).join(".cache").join("goodfetch");
        if cache.exists() {
            return cache;
        }
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("goodfetch")
            .join("browsers");
    }
    PathBuf::from(".")
}

/// Computes the exact median of `values`.
pub(crate) fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_out_pgo_workloads_are_disjoint_from_layer3_competitive_hosts() {
        assert!(
            verify_workload_disjointness().is_ok(),
            "canonical PGO workloads must pass disjointness verification"
        );
        assert_ne!(Workload::HttpMesh, Workload::HeldOutCrawl100);
        assert_eq!(TRAINING.len(), 3);
        assert_eq!(HELD_OUT.len(), 2);
    }

    // Keep the training suffix valid so only the reserved host excludes the workload.
    #[rstest::rstest]
    #[case::scale("scale.test.pgo-train.invalid")]
    #[case::access("access.test.pgo-train.invalid")]
    #[case::access_localhost("access.localhost.pgo-train.invalid")]
    #[case::challenges("challenges.test.pgo-train.invalid")]
    fn training_rejects_hosts_overlapping_layer3_workloads(#[case] host: &'static str) {
        let workload = WorkloadDescriptor {
            host,
            ..Workload::HttpMesh.descriptor()
        };

        let result = verify_training_descriptors_disjoint(&[workload]);

        assert!(result.is_err());
    }

    #[test]
    fn training_and_held_out_workloads_are_strictly_disjoint() {
        for held_out in HELD_OUT {
            assert!(
                !TRAINING.contains(&held_out),
                "HELD_OUT workload `{held_out:?}` must never appear in TRAINING"
            );
            assert!(
                !TOUCHING.contains(&held_out),
                "HELD_OUT workload `{held_out:?}` must never appear in TOUCHING"
            );
        }
        assert_eq!(
            verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &TOUCHING),
            Ok(())
        );
    }

    #[test]
    fn disjointness_verifier_rejects_overlapping_training_and_held_out_sets() {
        let overlapping_held_out = [Workload::HttpMesh, Workload::HeldOutCollieDaemon];
        let errs = verify_workload_sets_disjoint(&TRAINING, &overlapping_held_out, &TOUCHING)
            .expect_err("overlap between TRAINING and HELD_OUT must fail closed");
        assert!(
            errs.iter().any(|e| e.contains("overlaps TRAINING")),
            "expected overlap diagnostic, got {errs:?}"
        );

        let leaking_touch = [Workload::HeldOutCrawl100];
        let touch_errs = verify_workload_sets_disjoint(&TRAINING, &HELD_OUT, &leaking_touch)
            .expect_err("TOUCHING containing a HELD_OUT workload must fail closed");
        assert!(
            touch_errs.iter().any(|e| e.contains("overlaps HELD_OUT")),
            "expected touch overlap diagnostic, got {touch_errs:?}"
        );

        let dup_train = [Workload::HttpMesh, Workload::HttpMesh];
        let dup_errs = verify_workload_sets_disjoint(&dup_train, &HELD_OUT, &TOUCHING)
            .expect_err("duplicate TRAINING entries must fail closed");
        assert!(
            dup_errs.iter().any(|e| e.contains("duplicate")),
            "expected duplicate diagnostic, got {dup_errs:?}"
        );
    }

    #[test]
    fn training_never_uses_scale_test_or_any_layer3_reserved_host() {
        for workload in TRAINING {
            let desc = workload.descriptor();
            assert_ne!(
                desc.host, "scale.test",
                "PGO training workload `{}` must never train against scale.test",
                desc.id
            );
            assert_eq!(
                desc.seed & 0xFFFF_FF00_0000_0000,
                PGO_TRAINING_SEED_BASE,
                "PGO training workload `{}` seed must reside in PGO_TRAINING_SEED_BASE",
                desc.id
            );
            if !desc.host.is_empty() {
                assert!(
                    desc.host.ends_with(PGO_TRAINING_HOST_SUFFIX),
                    "PGO training workload `{}` host `{}` must reside under `{PGO_TRAINING_HOST_SUFFIX}`",
                    desc.id,
                    desc.host
                );
                assert!(
                    desc.path_prefix.starts_with(PGO_TRAINING_PATH_PREFIX),
                    "PGO training workload `{}` path `{}` must start with `{PGO_TRAINING_PATH_PREFIX}`",
                    desc.id,
                    desc.path_prefix
                );
            }
        }

        // Injecting every reserved Layer 3 host (including scale.test) must fail closed.
        for &reserved in &Layer3Exclusions::published().unwrap().hosts {
            let bad = WorkloadDescriptor {
                id: "leaking-host",
                product: "foxhound",
                host: reserved,
                path_prefix: "/pgo-train/bad/",
                seed: PGO_TRAINING_SEED_BASE | 0x00FF,
                units: 10,
            };
            let errs = verify_training_descriptors_disjoint(&[bad])
                .expect_err("reserved Layer 3 host must fail closed");
            assert!(
                errs.iter().any(|e| e.contains(reserved)),
                "expected violation naming `{reserved}`, got {errs:?}"
            );
        }
    }

    #[test]
    fn pgo_training_server_serves_disjoint_corpus_and_rejects_layer3_hosts() {
        use std::io::{Read as _, Write as _};

        // Server refuses to start on scale.test.
        let bad_desc = Workload::HeldOutCrawl100.descriptor();
        assert!(
            PgoTrainingServer::start(bad_desc, false).is_err(),
            "PgoTrainingServer must refuse scale.test descriptor"
        );

        let desc = Workload::ExtractCorpus.descriptor();
        let server = PgoTrainingServer::start(desc, true).expect("start training server");
        assert!(server.start_url().contains(PGO_TRAINING_HOST_SUFFIX));
        assert!(server.start_url().contains(PGO_TRAINING_PATH_PREFIX));

        let send = |request: &str| -> String {
            let mut stream = std::net::TcpStream::connect((server.ip().as_str(), server.port()))
                .expect("connect to training server");
            stream.write_all(request.as_bytes()).expect("write request");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        };

        let robots = send(&format!(
            "GET /robots.txt HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            desc.host
        ));
        assert!(robots.starts_with("HTTP/1.1 200 OK"), "{robots}");
        assert!(robots.contains("Allow: /"), "{robots}");

        let page0 = send(&format!(
            "GET {}page-0.html HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            desc.path_prefix, desc.host
        ));
        assert!(page0.starts_with("HTTP/1.1 200 OK"), "{page0}");
        assert!(page0.contains("data-gf-pgo-train=\"1\""), "{page0}");
        assert!(page0.contains("page-1.html"), "{page0}");
        for &reserved in &Layer3Exclusions::published().unwrap().hosts {
            assert!(
                !page0.contains(reserved),
                "training HTML must never reference reserved host `{reserved}`"
            );
        }

        // Request claiming Host: scale.test is rejected with 403 Forbidden.
        let forbidden = send(&format!(
            "GET {}page-0.html HTTP/1.1\r\nHost: scale.test\r\nConnection: close\r\n\r\n",
            desc.path_prefix
        ));
        assert!(
            forbidden.starts_with("HTTP/1.1 403 Forbidden"),
            "{forbidden}"
        );
    }
}
