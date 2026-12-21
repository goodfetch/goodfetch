//! `xtask release plugin-index`: freshness/expiry updates for signing
//! `plugin-index/index.json` and pull-request entry validation by digest,
//! provenance attestation, `plugin test`, and ADR 0052 policy checks
//! (ADRs 0033 and 0052; issue 1534).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Cursor, Read as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command as Process, ExitCode};

use anyhow::{Context as _, Result, bail, ensure};
use flate2::read::GzDecoder;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::index::{
    ConformanceResult, IndexEntry, PluginIndex, SignerIdentity,
};
use goodfetch_protocol::result_document::{self, LoadedDocument};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tar::Archive;
use ureq::Agent;

use super::publish::oci::{
    MAX_OCI_LAYER_BYTES, MAX_OCI_MANIFEST_BYTES, OciPullClient, is_loopback_base_url,
    validate_remote_url, validate_sha256_digest,
};
use crate::output;

/// Expiry window of every signed Plugin index: 14 days from signing (ADR 0033).
const EXPIRY_DAYS: i64 = 14;

/// Maximum tar entries admitted while unpacking a Plugin bundle (ADR 0067).
const MAX_UNPACK_ENTRIES: usize = 65_536;

/// Maximum decompressed bytes admitted while unpacking a Plugin bundle (ADR 0067).
const MAX_UNPACK_BYTES: u64 = 512 * 1024 * 1024;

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
    /// Permits fetching OCI artifacts over loopback HTTP/HTTPS (test stand-in
    /// only; never set in pull-request validation workflows).
    #[arg(long, hide = true)]
    allow_loopback_registry: bool,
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

    check_digest_and_policy(&submission, args.allow_loopback_registry)?;
    verify_provenance(root, &submission.entry, args.attestation_verify.as_deref())?;

    let _fetched_bundle;
    let target = if let Some(bundle) = args.bundle.as_deref() {
        let resolved = resolve(root, bundle);
        ensure!(
            resolved.exists(),
            "Plugin bundle path does not exist: {}",
            resolved.display()
        );
        _fetched_bundle = None;
        resolved.to_string_lossy().into_owned()
    } else {
        let unpacked = fetch_oci_bundle(
            &submission.entry.reference,
            &submission.entry.digest,
            args.allow_loopback_registry,
        )?;
        let dir = unpacked.path().to_string_lossy().into_owned();
        _fetched_bundle = Some(unpacked);
        dir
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

struct ParsedOciReference<'a> {
    scheme: &'static str,
    registry: &'a str,
    repository: &'a str,
}

fn parse_oci_reference(reference: &str, allow_loopback: bool) -> Result<ParsedOciReference<'_>> {
    ensure!(
        !reference.is_empty()
            && !reference.bytes().any(|byte| {
                byte.is_ascii_whitespace()
                    || byte.is_ascii_control()
                    || matches!(byte, b'@' | b'?' | b'#')
            }),
        "invalid OCI reference {reference:?}: contains forbidden characters"
    );
    let (registry, repository) = reference.split_once('/').with_context(|| {
        format!("invalid OCI reference {reference:?} (expected <registry>/<repo>)")
    })?;
    ensure!(
        is_valid_registry_authority(registry),
        "invalid OCI registry {registry:?} in reference {reference:?}"
    );
    ensure!(
        !repository.is_empty()
            && repository.len() <= 255
            && !repository.contains(':')
            && repository.split('/').all(is_oci_path_component),
        "invalid OCI repository {repository:?} in reference {reference:?}"
    );
    let scheme = if allow_loopback && is_loopback_base_url(&format!("http://{registry}")) {
        "http"
    } else {
        "https"
    };
    validate_remote_url(&format!("{scheme}://{registry}/v2/"), allow_loopback)?;
    Ok(ParsedOciReference {
        scheme,
        registry,
        repository,
    })
}

fn is_valid_registry_authority(registry: &str) -> bool {
    if let Some(after_open) = registry.strip_prefix('[') {
        let Some((host, rest)) = after_open.split_once(']') else {
            return false;
        };
        if host.is_empty()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':')
        {
            return false;
        }
        return if rest.is_empty() {
            true
        } else {
            rest.strip_prefix(':')
                .is_some_and(|port| port.parse::<u16>().is_ok_and(|port| port != 0))
        };
    }
    let (host, port) = registry
        .split_once(':')
        .map_or((registry, None), |(host, port)| (host, Some(port)));
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-']);
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port != 0));
    host_ok && port_ok
}

