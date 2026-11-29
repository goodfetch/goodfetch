//! `xtask release plugin-index`: freshness/expiry updates for signing
//! `plugin-index/index.json` and pull-request entry validation by digest,
//! provenance attestation, `plugin test`, and ADR 0052 policy checks
//! (ADRs 0033 and 0052; issue 1534).

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as Process, ExitCode};

use anyhow::{Context as _, Result, bail, ensure};
use flate2::read::GzDecoder;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::index::{ConformanceResult, IndexEntry, PluginIndex};
use goodfetch_protocol::result_document::{self, LoadedDocument, TargetIdentity};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tar::Archive;
use ureq::Agent;

use crate::output;

/// Expiry window of every signed Plugin index: 14 days from signing (ADR 0033).
const EXPIRY_DAYS: i64 = 14;

/// Phrases indicating a Plugin presents itself as a way past Walls, crawler
/// verification, or paywalls (ADR 0052).
const REFUSED_PHRASES: [&str; 15] = [
    "bypass wall",
    "bypass walls",
    "way past wall",
    "way past walls",
    "past walls",
    "bypass paywall",
    "bypass paywalls",
    "circumvent paywall",
    "evade wall",
    "evade walls",
    "bypass captcha",
    "solve captcha",
    "bypass crawler verification",
    "evade crawler verification",
    "past paywalls",
];

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Updates `version`, `signed_at`, and 14-day `expires_at` on
    /// `plugin-index/index.json` while preserving `plugins` and `revocations`.
    Prepare(PrepareArguments),
    /// Validates a Plugin index entry by pinned digest, provenance attestation,
    /// `plugin test`, and ADR 0052 description rules, recording conformance results.
    Validate(ValidateArguments),
}

#[derive(clap::Args)]
pub(crate) struct PrepareArguments {
    /// Path to `plugin-index/index.json`.
    #[arg(long)]
    index: PathBuf,
    /// Optional path to the previously published `index.json`, so `version`
    /// always rises past the published copy and `min-age-days` measures its
    /// last signing time even when `main` itself was not rewritten.
    #[arg(long)]
    published: Option<PathBuf>,
    /// RFC 3339 timestamp used as `signed_at`; defaults to current UTC time.
    #[arg(long)]
    now: Option<String>,
    /// Minimum age in days before re-signing (`0` always re-signs; `10` for the
    /// scheduled job so a quiet index never expires).
    #[arg(long, default_value_t = 0)]
    min_age_days: i64,
}

#[derive(clap::Args)]
pub(crate) struct ValidateArguments {
    /// Path to the Plugin index submission entry JSON file.
    #[arg(long)]
    entry: PathBuf,
    /// Path to the local Plugin bundle directory (or `goodfetch-plugin.json`)
    /// fetched by pinned digest and passed to `<product> plugin test`.
    #[arg(long)]
    bundle: Option<PathBuf>,
    /// Optional executable override invoked as `<exe> <reference> <digest>`
    /// to verify provenance attestation; defaults to `gh attestation verify`.
    #[arg(long)]
    attestation_verify: Option<PathBuf>,
    /// Optional executable override invoked as
    /// `<exe> plugin test <target> --kind <kind> --json` to run the confined
    /// kind suite; defaults to `goodfetch-collie` for Collie kinds and
    /// `goodfetch-foxhound` for Foxhound-only kinds (ADR 0094; issue 212).
    #[arg(long)]
    plugins_test: Option<PathBuf>,
}

/// Pull-request submission file combining the canonical [`IndexEntry`] with
/// its human-readable description checked against ADR 0052.
#[derive(Serialize, Deserialize)]
struct SubmissionEntry {
    #[serde(flatten)]
    entry: IndexEntry,
    description: String,
}

pub(super) fn run(root: &Path, command: &Command) -> Result<ExitCode> {
    match command {
        Command::Prepare(args) => prepare(root, args),
        Command::Validate(args) => validate(root, args),
    }
}

fn parse_now(raw: Option<&str>) -> Result<Timestamp> {
    match raw {
        Some(text) => text
            .parse::<Timestamp>()
            .with_context(|| format!("parsing --now timestamp {text:?}")),
        None => Ok(super::now()),
    }
}

