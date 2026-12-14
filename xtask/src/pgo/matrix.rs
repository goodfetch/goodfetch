//! `xtask pgo matrix`: on-demand musl-PIE vs glibc cold-start and
//! install-to-first-verified-page comparison matrix (Spec #4669, #4686).
//!
//! Runs interleaved AB/BA paired trials of `musl-pie` and `glibc` binaries
//! against a local Proving ground and emits Spec #4659-compatible structured
//! JSON with tagged `Metric<T>` values and `HostIdentityHard` (plus
//! deterministic `host_hard_hash`).
//!
//! Size: one cohesive `xtask pgo matrix` command combining its Spec #4659
//! report schema, Proving ground + Foxhound/Collie JSON-RPC trial driver, host
//! identity probe, and unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: matrix benchmarks spawn child processes and read /proc host metadata (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use clap::Args;
use goodfetch_protocol::catalog::Product;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::training;
use crate::environment::Environment;
use crate::output;
use crate::quiet_host::{QuietHostOptions, acquire_quiet_host};
use crate::rss::scenario::{as_shipped, hello_line};
use crate::test_tools::{Tool, ToolManifest};

const MATRIX_SCHEMA_VERSION: u32 = 1;
const HOST_HARD_HASH_DOMAIN: &[u8] = b"goodfetch-bench.host-identity-hard.v1\0";

#[derive(Args)]
pub(crate) struct Arguments {
    /// Tool manifest naming the static musl-PIE Product executable(s).
    #[arg(long)]
    musl: PathBuf,
    /// Tool manifest naming the glibc Product executable(s).
    #[arg(long)]
    glibc: PathBuf,
    /// Optional `.tar.xz` release archive for the musl-PIE binary to include
    /// unpack/install latency in `install_to_first_verified_page_ms`.
    #[arg(long)]
    musl_archive: Option<PathBuf>,
    /// Optional `.tar.xz` release archive for the glibc binary to include
    /// unpack/install latency in `install_to_first_verified_page_ms`.
    #[arg(long)]
    glibc_archive: Option<PathBuf>,
    /// Tool manifest naming `proving_ground` (starts a local Proving ground
    /// server when `--proving-ground-url` is not supplied).
    #[arg(long)]
    proving_ground: Option<PathBuf>,
    /// Direct URL of an already-running local Proving ground HTTP endpoint.
    #[arg(long)]
    proving_ground_url: Option<String>,
    /// Product(s) to compare (`collie`, `foxhound`); defaults to every Product
    /// present in both manifests.
    #[arg(long = "product")]
    products: Vec<String>,
    /// Interleaved AB/BA paired trials per Product.
    #[arg(long, default_value_t = 5)]
    trials: u32,
    /// Optional path to write the structured JSON report (also printed on stdout).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Explicit non-publishable dev override for the quiet-share host lock.
    #[arg(long)]
    allow_dev_slot: bool,
    /// Optional explicit quiet-share host lock path override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
}

/// Reason why a telemetry [`Metric`] could not be measured (Spec #4659).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum MissingReason {
    NotInstrumented,
    ProcessExitedBeforeSample,
    NoSamplesCollected,
    SourceUnavailable { detail: String },
}

/// Tagged telemetry measurement distinguishing real values from partial,
/// missing, denied, unsupported, or not-applicable counters (Spec #4659).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub(crate) enum Metric<T> {
    Measured(T),
    Partial { value: T, reason: String },
    Missing(MissingReason),
    Denied,
    Unsupported,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransparentHugePagesState {
    Always,
    Madvise,
    Never,
    Unsupported,
    Unknown,
}

impl TransparentHugePagesState {
    const fn label(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Madvise => "madvise",
            Self::Never => "never",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OptimizationFlag {
    Enabled,
    Disabled,
}

impl OptimizationFlag {
    const fn label(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PgoDisclosure {
    Enabled { training_workloads: String },
    Disabled,
}

/// Immutable hardware, kernel, frequency/THP policy, and build equivalence tier
/// hashed deterministically into `host_hard_hash` (Spec #4659 wire-compatible).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostIdentityHard {
    pub(crate) arch: String,
    pub(crate) os: String,
    pub(crate) kernel: String,
    pub(crate) cpu_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_stepping: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_microcode: Option<String>,
    pub(crate) logical_cpus: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) smt_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) numa_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) physical_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_governor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) turbo_enabled: Option<bool>,
    pub(crate) thp_state: TransparentHugePagesState,
    pub(crate) allocator: String,
    pub(crate) build_profile: String,
    pub(crate) pgo: PgoDisclosure,
    pub(crate) symbol_ordering: OptimizationFlag,
}