fn is_oci_path_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let is_alnum = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let mut index = 0;
    loop {
        let start = index;
        while index < bytes.len() && is_alnum(bytes[index]) {
            index += 1;
        }
        if index == start {
            return false;
        }
        if index == bytes.len() {
            return true;
        }
        let separator = index;
        while index < bytes.len() && !is_alnum(bytes[index]) {
            index += 1;
        }
        let ok = match &bytes[separator..index] {
            b"." | b"_" | b"__" => true,
            hyphens => hyphens.iter().all(|byte| *byte == b'-'),
        };
        if !ok {
            return false;
        }
    }
}

struct ParsedSigner {
    repo: String,
    workflow_path: String,
    source_ref: Option<String>,
    issuer: String,
}

fn is_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('-')
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_signer_identity(entry_name: &str, signer: &SignerIdentity) -> Result<ParsedSigner> {
    let raw_repo = signer
        .repository
        .strip_prefix("https://github.com/")
        .or_else(|| signer.repository.strip_prefix("github.com/"))
        .unwrap_or(&signer.repository);
    let Some((owner, repo_name)) = raw_repo.split_once('/') else {
        bail!(
            "entry {entry_name} signer.repository {:?} must name `github.com/<owner>/<repo>` or `<owner>/<repo>`",
            signer.repository
        );
    };
    ensure!(
        !repo_name.contains('/') && is_repo_segment(owner) && is_repo_segment(repo_name),
        "entry {entry_name} signer.repository {:?} must be strict `<owner>/<repo>`",
        signer.repository
    );

    let issuer = signer.issuer.trim();
    ensure!(
        issuer == signer.issuer
            && issuer.starts_with("https://")
            && issuer.len() > "https://".len()
            && !issuer
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()),
        "entry {entry_name} signer.issuer {:?} must be a non-empty HTTPS URL",
        signer.issuer
    );

    let raw_workflow = signer.workflow.trim();
    ensure!(
        raw_workflow == signer.workflow
            && !raw_workflow.is_empty()
            && !raw_workflow.starts_with('-')
            && !raw_workflow.bytes().any(|byte| {
                byte.is_ascii_whitespace() || byte.is_ascii_control() || matches!(byte, b'?' | b'#')
            }),
        "entry {entry_name} signer.workflow {:?} must be a non-empty workflow path or URL",
        signer.workflow
    );
    let without_scheme = raw_workflow
        .strip_prefix("https://")
        .unwrap_or(raw_workflow);
    let (workflow_path, source_ref) = match without_scheme.split_once('@') {
        Some((path, git_ref)) => {
            ensure!(
                !git_ref.is_empty() && !git_ref.starts_with('-') && !git_ref.contains('@'),
                "entry {entry_name} signer.workflow {:?} has invalid ref suffix",
                signer.workflow
            );
            (path, Some(git_ref.to_owned()))
        }
        None => (without_scheme, None),
    };
    ensure!(
        !workflow_path.is_empty()
            && !workflow_path.starts_with(['-', '/'])
            && !workflow_path.ends_with('/')
            && workflow_path.contains('/'),
        "entry {entry_name} signer.workflow {:?} must name `[host/]<owner>/<repo>/<path>`",
        signer.workflow
    );

    Ok(ParsedSigner {
        repo: format!("{owner}/{repo_name}"),
        workflow_path: workflow_path.to_owned(),
        source_ref,
        issuer: issuer.to_owned(),
    })
}