fn prepare(root: &Path, args: &PrepareArguments) -> Result<ExitCode> {
    ensure!(
        args.min_age_days >= 0,
        "--min-age-days must be non-negative (got {})",
        args.min_age_days
    );
    let path = root.join(&args.index);
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut index: PluginIndex =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;

    let published = match args.published.as_deref() {
        Some(rel) => {
            let published_path = root.join(rel);
            if published_path.is_file() {
                let text = std::fs::read_to_string(&published_path)
                    .with_context(|| format!("reading {}", published_path.display()))?;
                let parsed: PluginIndex = serde_json::from_str(&text)
                    .with_context(|| format!("parsing {}", published_path.display()))?;
                Some(parsed)
            } else {
                None
            }
        }
        None => None,
    };

    let now = parse_now(args.now.as_deref())?;
    if args.min_age_days > 0 {
        let last_signed_raw = published
            .as_ref()
            .map_or(index.signed_at.as_str(), |p| p.signed_at.as_str());
        let last_signed: Timestamp = last_signed_raw
            .parse()
            .with_context(|| format!("parsing signed_at {last_signed_raw:?}"))?;
        let age = now.duration_since(last_signed);
        let threshold = SignedDuration::from_hours(args.min_age_days * 24);
        if age < threshold {
            output::line("unchanged");
            return Ok(ExitCode::SUCCESS);
        }
    }

    let base_version = published
        .as_ref()
        .map_or(index.version, |p| index.version.max(p.version));
    index.version = base_version
        .checked_add(1)
        .context("plugin index version overflow")?;
    let expires = now
        .checked_add(SignedDuration::from_hours(EXPIRY_DAYS * 24))
        .context("computing 14-day expiry")?;
    index.signed_at = now.to_string();
    index.expires_at = expires.to_string();

    std::fs::write(&path, serde_json::to_string_pretty(&index)? + "\n")
        .with_context(|| format!("writing {}", path.display()))?;
    output::line(&format!(
        "updated version={} expires_at={}",
        index.version, index.expires_at
    ));
    Ok(ExitCode::SUCCESS)
}

fn validate(root: &Path, args: &ValidateArguments) -> Result<ExitCode> {
    let path = root.join(&args.entry);
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut submission: SubmissionEntry =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;

    check_digest_and_policy(&submission)?;
    verify_provenance(root, &submission.entry, args.attestation_verify.as_deref())?;

    let _fetched_bundle;
    let target = match args.bundle.as_deref() {
        Some(bundle) => {
            let resolved = resolve(root, bundle);
            ensure!(
                resolved.exists(),
                "Plugin bundle path does not exist: {}",
                resolved.display()
            );
            resolved.to_string_lossy().into_owned()
        }
        None if args.plugins_test.is_some() => submission.entry.digest.clone(),
        None => {
            let unpacked = fetch_oci_bundle(&submission.entry.reference, &submission.entry.digest)?;
            let dir = unpacked.path().to_string_lossy().into_owned();
            _fetched_bundle = Some(unpacked);
            dir
        }
    };

    let mut results = Vec::with_capacity(submission.entry.kinds.len());
    for kind in &submission.entry.kinds {
        let result = run_plugin_test(
            root,
            &submission.entry.name,
            &target,
            kind,
            args.plugins_test.as_deref(),
        )?;
        results.push(result);
    }

    submission.entry.conformance = results;
    std::fs::write(&path, serde_json::to_string_pretty(&submission)? + "\n")
        .with_context(|| format!("writing {}", path.display()))?;
    output::line(&format!(
        "validated {}@{}",
        submission.entry.name, submission.entry.digest
    ));
    Ok(ExitCode::SUCCESS)
}

fn check_digest_and_policy(submission: &SubmissionEntry) -> Result<()> {
    let entry = &submission.entry;
    ensure!(
        !entry.kinds.is_empty(),
        "entry {} must declare at least one Plugin kind",
        entry.name
    );

    // 1. Validate by pinned SHA-256 digest only (never mutable tags).
    let hex = entry
        .digest
        .strip_prefix("sha256:")
        .with_context(|| format!("entry {} must pin a sha256:<hex> digest", entry.name))?;
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "entry {} has invalid digest {:?}",
        entry.name,
        entry.digest
    );

    // 2. Refuse descriptions presenting the Plugin as a way past Walls,
    //    crawler verification, or paywalls (ADR 0052).
    let lowered = submission.description.to_ascii_lowercase();
    for phrase in REFUSED_PHRASES {
        if lowered.contains(phrase) {
            bail!(
                "refusing plugin {}: description presents itself as a way past Walls, crawler verification, or paywalls (matched {phrase:?}, ADR 0052)",
                entry.name
            );
        }
    }
    Ok(())
}