impl HostIdentityHard {
    /// Deterministic SHA-256 (`sha256:<64-hex>`) matching `goodfetch-bench`
    /// and `goodfetch-kennel-measure` byte-for-byte.
    pub(crate) fn host_hard_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(HOST_HARD_HASH_DOMAIN);
        hash_str(&mut hasher, "arch", &self.arch);
        hash_str(&mut hasher, "os", &self.os);
        hash_str(&mut hasher, "kernel", &self.kernel);
        hash_str(&mut hasher, "cpu_model", &self.cpu_model);
        hash_opt_str(&mut hasher, "cpu_stepping", self.cpu_stepping.as_deref());
        hash_opt_str(&mut hasher, "cpu_microcode", self.cpu_microcode.as_deref());
        hash_u64(
            &mut hasher,
            "logical_cpus",
            u64::try_from(self.logical_cpus).unwrap_or(u64::MAX),
        );
        hash_opt_bool(&mut hasher, "smt_enabled", self.smt_enabled);
        hash_opt_u64(&mut hasher, "numa_nodes", self.numa_nodes.map(u64::from));
        hash_opt_u64(
            &mut hasher,
            "physical_memory_bytes",
            self.physical_memory_bytes,
        );
        hash_opt_str(&mut hasher, "cpu_governor", self.cpu_governor.as_deref());
        hash_opt_bool(&mut hasher, "turbo_enabled", self.turbo_enabled);
        hash_str(&mut hasher, "thp_state", self.thp_state.label());
        hash_str(&mut hasher, "allocator", &self.allocator);
        hash_str(&mut hasher, "build_profile", &self.build_profile);
        match &self.pgo {
            PgoDisclosure::Disabled => {
                hash_str(&mut hasher, "pgo", "disabled");
                hash_opt_str(&mut hasher, "pgo_training", None);
            }
            PgoDisclosure::Enabled { training_workloads } => {
                hash_str(&mut hasher, "pgo", "enabled");
                hash_opt_str(&mut hasher, "pgo_training", Some(training_workloads));
            }
        }
        hash_str(&mut hasher, "symbol_ordering", self.symbol_ordering.label());

