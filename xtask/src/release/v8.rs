//! V8 build configuration, currency gate and test-build digest verification
//! (spec #130, issue 210; ADRs 0051 and 0067).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::Args;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::output;

/// Default committed V8 version pin.
const DEFAULT_VERSION_PIN: &str = "ci/v8/version.toml";
/// Default committed test V8 build pin (`v8_enable_memory_corruption_api`).
const DEFAULT_TEST_BUILD_PIN: &str = "ci/v8/test-build.toml";
/// Chrome for Testing's published "last known good versions" JSON endpoint.
const CHROME_FOR_TESTING_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionPin {
    v8_crate_version: String,
    v8_version: String,
    chrome_major: u64,
    from_source: bool,
    sandbox: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestBuildPin {
    v8_version: String,
    asset: String,
    sha256: String,
}

#[derive(Deserialize)]
struct ChromeKnownGoodVersions {
    channels: ChromeChannels,
}

#[derive(Deserialize)]
struct ChromeChannels {
    #[serde(rename = "Stable")]
    stable: ChromeChannel,
}

#[derive(Deserialize)]
struct ChromeChannel {
    version: String,
}

/// Arguments for `xtask release v8-currency`.
#[derive(Args)]
pub(crate) struct CurrencyArguments {
    /// Path to the committed V8 version pin (default `ci/v8/version.toml`).
    #[arg(long, default_value = DEFAULT_VERSION_PIN)]
    pub(crate) pin: PathBuf,
    /// Optional local Chrome for Testing `last-known-good-versions.json` file
    /// (for offline tests); when omitted, fetches the live Chrome for Testing
    /// endpoint.
    #[arg(long)]
    pub(crate) chrome_versions: Option<PathBuf>,
}

/// Arguments for `xtask release v8-digest-check`.
#[derive(Args)]
pub(crate) struct DigestCheckArguments {
    /// Path to the committed test V8 build pin (default `ci/v8/test-build.toml`).
    #[arg(long, default_value = DEFAULT_TEST_BUILD_PIN)]
    pub(crate) pin: PathBuf,
    /// Exactly one source of the attested SHA-256 digest.
    #[command(flatten)]
    pub(crate) attested: AttestedDigestSource,
}

/// Source of the attested SHA-256 digest: either a hex digest or the asset file.
#[derive(Args)]
#[group(required = true, multiple = false)]
pub(crate) struct AttestedDigestSource {
    /// Expected SHA-256 hex digest from the attested release asset.
    #[arg(long)]
    pub(crate) attested_digest: Option<String>,
    /// Path to the downloaded attested release asset whose SHA-256 must match
    /// the committed pin.
    #[arg(long)]
    pub(crate) attested_file: Option<PathBuf>,
}

pub(crate) fn check_currency(root: &Path, args: &CurrencyArguments) -> Result<ExitCode> {
    let pin_path = resolve(root, &args.pin);
    let pin_text = std::fs::read_to_string(&pin_path)
        .with_context(|| format!("reading V8 version pin {}", pin_path.display()))?;
    let pin: VersionPin = toml::from_str(&pin_text)
        .with_context(|| format!("parsing V8 version pin {}", pin_path.display()))?;

    if !pin.from_source {
        bail!(
            "{}: V8 must be built from source (from_source = true, ADR 0051)",
            pin_path.display()
        );
    }
    if !pin.sandbox {
        bail!(
            "{}: V8 sandbox must be enabled (sandbox = true, ADR 0051)",
            pin_path.display()
        );
    }

    let versions_json = match &args.chrome_versions {
        Some(path) => {
            let resolved = resolve(root, path);
            std::fs::read_to_string(&resolved).with_context(|| {
                format!("reading Chrome known-good versions {}", resolved.display())
            })?
        }
        None => crate::http::shared_agent()
            .get(CHROME_FOR_TESTING_URL)
            .call()
            .with_context(|| format!("fetching {CHROME_FOR_TESTING_URL}"))?
            .body_mut()
            .read_to_string()
            .context("reading Chrome for Testing response body")?,
    };

    let known_good: ChromeKnownGoodVersions = serde_json::from_str(&versions_json)
        .context("parsing Chrome for Testing last-known-good-versions.json")?;
    let stable_major = parse_chrome_major(&known_good.channels.stable.version)?;
    let lag = stable_major.saturating_sub(pin.chrome_major);

    if lag > 1 {
        output::line(&format!(
            "FAIL: V8 {} (crate {}, Chrome major {}) is {} Chrome Stable majors behind Stable {} (major {}); ADR 0051 allows at most 1.",
            pin.v8_version,
            pin.v8_crate_version,
            pin.chrome_major,
            lag,
            known_good.channels.stable.version,
            stable_major,
        ));
        return Ok(ExitCode::FAILURE);
    }

    output::line(&format!(
        "OK: V8 {} (crate {}, Chrome major {}, from_source=true, sandbox=true) is within 1 major of Chrome Stable {} (major {}, lag={}).",
        pin.v8_version,
        pin.v8_crate_version,
        pin.chrome_major,
        known_good.channels.stable.version,
        stable_major,
        lag,
    ));
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn check_digest(root: &Path, args: &DigestCheckArguments) -> Result<ExitCode> {
    let pin_path = resolve(root, &args.pin);
    let pin_text = std::fs::read_to_string(&pin_path)
        .with_context(|| format!("reading test V8 build pin {}", pin_path.display()))?;
    let pin: TestBuildPin = toml::from_str(&pin_text)
        .with_context(|| format!("parsing test V8 build pin {}", pin_path.display()))?;

    let committed = normalize_sha256(&pin.sha256)
        .with_context(|| format!("invalid committed sha256 in {}", pin_path.display()))?;

    let attested = match (&args.attested.attested_digest, &args.attested.attested_file) {
        (Some(digest), None) => normalize_sha256(digest)
            .context("invalid --attested-digest (expected 64 lowercase hex characters)")?,
        (None, Some(path)) => {
            let resolved = resolve(root, path);
            let bytes = std::fs::read(&resolved)
                .with_context(|| format!("reading attested asset {}", resolved.display()))?;
            hex_sha256(&bytes)
        }
        _ => unreachable!(
            "clap group enforces that exactly one of --attested-digest or --attested-file is set"
        ),
    };

    if committed != attested {
        output::line(&format!(
            "FAIL: test V8 build pin {} (V8 {}, asset {}) commits sha256 {}, which does not match attested asset sha256 {} (ADR 0067).",
            pin_path.display(),
            pin.v8_version,
            pin.asset,
            committed,
            attested,
        ));
        return Ok(ExitCode::FAILURE);
    }

    output::line(&format!(
        "OK: test V8 build pin {} (V8 {}, asset {}) matches attested asset sha256 {}.",
        pin_path.display(),
        pin.v8_version,
        pin.asset,
        committed,
    ));
    Ok(ExitCode::SUCCESS)
}

fn parse_chrome_major(version: &str) -> Result<u64> {
    let major = version
        .split('.')
        .next()
        .with_context(|| format!("Chrome version `{version}` has no major component"))?;
    major
        .parse::<u64>()
        .with_context(|| format!("Chrome version `{version}` major `{major}` is not a number"))
}

fn normalize_sha256(raw: &str) -> Result<String> {
    let trimmed = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    let lower = trimmed.to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("expected 64-character hex SHA-256 digest, got `{raw}`");
    }
    Ok(lower)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn resolve(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}
