//! The advisory snapshot the gate's audit reads (ADR 0064): RustSec's
//! database at one commit, and OSV's databases of npm and PyPI packages, each
//! a file with its SHA-256, all pinned in `ci/advisories.toml`. `fetch` keeps
//! them under `target/advisories/` before the outbound-traffic deny, and
//! `ci/audit.sh` checks the lockfiles against them offline, so the gate's
//! verdict moves only with a commit. The daily live audit reads the newest
//! data instead (`just audit-live`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command as ProcessCommand, ExitCode, Output};

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::Deserialize;

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::pinned::{self, Pin};
use crate::{git, github, output};

/// The pins, from the repository root.
pub(crate) const PINS_FILE: &str = "ci/advisories.toml";

/// Declarative inventory of every audited lockfile, from the repository root.
pub(crate) const LOCKFILES_FILE: &str = "ci/deny/lockfiles.toml";

/// Default maximum age (in days) before a pinned advisory snapshot is stale.
const DEFAULT_MAX_AGE_DAYS: u32 = 30;

/// Where cargo-deny 0.20 looks for RustSec's database under its `db-path`,
/// which it names after its default URL's hash, and where cargo-audit's
/// `--db` points; from the repository root.
const RUSTSEC_CHECKOUT: &str = "target/advisories/rustsec/advisory-db-3157b0e258782691";

/// Where `fetch` keeps OSV's databases, each named `<ecosystem>.zip`.
const OSV_FOLDER: &str = "target/advisories/osv";