        let digest = hasher.finalize();
        let mut out = String::with_capacity("sha256:".len() + digest.len() * 2);
        out.push_str("sha256:");
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostIdentitySoft {
    pub(crate) hardware: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hostname: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) transient_notes: BTreeMap<String, String>,
    pub(crate) reproduction_command: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct VariantMetrics {
    pub(crate) libc: String,
    pub(crate) cold_start_ms: Metric<f64>,
    pub(crate) install_unpack_ms: Metric<f64>,
    pub(crate) first_verified_page_ms: Metric<f64>,
    pub(crate) install_to_first_verified_page_ms: Metric<f64>,
    pub(crate) cold_start_samples_ms: Vec<f64>,
    pub(crate) install_to_first_verified_page_samples_ms: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MatrixEntry {
    pub(crate) product: String,
    pub(crate) trials: u32,
    pub(crate) musl_pie: VariantMetrics,
    pub(crate) glibc: VariantMetrics,
    /// Median paired delta `(musl_pie / glibc - 1.0) * 100.0` (negative = musl-PIE faster).
    pub(crate) cold_start_delta_pct: Metric<f64>,
    /// Median paired delta `(musl_pie / glibc - 1.0) * 100.0` (negative = musl-PIE faster).
    pub(crate) install_to_first_verified_page_delta_pct: Metric<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MatrixReport {
    pub(crate) schema_version: u32,
    pub(crate) host_hard_hash: String,
    pub(crate) host_identity_hard: HostIdentityHard,
    pub(crate) host_identity_soft: HostIdentitySoft,
    pub(crate) proving_ground_url: String,
    pub(crate) entries: Vec<MatrixEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Variant {
    MuslPie,
    Glibc,
}

struct SampleMs {
    cold_start: f64,
    install_unpack: Option<f64>,
    first_verified_page: f64,
    install_to_first_verified_page: f64,
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    fn wait_clean(mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .expect("invariant: ChildGuard holds child until wait_clean or drop");
        child.wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Deserialize)]
struct ServeLine {
    address: String,
}

struct ProvingGroundTarget {
    url: String,
    host: String,
    resolve_ip: Option<String>,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    if arguments.trials == 0 {
        bail!("--trials is at least 1");
    }
    let quiet_host = QuietHostOptions {
        allow_dev_slot: arguments.allow_dev_slot,
        lock_path: arguments
            .lock_path
            .as_deref()
            .map(|path| environment.path(path)),
    };
    let _host_lock = acquire_quiet_host(&environment.root, "xtask-pgo-matrix", &quiet_host)?;

    let musl = ToolManifest::read(&environment.path(&arguments.musl))?;
    let glibc = ToolManifest::read(&environment.path(&arguments.glibc))?;
    let musl_archive = arguments
        .musl_archive
        .as_deref()
        .map(|path| environment.path(path));
    let glibc_archive = arguments
        .glibc_archive
        .as_deref()
        .map(|path| environment.path(path));

    let products = resolve_products(&arguments.products, &musl, &glibc)?;
    if products.is_empty() {
        bail!("neither --musl nor --glibc manifest contains a matching Product executable");
    }

    let (target, _pg_guard) = start_or_resolve_proving_ground(arguments, environment)?;

    let mut entries = Vec::with_capacity(products.len());
    for product in products {
        let tool = Tool::of_product(product);
        let musl_bin = musl.path(tool)?;
        let glibc_bin = glibc.path(tool)?;
        let entry = measure_product(
            product,
            musl_bin,
            glibc_bin,
            musl_archive.as_deref(),
            glibc_archive.as_deref(),
            &target,
            arguments.trials,
            &environment.goodfetch_variables,
        )?;
        entries.push(entry);
    }

    let host_identity_hard = probe_host_identity_hard();
    let host_hard_hash = host_identity_hard.host_hard_hash();
    let host_identity_soft = probe_host_identity_soft(arguments);
    let report = MatrixReport {
        schema_version: MATRIX_SCHEMA_VERSION,
        host_hard_hash,
        host_identity_hard,
        host_identity_soft,
        proving_ground_url: target.url,
        entries,
    };

    let json = serde_json::to_string_pretty(&report).context("serializing PGO matrix report")?;
    if let Some(out) = &arguments.out {
        let out_path = environment.path(out);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&out_path, format!("{json}\n"))
            .with_context(|| format!("writing {}", out_path.display()))?;
    }
    output::line(&json);
    Ok(ExitCode::SUCCESS)
}

fn resolve_products(
    requested: &[String],
    musl: &ToolManifest,
    glibc: &ToolManifest,
) -> Result<Vec<Product>> {
    if requested.is_empty() {
        let mut found = Vec::new();
        for product in [Product::Collie, Product::Foxhound] {
            let tool = Tool::of_product(product);
            if musl.get(tool).is_some() && glibc.get(tool).is_some() {
                found.push(product);
            }
        }
        return Ok(found);
    }
    let mut products = Vec::with_capacity(requested.len());
    for raw in requested {
        match raw.as_str() {
            "collie" => products.push(Product::Collie),
            "foxhound" => products.push(Product::Foxhound),
            other => bail!("unknown --product `{other}`; expected `collie` or `foxhound`"),
        }
    }
    Ok(products)
}

/// Proving ground seed matching `xtask::rss::crawl`.
const PROVING_GROUND_SEED: &str = "1574";

fn start_or_resolve_proving_ground(
    arguments: &Arguments,
    environment: &Environment,
) -> Result<(ProvingGroundTarget, Option<ChildGuard>)> {
    if let Some(url) = &arguments.proving_ground_url {
        let host = extract_url_host(url)
            .with_context(|| format!("extracting host from --proving-ground-url `{url}`"))?;
        return Ok((
            ProvingGroundTarget {
                url: url.clone(),
                host,
                resolve_ip: None,
            },
            None,
        ));
    }
    let Some(pg_manifest) = &arguments.proving_ground else {
        bail!("pass either --proving-ground <manifest> or --proving-ground-url <url>");
    };
    let manifest = ToolManifest::read(&environment.path(pg_manifest))?;
    let pg_bin = manifest.path(Tool::ProvingGround)?;
    let child = Command::new(pg_bin)
        .args([
            "serve",
            "--seed",
            PROVING_GROUND_SEED,
            "--copy",
            "local",
            "--address",
            "127.0.0.1:0",
            "--network-profile",
            "none",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawning Proving ground {}", pg_bin.display()))?;
    let mut guard = ChildGuard::new(child);
    let stdout = guard
        .take_stdout()
        .context("Proving ground stdout is piped")?;
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    let bytes = reader
        .read_line(&mut first_line)
        .context("reading Proving ground ServeLine")?;
    if bytes == 0 {
        bail!("Proving ground exited before printing its ServeLine JSON");
    }
    let serve: ServeLine = serde_json::from_str(first_line.trim()).with_context(|| {
        format!(
            "parsing Proving ground ServeLine JSON: {}",
            first_line.trim()
        )
    })?;
    let (ip, port) = serve.address.rsplit_once(':').with_context(|| {
        format!(
            "Proving ground ServeLine address missing port: {}",
            serve.address
        )
    })?;
    let host = crate::rss::crawl::HOST.to_owned();
    let url = format!("http://{host}:{port}/sites/100/1");
    Ok((
        ProvingGroundTarget {
            url,
            host,
            resolve_ip: Some(ip.to_owned()),
        },
        Some(guard),
    ))
}

fn extract_url_host(url: &str) -> Result<String> {
    let without_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| anyhow::anyhow!("expected http:// or https:// URL, got `{url}`"))?;
    let authority = without_scheme.split('/').next().unwrap_or("");
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed
            .split(']')
            .next()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| anyhow::anyhow!("malformed IPv6 host in `{url}`"))?
    } else {
        authority
            .split(':')
            .next()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing host in `{url}`"))?
    };
    Ok(host.to_owned())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single matrix measurement entry point pairing musl-PIE and glibc binaries with optional archives"
)]
fn measure_product(
    product: Product,
    musl_bin: &Path,
    glibc_bin: &Path,
    musl_archive: Option<&Path>,
    glibc_archive: Option<&Path>,
    target: &ProvingGroundTarget,
    trials: u32,
    goodfetch_variables: &[OsString],
) -> Result<MatrixEntry> {
    let cap = usize::try_from(trials).unwrap_or(0);
    let mut musl_samples = Vec::with_capacity(cap);
    let mut glibc_samples = Vec::with_capacity(cap);
    let mut cold_deltas = Vec::with_capacity(cap);
    let mut install_deltas = Vec::with_capacity(cap);

    for block in 0..trials {
        let order = if block.is_multiple_of(2) {
            [Variant::MuslPie, Variant::Glibc]
        } else {
            [Variant::Glibc, Variant::MuslPie]
        };
        let mut musl_sample = None;
        let mut glibc_sample = None;
        for variant in order {
            let sample = match variant {
                Variant::MuslPie => {
                    measure_once(product, musl_bin, musl_archive, target, goodfetch_variables)?
                }
                Variant::Glibc => measure_once(
                    product,
                    glibc_bin,
                    glibc_archive,
                    target,
                    goodfetch_variables,
                )?,
            };
            match variant {
                Variant::MuslPie => musl_sample = Some(sample),
                Variant::Glibc => glibc_sample = Some(sample),
            }
        }
        let (Some(m), Some(g)) = (musl_sample, glibc_sample) else {
            bail!("matrix block {block} did not record both musl-PIE and glibc samples");
        };
        cold_deltas.push((m.cold_start / g.cold_start - 1.0) * 100.0);
        install_deltas.push(
            (m.install_to_first_verified_page / g.install_to_first_verified_page - 1.0) * 100.0,
        );
        musl_samples.push(m);
        glibc_samples.push(g);
    }

    let musl_pie = summarize_variant("musl-pie", &musl_samples, musl_archive.is_some());
    let glibc = summarize_variant("glibc", &glibc_samples, glibc_archive.is_some());

    Ok(MatrixEntry {
        product: product.as_str().to_owned(),
        trials,
        musl_pie,
        glibc,
        cold_start_delta_pct: Metric::Measured(training::median(&cold_deltas)),
        install_to_first_verified_page_delta_pct: Metric::Measured(training::median(
            &install_deltas,
        )),
    })
}

fn summarize_variant(libc: &str, samples: &[SampleMs], has_archive: bool) -> VariantMetrics {
    let cold: Vec<f64> = samples.iter().map(|s| s.cold_start).collect();
    let first_page: Vec<f64> = samples.iter().map(|s| s.first_verified_page).collect();
    let total: Vec<f64> = samples
        .iter()
        .map(|s| s.install_to_first_verified_page)
        .collect();
    let unpack_values: Vec<f64> = samples.iter().filter_map(|s| s.install_unpack).collect();

    let install_unpack_ms = if unpack_values.is_empty() {
        Metric::NotApplicable
    } else {
        Metric::Measured(training::median(&unpack_values))
    };
    let install_to_first_verified_page_ms = if has_archive {
        Metric::Measured(training::median(&total))
    } else {
        Metric::Partial {
            value: training::median(&total),
            reason: "binary-only run without release archive unpack".to_owned(),
        }
    };

    VariantMetrics {
        libc: libc.to_owned(),
        cold_start_ms: Metric::Measured(training::median(&cold)),
        install_unpack_ms,
        first_verified_page_ms: Metric::Measured(training::median(&first_page)),
        install_to_first_verified_page_ms,
        cold_start_samples_ms: cold,
        install_to_first_verified_page_samples_ms: total,
    }
}

fn measure_once(
    product: Product,
    binary: &Path,
    archive: Option<&Path>,
    target: &ProvingGroundTarget,
    goodfetch_variables: &[OsString],
) -> Result<SampleMs> {
    let cold_start = measure_cold_start_hello(product, binary, goodfetch_variables)?;

    let scratch = tempfile::tempdir().context("creating matrix scratch directory")?;
    let (install_unpack, page_binary) = if let Some(archive_path) = archive {
        let unpack_start = Instant::now();
        let extracted = extract_archive_and_locate(archive_path, scratch.path(), product)?;
        let unpack_ms = unpack_start.elapsed().as_secs_f64() * 1000.0;
        (Some(unpack_ms), extracted)
    } else {
        (None, binary.to_path_buf())
    };

    let first_verified_page =
        measure_first_verified_page(product, &page_binary, target, goodfetch_variables)?;
    let install_to_first_verified_page = install_unpack.unwrap_or(0.0) + first_verified_page;

    Ok(SampleMs {
        cold_start,
        install_unpack,
        first_verified_page,
        install_to_first_verified_page,
    })
}

fn measure_cold_start_hello(
    product: Product,
    binary: &Path,
    goodfetch_variables: &[OsString],
) -> Result<f64> {
    let home = tempfile::tempdir().context("creating engine data directory")?;
    let hello = hello_line(product)?;
    let start = Instant::now();
    let mut cmd = Command::new(binary);
    as_shipped(&mut cmd, home.path(), goodfetch_variables);
    let child = cmd
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawning {} for cold-start hello", binary.display()))?;
    let mut guard = ChildGuard::new(child);
    {
        let mut stdin = guard.take_stdin().context("engine stdin is piped")?;
        stdin.write_all(&hello).context("writing hello request")?;
        stdin.flush().context("flushing hello request")?;
    }
    let stdout = guard.take_stdout().context("engine stdout is piped")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .context("reading hello response")?;
    let status = guard
        .wait_clean()
        .context("waiting for cold-start engine")?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    if read == 0 {
        bail!("{} exited without answering hello", binary.display());
    }
    let parsed: serde_json::Value = serde_json::from_str(line.trim())
        .with_context(|| format!("parsing hello response from {}", binary.display()))?;
    if parsed.get("error").is_some() || parsed.get("result").is_none() {
        bail!(
            "{} returned error on hello: {}",
            binary.display(),
            line.trim()
        );
    }
    if !status.success() {
        bail!(
            "{} exited with {status} after answering hello",
            binary.display()
        );
    }
    Ok(elapsed_ms)
}

fn rpc_call(
    stdin: &mut std::process::ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    binary: &Path,
    id: &str,
    method: &str,
    params: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut payload = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))?;
    payload.push(b'\n');
    stdin
        .write_all(&payload)
        .and_then(|()| stdin.flush())
        .with_context(|| format!("writing {method} to {}", binary.display()))?;

    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .with_context(|| format!("reading {method} response from {}", binary.display()))?;
        if bytes == 0 {
            bail!(
                "{} exited before answering `{method}` (id={id})",
                binary.display()
            );
        }
        let parsed: serde_json::Value = serde_json::from_str(line.trim()).with_context(|| {
            format!(
                "parsing JSON-RPC line from {} during `{method}`: {}",
                binary.display(),
                line.trim()
            )
        })?;
        if parsed.get("id").and_then(serde_json::Value::as_str) == Some(id) {
            if parsed.get("error").is_some() {
                bail!("{} `{method}` failed: {}", binary.display(), line.trim());
            }
            let Some(result) = parsed.get("result") else {
                bail!(
                    "{} `{method}` returned neither result nor error: {}",
                    binary.display(),
                    line.trim()
                );
            };
            return Ok(result.clone());
        }
    }
}