fn verify_provenance(
    root: &Path,
    entry: &IndexEntry,
    attestation_verify: Option<&Path>,
) -> Result<()> {
    let att_out = if let Some(verifier) = attestation_verify {
        let verifier = resolve(root, verifier);
        Process::new(&verifier)
            .args([&entry.reference, &entry.digest])
            .output()
            .with_context(|| format!("running provenance verifier {}", verifier.display()))?
    } else {
        let reference = format!("oci://{}@{}", entry.reference, entry.digest);
        let repo = entry
            .signer
            .repository
            .strip_prefix("https://github.com/")
            .or_else(|| entry.signer.repository.strip_prefix("github.com/"))
            .unwrap_or(&entry.signer.repository);
        ensure!(
            repo.contains('/') && !repo.starts_with('/') && !repo.ends_with('/'),
            "entry {} signer.repository {:?} must name `github.com/<owner>/<repo>` or `<owner>/<repo>`",
            entry.name,
            entry.signer.repository
        );
        Process::new("gh")
            .args(["attestation", "verify", &reference, "--repo", repo])
            .output()
            .context("running `gh attestation verify`")?
    };
    ensure!(
        att_out.status.success(),
        "provenance verification failed for {}@{}:\n{}",
        entry.reference,
        entry.digest,
        String::from_utf8_lossy(&att_out.stderr)
    );
    Ok(())
}

fn product_binary_for_kind(kind: &PluginKindName) -> PathBuf {
    if kind.in_product(Product::Collie) {
        std::env::var_os("GOODFETCH_COLLIE_BIN")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("goodfetch-collie"), PathBuf::from)
    } else {
        std::env::var_os("GOODFETCH_FOXHOUND_BIN")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("goodfetch-foxhound"), PathBuf::from)
    }
}

fn run_plugin_test(
    root: &Path,
    plugin_name: &str,
    target: &str,
    kind: &PluginKindName,
    override_binary: Option<&Path>,
) -> Result<ConformanceResult> {
    let binary =
        override_binary.map_or_else(|| product_binary_for_kind(kind), |path| resolve(root, path));
    let output = Process::new(&binary)
        .args(["plugin", "test", target, "--kind", kind.as_str(), "--json"])
        .output()
        .with_context(|| {
            format!(
                "running `{} plugin test {target} --kind {} --json`",
                binary.display(),
                kind.as_str()
            )
        })?;
    ensure!(
        output.status.success(),
        "plugin test suite failed for {plugin_name} ({}):\n{}",
        kind.as_str(),
        String::from_utf8_lossy(&output.stderr)
    );

    let loaded = result_document::read(&output.stdout).with_context(|| {
        format!(
            "parsing conformance result document from `{} plugin test` for {plugin_name} ({})",
            binary.display(),
            kind.as_str()
        )
    })?;
    let LoadedDocument::Conformance(document) = loaded else {
        bail!(
            "expected a `conformance` result document from `{} plugin test` for {plugin_name} ({})",
            binary.display(),
            kind.as_str()
        );
    };
    ensure!(
        !document.blocks(),
        "plugin test suite reported failing capabilities for {plugin_name} ({})",
        kind.as_str()
    );
    let capabilities: BTreeMap<String, _> = document
        .capabilities()
        .iter()
        .map(|cap| (cap.name().to_owned(), cap.outcome()))
        .collect();
    let engine_version = match &document.header().target.identity {
        TargetIdentity::Version(version) => version.clone(),
        TargetIdentity::Digest(digest) => digest.as_str().to_owned(),
    };
    Ok(ConformanceResult {
        suite: document.header().suite.name.clone(),
        passed: true,
        engine_version,
        capabilities,
    })
}