fn check_digest_and_policy(submission: &SubmissionEntry, allow_loopback: bool) -> Result<()> {
    let entry = &submission.entry;
    ensure!(
        !entry.kinds.is_empty(),
        "entry {} must declare at least one Plugin kind",
        entry.name
    );

    // 1. Validate pinned SHA-256 digest, strict OCI reference, and signer identity.
    let _ = validate_sha256_digest(&entry.digest)
        .with_context(|| format!("entry {} must pin a sha256:<64-hex> digest", entry.name))?;
    let _ = parse_oci_reference(&entry.reference, allow_loopback)
        .with_context(|| format!("entry {} has invalid OCI reference", entry.name))?;
    let _ = parse_signer_identity(&entry.name, &entry.signer)?;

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
    let signer = parse_signer_identity(&entry.name, &entry.signer)?;
    let att_out = if let Some(verifier) = attestation_verify {
        let verifier = resolve(root, verifier);
        Process::new(&verifier)
            .args([&entry.reference, &entry.digest])
            .output()
            .with_context(|| format!("running provenance verifier {}", verifier.display()))?
    } else {
        let reference = format!("oci://{}@{}", entry.reference, entry.digest);
        let mut command = Process::new("gh");
        command.args([
            "attestation",
            "verify",
            "--repo",
            &signer.repo,
            "--signer-workflow",
            &signer.workflow_path,
            "--cert-oidc-issuer",
            &signer.issuer,
        ]);
        if let Some(source_ref) = &signer.source_ref {
            command.args(["--source-ref", source_ref]);
        }
        command
            .args(["--", &reference])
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

fn query_engine_version(binary: &Path) -> Result<String> {
    let output = Process::new(binary)
        .arg("--version")
        .output()
        .with_context(|| format!("running `{} --version`", binary.display()))?;
    ensure!(
        output.status.success(),
        "`{} --version` failed:\n{}",
        binary.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout
        .lines()
        .find(|line| !line.trim().is_empty())
        .with_context(|| format!("`{} --version` produced empty output", binary.display()))?;
    let token = first_line
        .split_whitespace()
        .last()
        .with_context(|| format!("`{} --version` printed no version token", binary.display()))?;
    let parsed = ProductVersion::parse(token).with_context(|| {
        format!(
            "`{} --version` printed invalid Product version {token:?}",
            binary.display()
        )
    })?;
    Ok(parsed.to_string())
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
    let engine_version = query_engine_version(&binary)?;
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
fn fetch_oci_bundle(
    reference: &str,
    digest: &str,
    allow_loopback: bool,
) -> Result<tempfile::TempDir> {
    let oci_ref = parse_oci_reference(reference, allow_loopback)?;
    let _ = validate_sha256_digest(digest)?;
    let base = format!("{}://{}", oci_ref.scheme, oci_ref.registry);
    let repository = oci_ref.repository;
    let agent: Agent = crate::http::config_builder(crate::http::HttpTimeouts::DEFAULT)
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent("goodfetch-xtask (https://github.com/goodfetch/goodfetch)")
        .build()
        .into();
    let mut client = OciPullClient::new(&agent, repository, None, allow_loopback);

    let accept =
        "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json";
    let index_bytes = client.get_verified(
        &format!("{base}/v2/{repository}/manifests/{digest}"),
        Some(accept),
        digest,
        MAX_OCI_MANIFEST_BYTES,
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
        let _ = validate_sha256_digest(&chosen.digest)?;
        let plat_bytes = client.get_verified(
            &format!("{base}/v2/{repository}/manifests/{}", chosen.digest),
            Some("application/vnd.oci.image.manifest.v1+json"),
            &chosen.digest,
            MAX_OCI_MANIFEST_BYTES,
        )?;
        serde_json::from_slice(&plat_bytes)
            .with_context(|| format!("parsing platform manifest {}", chosen.digest))?
    };

    let layer = manifest
        .layers
        .first()
        .with_context(|| format!("OCI manifest for {reference}@{digest} has no bundle layer"))?;
    let _ = validate_sha256_digest(&layer.digest)?;
    let layer_bytes = client.get_verified(
        &format!("{base}/v2/{repository}/blobs/{}", layer.digest),
        None,
        &layer.digest,
        MAX_OCI_LAYER_BYTES,
    )?;

    let out_dir = tempfile::tempdir().context("creating temporary Plugin bundle folder")?;
    let is_gzip = layer.media_type.ends_with("+gzip") || layer_bytes.starts_with(&[0x1f, 0x8b]);
    if is_gzip {
        let limited = GzDecoder::new(Cursor::new(layer_bytes)).take(MAX_UNPACK_BYTES + 1);
        let mut archive = Archive::new(limited);
        unpack_safely(
            &mut archive,
            out_dir.path(),
            MAX_UNPACK_ENTRIES,
            MAX_UNPACK_BYTES,
        )?;
    } else {
        let limited = Cursor::new(layer_bytes).take(MAX_UNPACK_BYTES + 1);
        let mut archive = Archive::new(limited);
        unpack_safely(
            &mut archive,
            out_dir.path(),
            MAX_UNPACK_ENTRIES,
            MAX_UNPACK_BYTES,
        )?;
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

fn unpack_safely<R: io::Read>(
    archive: &mut Archive<R>,
    dest: &Path,
    max_entries: usize,
    max_bytes: u64,
) -> Result<()> {
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();
    let mut total_bytes: u64 = 0;

    for (count, entry) in (1_usize..).zip(
        archive
            .entries()
            .context("reading Plugin bundle tar entries")?,
    ) {
        ensure!(
            count <= max_entries,
            "Plugin bundle tar exceeds maximum entry count ({max_entries})"
        );
        let mut entry = entry.context("reading Plugin bundle tar entry")?;
        let rel = entry.path().context("reading tar entry path")?.into_owned();
        let clean = normalize_tar_path(&rel)?;
        let folded = clean.to_string_lossy().to_ascii_lowercase();
        let entry_type = entry.header().entry_type();
        ensure!(
            entry_type.is_file() || entry_type.is_dir(),
            "refusing non-regular tar entry {}",
            rel.display()
        );
        if entry_type.is_dir() && clean.as_os_str().is_empty() {
            continue;
        }
        ensure!(
            !clean.as_os_str().is_empty(),
            "refusing empty tar file path {}",
            rel.display()
        );
        // Reject any entry placed below an already-unpacked file.
        for ancestor in clean.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            let folded_ancestor = ancestor.to_string_lossy().to_ascii_lowercase();
            ensure!(
                !seen_files.contains(&folded_ancestor),
                "refusing tar entry {} beneath file {}",
                clean.display(),
                ancestor.display()
            );
            seen_dirs.insert(folded_ancestor);
        }

        let out_path = dest.join(&clean);
        if entry_type.is_dir() {
            ensure!(
                !seen_files.contains(&folded),
                "refusing tar directory {} colliding with existing file",
                clean.display()
            );
            seen_dirs.insert(folded);
            std::fs::create_dir_all(&out_path)?;
        } else {
            ensure!(
                !seen_files.contains(&folded) && !seen_dirs.contains(&folded),
                "refusing duplicate or colliding tar entry {}",
                clean.display()
            );
            seen_files.insert(folded);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let remaining = max_bytes.saturating_sub(total_bytes);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .with_context(|| format!("creating {}", clean.display()))?;
            let written = io::copy(&mut entry.by_ref().take(remaining + 1), &mut file)
                .with_context(|| format!("unpacking {}", clean.display()))?;
            total_bytes = total_bytes.saturating_add(written);
            ensure!(
                total_bytes <= max_bytes,
                "Plugin bundle tar exceeds maximum unpacked byte limit ({max_bytes} bytes)"
            );
            normalize_file_permissions(&out_path, entry.header().mode().unwrap_or(0o644))?;
        }
    }
    Ok(())
}

fn normalize_tar_path(rel: &Path) -> Result<PathBuf> {
    ensure!(
        !rel.is_absolute(),
        "refusing unsafe tar path {}",
        rel.display()
    );
    let mut clean = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .with_context(|| format!("refusing non-UTF-8 tar path {}", rel.display()))?;
                ensure!(
                    !text.contains('\\') && !text.bytes().any(|byte| byte.is_ascii_control()),
                    "refusing unsafe tar path {}",
                    rel.display()
                );
                clean.push(text);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("refusing unsafe tar path {}", rel.display());
            }
        }
    }
    Ok(clean)
}

#[cfg(unix)]
fn normalize_file_permissions(path: &Path, archive_mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let mode = if archive_mode & 0o111 != 0 {
        0o755
    } else {
        0o644
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as the Unix helper, which sets file permissions"
)]
fn normalize_file_permissions(_path: &Path, _archive_mode: u32) -> Result<()> {
    Ok(())
}