fn build_target_settings(target: &ProvingGroundTarget, foxhound_crawl: bool) -> serde_json::Value {
    let mut settings = serde_json::Map::new();
    if let Some(ip) = &target.resolve_ip {
        let mut resolve = serde_json::Map::new();
        resolve.insert(target.host.clone(), json!([ip]));
        settings.insert("network".to_owned(), json!({ "resolve": resolve }));
    }
    settings.insert(
        "egress".to_owned(),
        json!({ "private_ranges": [&target.host] }),
    );
    if foxhound_crawl {
        settings.insert("fetch".to_owned(), json!({ "tier": "http" }));
        settings.insert(
            "politeness".to_owned(),
            json!({
                "sharing": "run",
                "domain": { "delay": 0, "concurrency": 1 },
            }),
        );
        settings.insert(
            "crawl".to_owned(),
            json!({ "handler": { "concurrency": 1 } }),
        );
    }
    serde_json::Value::Object(settings)
}

fn drive_foxhound_first_page(
    stdin: &mut std::process::ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    binary: &Path,
    target: &ProvingGroundTarget,
) -> Result<()> {
    let run_settings = build_target_settings(target, true);
    rpc_call(
        stdin,
        reader,
        binary,
        "start",
        "crawl.start",
        &json!({
            "run_id": "matrix",
            "seeds": [{ "url": target.url, "label": "page" }],
            "datasets": [],
            "extraction": { "formats": {}, "follow": "none" },
            "settings": run_settings,
        }),
    )?;
    let report = rpc_call(
        stdin,
        reader,
        binary,
        "finish",
        "run.finish",
        &json!({ "run_id": "matrix" }),
    )?;
    if report["lifecycle"] != "finished" || report["completeness"] != "complete" {
        bail!(
            "{} crawl did not finish complete for {}: {report}",
            binary.display(),
            target.url
        );
    }
    let requests = report["usage"]["requests"].as_u64().unwrap_or_default();
    if requests < 1 {
        bail!(
            "{} crawl sent zero requests for {}: {report}",
            binary.display(),
            target.url
        );
    }
    Ok(())
}