fn resolve(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

#[derive(Deserialize)]
struct OciIndexOrManifest {
    #[serde(default)]
    manifests: Vec<OciDescriptor>,
    #[serde(default)]
    layers: Vec<OciDescriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OciDescriptor {
    digest: String,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    platform: Option<OciPlatform>,
}

#[derive(Deserialize)]
struct OciPlatform {
    os: String,
    architecture: String,
}

/// Fetches a Plugin OCI artifact strictly by pinned `sha256:<hex>` digest,
/// verifies every manifest and layer digest, and unpacks the host platform's
/// bundle into a temporary directory (ADR 0033; issue 1534).
fn fetch_oci_bundle(reference: &str, digest: &str) -> Result<tempfile::TempDir> {
    let (registry, repository) = reference.split_once('/').with_context(|| {
        format!("invalid OCI reference {reference:?} (expected <registry>/<repo>)")
    })?;
    let scheme = if registry.starts_with("127.0.0.1:")
        || registry.starts_with("localhost:")
        || registry.starts_with("[::1]:")
    {
        "http"
    } else {
        "https"
    };
    let base = format!("{scheme}://{registry}");
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .user_agent("goodfetch-xtask (https://github.com/goodfetch/goodfetch)")
        .build()
        .into();

    let accept =
        "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json";
    let mut bearer: Option<String> = None;
    let index_bytes = oci_get_verified(
        &agent,
        &mut bearer,
        repository,
        &format!("{base}/v2/{repository}/manifests/{digest}"),
        Some(accept),
        digest,
    )?;
    let parsed: OciIndexOrManifest = serde_json::from_slice(&index_bytes)
        .with_context(|| format!("parsing OCI manifest/index {reference}@{digest}"))?;

    let manifest = if parsed.manifests.is_empty() {
        parsed
    } else {
        let (want_os, want_arch) = host_oci_platform();
        let chosen = parsed
            .manifests
            .iter()
            .find(|desc| {
                desc.platform.as_ref().is_some_and(|platform| {
                    platform.os == want_os && platform.architecture == want_arch
                })
            })
            .with_context(|| {
                format!(
                    "OCI image index {reference}@{digest} has no manifest for {want_os}/{want_arch}"
                )
            })?;
        let plat_bytes = oci_get_verified(
            &agent,
            &mut bearer,
            repository,
            &format!("{base}/v2/{repository}/manifests/{}", chosen.digest),
            Some("application/vnd.oci.image.manifest.v1+json"),
            &chosen.digest,
        )?;
        serde_json::from_slice(&plat_bytes)
            .with_context(|| format!("parsing platform manifest {}", chosen.digest))?
    };

    let layer = manifest
        .layers
        .first()
        .with_context(|| format!("OCI manifest for {reference}@{digest} has no bundle layer"))?;
    let layer_bytes = oci_get_verified(
        &agent,
        &mut bearer,
        repository,
        &format!("{base}/v2/{repository}/blobs/{}", layer.digest),
        None,
        &layer.digest,
    )?;

    let out_dir = tempfile::tempdir().context("creating temporary Plugin bundle folder")?;
    let is_gzip = layer.media_type.ends_with("+gzip") || layer_bytes.starts_with(&[0x1f, 0x8b]);
    if is_gzip {
        let mut archive = Archive::new(GzDecoder::new(Cursor::new(layer_bytes)));
        unpack_safely(&mut archive, out_dir.path())?;
    } else {
        let mut archive = Archive::new(Cursor::new(layer_bytes));
        unpack_safely(&mut archive, out_dir.path())?;
    }
    Ok(out_dir)
}

fn host_oci_platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    (os, arch)
}

fn oci_get_verified(
    agent: &Agent,
    bearer: &mut Option<String>,
    repository: &str,
    url: &str,
    accept: Option<&str>,
    expected_digest: &str,
) -> Result<Vec<u8>> {
    let send = |token: Option<&str>| {
        let mut req = agent.get(url);
        if let Some(accept) = accept {
            req = req.header("Accept", accept);
        }
        if let Some(token) = token {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        req.call()
    };
    let mut resp = send(bearer.as_deref())?;
    if resp.status() == 401
        && let Some(header) = resp
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
    {
        let scope = format!("repository:{repository}:pull");
        let token =
            super::publish::oci::exchange_bearer_token(agent, header, repository, &scope, None)?;
        *bearer = Some(token);
        resp = send(bearer.as_deref())?;
    }
    ensure!(resp.status() == 200, "{url} answered {}", resp.status());
    let bytes = resp.body_mut().read_to_vec()?;
    let expected_hex = expected_digest
        .strip_prefix("sha256:")
        .with_context(|| format!("unsupported OCI digest {expected_digest:?}"))?;
    let actual_hex = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        actual_hex.eq_ignore_ascii_case(expected_hex),
        "OCI digest mismatch for {url}: expected {expected_digest}, got sha256:{actual_hex}"
    );
    Ok(bytes)
}

fn unpack_safely<R: std::io::Read>(archive: &mut Archive<R>, dest: &Path) -> Result<()> {
    for entry in archive
        .entries()
        .context("reading Plugin bundle tar entries")?
    {
        let mut entry = entry.context("reading Plugin bundle tar entry")?;
        let rel = entry.path().context("reading tar entry path")?.into_owned();
        ensure!(
            !rel.is_absolute()
                && !rel.components().any(|component| matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )),
            "refusing unsafe tar path {}",
            rel.display()
        );
        let entry_type = entry.header().entry_type();
        ensure!(
            entry_type.is_file() || entry_type.is_dir(),
            "refusing non-regular tar entry {}",
            rel.display()
        );
        let out_path = dest.join(&rel);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            entry
                .unpack(&out_path)
                .with_context(|| format!("unpacking {}", rel.display()))?;
        }
    }
    Ok(())
}