/// The largest database kept; npm's was 219 MB on 2026-10-22.
const MAXIMUM_DOWNLOAD: u64 = 1024 * 1024 * 1024;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Checks out RustSec's pinned commit into
    /// `target/advisories/rustsec/`, unless it is checked out there
    /// unchanged, and downloads each OSV database `ci/advisories.toml` pins
    /// into `target/advisories/osv/`, unless the kept file already has its
    /// pinned SHA-256. Fails on a commit the repository lacks and on a
    /// download whose SHA-256 differs from its pin. A database pinned as a
    /// release asset is read through GitHub's API with `GITHUB_TOKEN`.
    Fetch {
        /// GitHub's API, or a stand-in's address.
        #[arg(long, default_value = github::API_URL)]
        api_url: String,
    },
    /// Prints every lockfile target declared in `ci/deny/lockfiles.toml` as
    /// `<ecosystem>=<target>` lines for `ci/audit.sh`.
    Targets,
    /// Verifies `ci/deny/lockfiles.toml` covers every tracked non-fixture lockfile,
    /// `.cargo/audit.toml` matches `deny.toml`'s `[advisories].ignore`, and
    /// reports (or fails under `--fail-stale`) snapshot age from
    /// `ci/advisories.toml`.
    Check {
        /// Fail closed when the advisory snapshot exceeds `max_age_days`
        /// (used in T3/release mode; normal runs report a note).
        #[arg(long)]
        fail_stale: bool,
        /// Override `ci/advisories.toml`'s `[snapshot].max_age_days` limit.
        #[arg(long)]
        max_age_days: Option<u32>,
        /// Override today's UTC date (`YYYY-MM-DD`) for deterministic testing.
        #[arg(long)]
        today: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinsFile {
    #[serde(default)]
    snapshot: Option<Snapshot>,
    rustsec: RustSec,
    osv: Vec<Pin>,
}

/// Metadata tracking when the pinned advisory snapshot was last refreshed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    /// UTC calendar date (`YYYY-MM-DD`) of the pinned snapshot.
    date: String,
    /// Maximum age in days before T3/release fails closed (defaults to 30).
    #[serde(default)]
    max_age_days: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockfilesFile {
    #[serde(default)]
    exclude_prefixes: Vec<String>,
    lockfile: Vec<LockfileEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Ecosystem {
    Rust,
    Npm,
    Python,
}

impl Ecosystem {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Npm => "npm",
            Self::Python => "python",
        }
    }

    const fn expected_filename(self) -> &'static str {
        match self {
            Self::Rust => "Cargo.lock",
            Self::Npm => "pnpm-lock.yaml",
            Self::Python => "uv.lock",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockfileEntry {
    ecosystem: Ecosystem,
    path: String,
}

/// RustSec's advisory database: a commit of its Git repository.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustSec {
    repository: String,
    /// Lowercase hexadecimal, all 40 digits.
    commit: String,
}

pub(crate) fn run(command: &Command, environment: &Environment) -> Result<ExitCode> {
    let root = &environment.root;
    match command {
        Command::Fetch { api_url } => run_fetch(root, api_url, environment),
        Command::Targets => run_targets(root),
        Command::Check {
            fail_stale,
            max_age_days,
            today,
        } => run_check(root, *fail_stale, *max_age_days, today.as_deref()),
    }
}

fn run_fetch(root: &Path, api_url: &str, environment: &Environment) -> Result<ExitCode> {
    let mut rustsec = None;
    let osv = pinned::read(root, PINS_FILE, |file: PinsFile| {
        rustsec = Some(file.rustsec);
        file.osv
    })?;
    let rustsec = rustsec.context("reading RustSec's pin")?;
    let commit_digits = rustsec.commit.len() == 40
        && rustsec
            .commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !commit_digits {
        bail!("{PINS_FILE}: RustSec's commit is not 40 lowercase hexadecimal digits");
    }
    let mut findings = fetch_rustsec(&root.join(RUSTSEC_CHECKOUT), &rustsec)?;
    findings.extend(pinned::fetch(
        &root.join(OSV_FOLDER),
        &osv,
        PINS_FILE,
        MAXIMUM_DOWNLOAD,
        github::Api {
            url: api_url,
            token: environment.token(),
        },
    )?);
    Ok(check::report(&findings))
}

fn read_lockfiles(root: &Path) -> Result<LockfilesFile> {
    let path = root.join(LOCKFILES_FILE);
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
}

fn target_spec(entry: &LockfileEntry) -> Result<String> {
    match entry.ecosystem {
        Ecosystem::Rust => {
            let manifest = entry
                .path
                .strip_suffix("Cargo.lock")
                .map(|prefix| format!("{prefix}Cargo.toml"))
                .with_context(|| {
                    format!(
                        "{LOCKFILES_FILE}: rust lockfile `{}` must end in Cargo.lock",
                        entry.path
                    )
                })?;
            Ok(format!("rust={manifest}"))
        }
        Ecosystem::Npm | Ecosystem::Python => {
            Ok(format!("{}={}", entry.ecosystem.as_str(), entry.path))
        }
    }
}

fn run_targets(root: &Path) -> Result<ExitCode> {
    let inventory = read_lockfiles(root)?;
    for entry in &inventory.lockfile {
        output::line(&target_spec(entry)?);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_check(
    root: &Path,
    fail_stale: bool,
    max_age_override: Option<u32>,
    today_override: Option<&str>,
) -> Result<ExitCode> {
    let mut findings = Vec::new();
    let mut notes = Vec::new();
    check_lockfile_inventory(root, &mut findings)?;
    check_cargo_audit_sync(root, &mut findings)?;
    check_snapshot_age(
        root,
        fail_stale,
        max_age_override,
        today_override,
        &mut findings,
        &mut notes,
    )?;
    check::note(&notes);
    Ok(check::report(&findings))
}

fn check_lockfile_inventory(root: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let inventory = read_lockfiles(root)?;
    let mut declared: BTreeMap<String, Ecosystem> = BTreeMap::new();
    for entry in &inventory.lockfile {
        if declared
            .insert(entry.path.clone(), entry.ecosystem)
            .is_some()
        {
            findings.push(Finding::new(
                "lockfile-duplicate",
                &entry.path,
                format!("listed more than once in {LOCKFILES_FILE}"),
            ));
        }
        let expected_name = entry.ecosystem.expected_filename();
        let actual_name = Path::new(&entry.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if actual_name != expected_name {
            findings.push(Finding::new(
                "lockfile-ecosystem-mismatch",
                &entry.path,
                format!(
                    "ecosystem `{}` expects `{expected_name}`",
                    entry.ecosystem.as_str()
                ),
            ));
        }
        if !root.join(&entry.path).is_file() {
            findings.push(Finding::new(
                "lockfile-missing",
                &entry.path,
                format!("listed in {LOCKFILES_FILE} but not found on disk"),
            ));
        } else if entry.ecosystem == Ecosystem::Rust {
            let manifest = entry
                .path
                .strip_suffix("Cargo.lock")
                .map(|prefix| format!("{prefix}Cargo.toml"))
                .unwrap_or_default();
            if !root.join(&manifest).is_file() {
                findings.push(Finding::new(
                    "lockfile-manifest-missing",
                    &entry.path,
                    format!("expected Cargo manifest `{manifest}` beside Rust lockfile"),
                ));
            }
        }
    }

    let tracked = git::text(
        root,
        &[
            "ls-files",
            "--",
            "*Cargo.lock",
            "*pnpm-lock.yaml",
            "*uv.lock",
        ],
    )?;
    for path in tracked.lines().filter(|line| !line.is_empty()) {
        let excluded = inventory
            .exclude_prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix));
        if excluded {
            continue;
        }
        if !declared.contains_key(path) {
            findings.push(Finding::new(
                "lockfile-unlisted",
                path,
                format!("tracked lockfile is missing from {LOCKFILES_FILE}"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn parse_ignore_ids(toml_text: &str, label: &str) -> Result<Vec<String>> {
    let parsed: toml::Value =
        toml::from_str(toml_text).with_context(|| format!("parsing {label}"))?;
    let mut ids = Vec::new();
    if let Some(ignores) = parsed
        .get("advisories")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("ignore"))
        .and_then(toml::Value::as_array)
    {
        for entry in ignores {
            if let Some(id) = entry.as_str() {
                ids.push(id.to_owned());
            } else if let Some(id) = entry
                .as_table()
                .and_then(|table| table.get("id"))
                .and_then(toml::Value::as_str)
            {
                ids.push(id.to_owned());
            }
        }
    }
    Ok(ids)
}

fn check_cargo_audit_sync(root: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let deny_path = root.join("deny.toml");
    let audit_path = root.join(".cargo/audit.toml");
    let deny_text = std::fs::read_to_string(&deny_path)
        .with_context(|| format!("reading {}", deny_path.display()))?;
    let deny_ids: BTreeSet<String> = parse_ignore_ids(&deny_text, "deny.toml")?
        .into_iter()
        .collect();
    let audit_text = match std::fs::read_to_string(&audit_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            findings.push(Finding::new(
                "audit-toml-missing",
                ".cargo/audit.toml",
                "missing .cargo/audit.toml; run `xtask codegen` to generate it from deny.toml",
            ));
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", audit_path.display()));
        }
    };
    let audit_ids: BTreeSet<String> = parse_ignore_ids(&audit_text, ".cargo/audit.toml")?
        .into_iter()
        .collect();
    if deny_ids != audit_ids {
        findings.push(Finding::new(
            "audit-toml-drift",
            ".cargo/audit.toml",
            format!(
                "ignore IDs {audit_ids:?} differ from deny.toml {deny_ids:?}; run `xtask codegen`"
            ),
        ));
    }
    Ok(())
}

fn check_snapshot_age(
    root: &Path,
    fail_stale: bool,
    max_age_override: Option<u32>,
    today_override: Option<&str>,
    findings: &mut Vec<Finding>,
    notes: &mut Vec<Finding>,
) -> Result<()> {
    let pins_path = root.join(PINS_FILE);
    let raw = std::fs::read_to_string(&pins_path)
        .with_context(|| format!("reading {}", pins_path.display()))?;
    let pins: PinsFile =
        toml::from_str(&raw).with_context(|| format!("parsing {}", pins_path.display()))?;
    let Some(snapshot) = pins.snapshot else {
        findings.push(Finding::new(
            "advisories-snapshot-date-missing",
            PINS_FILE,
            "missing `[snapshot] date = \"YYYY-MM-DD\"` metadata",
        ));
        return Ok(());
    };
    let snapshot_date: Date = snapshot
        .date
        .parse()
        .with_context(|| format!("{PINS_FILE}: invalid `[snapshot].date` `{}`", snapshot.date))?;
    let today: Date = match today_override {
        Some(value) => value
            .parse()
            .with_context(|| format!("invalid `--today` date `{value}`"))?,
        None => Timestamp::now().to_zoned(TimeZone::UTC).date(),
    };
    let max_age_days = max_age_override
        .or(snapshot.max_age_days)
        .unwrap_or(DEFAULT_MAX_AGE_DAYS);
    let age_days = today
        .since(snapshot_date)
        .with_context(|| format!("computing age between {snapshot_date} and {today}"))?
        .get_days();
    let max_age_i32 = i32::try_from(max_age_days).unwrap_or(i32::MAX);
    let message = format!(
        "advisory snapshot dated {snapshot_date} is {age_days} days old (limit: {max_age_days} days; refresh via `just audit-live` + snapshot PR)"
    );
    if age_days > max_age_i32 && fail_stale {
        findings.push(Finding::new(
            "advisories-snapshot-stale",
            PINS_FILE,
            message,
        ));
    } else {
        notes.push(Finding::new("advisories-snapshot-age", PINS_FILE, message));
    }
    Ok(())
}

/// Checks out `pin`'s commit, alone, into `checkout`, unless it is checked
/// out there with no change. A commit the repository lacks, or a repository
/// it cannot reach, is a finding, and leaves no checkout.
fn fetch_rustsec(checkout: &Path, pin: &RustSec) -> Result<Vec<Finding>> {
    if checked_out_unchanged(checkout, &pin.commit)? {
        return Ok(Vec::new());
    }
    if checkout.exists() {
        std::fs::remove_dir_all(checkout)
            .with_context(|| format!("removing {}", checkout.display()))?;
    }
    std::fs::create_dir_all(checkout)
        .with_context(|| format!("creating {}", checkout.display()))?;
    succeeded(&git(checkout, &["init", "--quiet"])?, "git init")?;
    let fetched = git(
        checkout,
        &[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--end-of-options",
            &pin.repository,
            &pin.commit,
        ],
    )?;
    if !fetched.status.success() {
        std::fs::remove_dir_all(checkout)
            .with_context(|| format!("removing {}", checkout.display()))?;
        return Ok(vec![Finding::new(
            "missing-commit",
            "rustsec",
            format!(
                "{} has no commit {}, or cannot be reached ({}): correct the pin in {PINS_FILE}",
                pin.repository,
                pin.commit,
                String::from_utf8_lossy(&fetched.stderr).trim()
            ),
        )]);
    }
    succeeded(
        &git(checkout, &["checkout", "--quiet", "--detach", "FETCH_HEAD"])?,
        "git checkout",
    )?;
    Ok(Vec::new())
}

/// Whether `checkout` is its own repository with `commit` checked out and no
/// file changed, added or removed. The `.git` check comes first: without
/// it, Git would answer for the repository around `target/`.
fn checked_out_unchanged(checkout: &Path, commit: &str) -> Result<bool> {
    if !checkout.join(".git").is_dir() {
        return Ok(false);
    }
    let head = git(checkout, &["rev-parse", "HEAD"])?;
    if !head.status.success() || String::from_utf8_lossy(&head.stdout).trim() != commit {
        return Ok(false);
    }
    let status = git(
        checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    Ok(status.status.success() && status.stdout.is_empty())
}

/// Builds `git <args>` in `folder`, with no user or system configuration, so
/// a host's settings never change what is checked out, and with low-speed
/// timeouts so a stalled `git fetch` fails in 30s instead of hanging forever.
fn git_command(folder: &Path, args: &[&str]) -> ProcessCommand {
    let mut command = crate::git::command(folder);
    command
        .args([
            "-c",
            "init.defaultBranch=pinned",
            "-c",
            "advice.detachedHead=false",
        ])
        .args(crate::git::HTTP_LOW_SPEED_ARGS)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    command
}

/// Runs `git <args>` in `folder`, with no user or system configuration, so
/// a host's settings never change what is checked out.
fn git(folder: &Path, args: &[&str]) -> Result<Output> {
    git_command(folder, args).output().context("running git")
}

fn succeeded(output: &Output, what: &str) -> Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;

    use super::*;

    #[test]
    fn git_command_sets_low_speed_timeout() {
        let command = git_command(Path::new("."), &["fetch", "--quiet"]);
        let args: Vec<&OsStr> = command.get_args().collect();

        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("-c"), OsStr::new("http.lowSpeedLimit=1000")]),
            "expected -c http.lowSpeedLimit=1000 in git args: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("-c"), OsStr::new("http.lowSpeedTime=30")]),
            "expected -c http.lowSpeedTime=30 in git args: {args:?}"
        );
    }
}