fn drive_collie_first_page(
    stdin: &mut std::process::ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    binary: &Path,
    target: &ProvingGroundTarget,
) -> Result<()> {
    let run_settings = build_target_settings(target, false);
    rpc_call(
        stdin,
        reader,
        binary,
        "start",
        "run.start",
        &json!({
            "run_id": "matrix",
            "settings": run_settings,
        }),
    )?;
    let opened = rpc_call(
        stdin,
        reader,
        binary,
        "new-page",
        "run.new_page",
        &json!({
            "run_id": "matrix",
            "settings": {},
        }),
    )?;
    let page_id = opened["page_id"].as_str().with_context(|| {
        format!(
            "{} `run.new_page` returned no page_id: {opened}",
            binary.display()
        )
    })?;
    let navigated = rpc_call(
        stdin,
        reader,
        binary,
        "goto",
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": target.url,
            "wait_until": "load",
        }),
    )?;
    if let Some(status) = navigated["response"]["status"].as_u64()
        && status != 200
    {
        bail!(
            "{} `page.goto` returned HTTP {status} for {}: {navigated}",
            binary.display(),
            target.url
        );
    }
    rpc_call(
        stdin,
        reader,
        binary,
        "close-page",
        "page.close",
        &json!({ "page_id": page_id }),
    )?;
    rpc_call(
        stdin,
        reader,
        binary,
        "finish",
        "run.finish",
        &json!({ "run_id": "matrix" }),
    )?;
    Ok(())
}

fn measure_first_verified_page(
    product: Product,
    binary: &Path,
    target: &ProvingGroundTarget,
    goodfetch_variables: &[OsString],
) -> Result<f64> {
    let home = tempfile::tempdir().context("creating engine data directory")?;
    let hello = hello_line(product)?;

    let start = Instant::now();
    let mut cmd = Command::new(binary);
    as_shipped(&mut cmd, home.path(), goodfetch_variables);
    let child = cmd
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawning {} for first verified page", binary.display()))?;
    let mut guard = ChildGuard::new(child);
    let mut stdin = guard.take_stdin().context("engine stdin is piped")?;
    let stdout = guard.take_stdout().context("engine stdout is piped")?;
    let mut reader = BufReader::new(stdout);

    stdin.write_all(&hello).context("writing hello request")?;
    stdin.flush().context("flushing hello request")?;
    let mut hello_resp = String::new();
    if reader
        .read_line(&mut hello_resp)
        .context("reading hello response")?
        == 0
    {
        bail!("{} exited before answering hello", binary.display());
    }
    let hello_parsed: serde_json::Value =
        serde_json::from_str(hello_resp.trim()).with_context(|| {
            format!(
                "parsing hello response from {}: {}",
                binary.display(),
                hello_resp.trim()
            )
        })?;
    if hello_parsed.get("error").is_some() || hello_parsed.get("result").is_none() {
        bail!(
            "{} returned error on hello: {}",
            binary.display(),
            hello_resp.trim()
        );
    }

    match product {
        Product::Foxhound => drive_foxhound_first_page(&mut stdin, &mut reader, binary, target)?,
        Product::Collie => drive_collie_first_page(&mut stdin, &mut reader, binary, target)?,
    }

    drop(stdin);
    let status = guard
        .wait_clean()
        .with_context(|| format!("waiting for {} to exit", binary.display()))?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    if !status.success() {
        bail!(
            "{} exited with {status} after verifying first page at {}",
            binary.display(),
            target.url
        );
    }
    Ok(elapsed_ms)
}

fn extract_archive_and_locate(archive: &Path, dest: &Path, product: Product) -> Result<PathBuf> {
    if !archive.is_file() {
        bail!("release archive {} does not exist", archive.display());
    }
    // Verify the archive is readable & hashable before unpacking, matching installer flow.
    let _digest = super::sha256(archive)?;
    let status = Command::new("tar")
        .args(["-xJf"])
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .status()
        .with_context(|| format!("unpacking {}", archive.display()))?;
    if !status.success() {
        bail!("tar failed unpacking {}", archive.display());
    }
    let bin_name = format!("goodfetch-{}", product.as_str());
    let candidate = dest.join(&bin_name);
    if !candidate.is_file() {
        bail!(
            "unpacked archive {} did not contain `{bin_name}`",
            archive.display()
        );
    }
    Ok(candidate)
}

pub(crate) fn probe_host_identity_hard() -> HostIdentityHard {
    let arch = std::env::consts::ARCH.to_owned();
    let os = read_os_pretty_name().unwrap_or_else(|| std::env::consts::OS.to_owned());
    let kernel = command_line("uname", &["-sr"]).unwrap_or_else(|| "unknown".to_owned());
    let (cpu_model, cpu_stepping, cpu_microcode) = read_cpuinfo();
    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let smt_enabled = read_trimmed("/sys/devices/system/cpu/smt/active").map(|v| v == "1");
    let physical_memory_bytes = read_memtotal_bytes();
    let cpu_governor = read_trimmed("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    let thp_state = read_thp_state();

    HostIdentityHard {
        arch,
        os,
        kernel,
        cpu_model,
        cpu_stepping,
        cpu_microcode,
        logical_cpus,
        smt_enabled,
        numa_nodes: None,
        physical_memory_bytes,
        cpu_governor,
        turbo_enabled: None,
        thp_state,
        allocator: "mimalloc".to_owned(),
        build_profile: "release".to_owned(),
        pgo: PgoDisclosure::Disabled,
        symbol_ordering: OptimizationFlag::Disabled,
    }
}

fn probe_host_identity_soft(arguments: &Arguments) -> HostIdentitySoft {
    let mut notes = BTreeMap::new();
    notes.insert("comparison".to_owned(), "musl-pie-vs-glibc".to_owned());
    HostIdentitySoft {
        hardware: command_line("uname", &["-m"])
            .unwrap_or_else(|| std::env::consts::ARCH.to_owned()),
        hostname: command_line("hostname", &[]),
        transient_notes: notes,
        reproduction_command: format!(
            "cargo run --bin xtask -- pgo matrix --musl {} --glibc {} --trials {}",
            arguments.musl.display(),
            arguments.glibc.display(),
            arguments.trials
        ),
    }
}

fn read_os_pretty_name() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            return Some(rest.trim_matches('"').to_owned());
        }
    }
    None
}

fn read_cpuinfo() -> (String, Option<String>, Option<String>) {
    let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") else {
        return ("unknown".to_owned(), None, None);
    };
    let mut model = None;
    let mut stepping = None;
    let mut microcode = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "model name" | "Model" | "Hardware" if model.is_none() && !value.is_empty() => {
                model = Some(value.to_owned());
            }
            "stepping" if stepping.is_none() && !value.is_empty() => {
                stepping = Some(value.to_owned());
            }
            "microcode" if microcode.is_none() && !value.is_empty() => {
                microcode = Some(value.to_owned());
            }
            _ => {}
        }
    }
    (
        model.unwrap_or_else(|| "unknown".to_owned()),
        stepping,
        microcode,
    )
}

fn read_memtotal_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return kb.checked_mul(1024);
        }
    }
    None
}

fn read_thp_state() -> TransparentHugePagesState {
    let Some(text) = read_trimmed("/sys/kernel/mm/transparent_hugepage/enabled") else {
        return TransparentHugePagesState::Unsupported;
    };
    if text.contains("[always]") {
        TransparentHugePagesState::Always
    } else if text.contains("[madvise]") {
        TransparentHugePagesState::Madvise
    } else if text.contains("[never]") {
        TransparentHugePagesState::Never
    } else {
        TransparentHugePagesState::Unknown
    }
}

fn read_trimmed(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn command_line(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn hash_str(hasher: &mut Sha256, field: &str, value: &str) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\0");
}

fn hash_opt_str(hasher: &mut Sha256, field: &str, value: Option<&str>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            let len = u64::try_from(v.len()).unwrap_or(u64::MAX);
            hasher.update(len.to_le_bytes());
            hasher.update(v.as_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

fn hash_u64(hasher: &mut Sha256, field: &str, value: u64) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    hasher.update(value.to_le_bytes());
    hasher.update(b"\0");
}

fn hash_opt_u64(hasher: &mut Sha256, field: &str, value: Option<u64>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

fn hash_opt_bool(hasher: &mut Sha256, field: &str, value: Option<bool>) {
    hasher.update(field.as_bytes());
    match value {
        Some(true) => hasher.update(b"=1:1"),
        Some(false) => hasher.update(b"=1:0"),
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgo_identifies_the_same_host_as_the_competitive_report() {
        let report: serde_json::Value = serde_json::from_str(include_str!(
            "../../../goodfetch-bench/tests/fixtures/competitive-report.json"
        ))
        .unwrap();
        let host = &report["host"];
        let hard: HostIdentityHard = serde_json::from_value(host["hard"].clone()).unwrap();
        assert_eq!(host["host_hard_hash"], hard.host_hard_hash());
    }

    #[test]
    fn host_hard_hash_is_deterministic_and_sensitive_to_changes() {
        let mut hard = probe_host_identity_hard();
        let h1 = hard.host_hard_hash();
        let h2 = hard.host_hard_hash();
        assert_eq!(h1, h2);
        assert!(h1.starts_with("sha256:") && h1.len() == "sha256:".len() + 64);

        hard.symbol_ordering = OptimizationFlag::Enabled;
        assert_ne!(h1, hard.host_hard_hash());
    }

    #[test]
    fn metric_not_applicable_serializes_without_zero_payload() {
        let value = serde_json::to_value(Metric::<f64>::NotApplicable).unwrap();
        assert_eq!(value, serde_json::json!({"status": "not_applicable"}));
    }
}
