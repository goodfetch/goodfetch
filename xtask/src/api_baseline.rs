//! What the API breakage checks compare with and how they judge what they
//! find (ADR 0030, issue 148): `compat/api.toml`'s previous release's
//! commit and the breaks it announces for the next major. `xtask api-check`
//! compares the contracts with that commit, `xtask semver-checks` the Rust
//! crates under semver, and `xtask sdk-api` the TypeScript and Python SDK
//! packages; each judges the announcements of its own subjects, so an
//! announcement of another's is never one without a break.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{ExitCode, Stdio};

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::releases::ReleasesFile;
use serde::Deserialize;

use crate::check::{self, Finding};
use crate::git;
use crate::products;

/// The pre-release placeholder version used before the first preview/release
/// (ADR 0030). Any version other than this enforces API breakage checks even
/// before `compat/releases.toml` records the published release.
const PRE_RELEASE_ZERO: &str = "0.0.0";

/// The previous release's commit and the announced breaks.
const API: &str = "compat/api.toml";

/// The record of published stable releases (ADR 0066).
pub(crate) const RELEASES: &str = "compat/releases.toml";

/// How the subject of a Rust crate's break starts: `xtask semver-checks`
/// judges those announcements.
pub(crate) const RUST: &str = "rust ";
/// How the subject of a TypeScript or Python package's break starts:
/// `xtask sdk-api` judges those announcements.
pub(crate) const TYPESCRIPT: &str = "typescript ";
pub(crate) const PYTHON: &str = "python ";

/// Whether `entry` is a package's break, which `xtask semver-checks` or
/// `xtask sdk-api` judges; `xtask api-check` judges every other.
pub(crate) fn is_package_break(entry: &str) -> bool {
    [RUST, TYPESCRIPT, PYTHON]
        .iter()
        .any(|prefix| entry.starts_with(prefix))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Api {
    /// The commit that stands for the previous release of the major.
    previous: String,
    #[serde(default)]
    announced: Vec<Announced>,
}

/// A break announced for the next major.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Announced {
    /// The finding's subject: `<collie|foxhound> <section> <name>`,
    /// `bundle outputs <command>`, `bundle command_failed` or
    /// `collie-client connection <message>` for the contracts,
    /// `rust <crate> <lint> <item>` for a crate's ([`RUST`]),
    /// `typescript <entry> <name>` and `python <module> <name>` for an SDK
    /// package's ([`TYPESCRIPT`], [`PYTHON`]).
    entry: String,
    /// Why, as the release notes will say it.
    reason: String,
}

/// Whether API breakage checks fail on unannounced breaks or report them as
/// pre-release notes before the first stable release is recorded in
/// [`RELEASES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Enforce,
    ReportOnly,
}

/// Determines the API breakage enforcement mode from [`RELEASES`], git
/// release tags (`v*`), and the workspace / product version:
/// - missing [`RELEASES`] -> [`Mode::Enforce`] (fail-closed, preserving
///   hermetic enforcement fixtures);
/// - malformed [`RELEASES`] or manifest -> `Err`;
/// - at least one `[[release]]` entry in [`RELEASES`] -> [`Mode::Enforce`];
/// - any `v*` release tag in git -> [`Mode::Enforce`];
/// - a non-`0.0.0` Collie or workspace version -> [`Mode::Enforce`];
/// - otherwise (pre-release `0.0.0`, no `v*` tag, empty [`RELEASES`]) ->
///   [`Mode::ReportOnly`].
pub(crate) fn enforcement_mode(root: &Path) -> Result<Mode> {
    let path = root.join(RELEASES);
    if !path.exists() {
        return Ok(Mode::Enforce);
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {RELEASES}"))?;
    let releases: ReleasesFile =
        toml::from_str(&text).with_context(|| format!("parsing {RELEASES}"))?;
    if !releases.release.is_empty() {
        return Ok(Mode::Enforce);
    }
    if has_release_tag(root)? || has_non_zero_version(root)? {
        return Ok(Mode::Enforce);
    }
    Ok(Mode::ReportOnly)
}

fn has_release_tag(root: &Path) -> Result<bool> {
    if !git::succeeds(root, &["rev-parse", "--git-dir"])? {
        return Ok(false);
    }
    let tags = git::text(root, &["tag", "-l", "v*"]).context("listing git v* release tags")?;
    Ok(tags.lines().any(|line| !line.trim().is_empty()))
}

fn has_non_zero_version(root: &Path) -> Result<bool> {
    let collie_manifest = root.join(products::COLLIE.folder).join("Cargo.toml");
    if collie_manifest.is_file() {
        let text = std::fs::read_to_string(&collie_manifest)
            .with_context(|| format!("reading {}", collie_manifest.display()))?;
        let table: toml::Table = toml::from_str(&text)
            .with_context(|| format!("parsing {}", collie_manifest.display()))?;
        if let Some(version) = table
            .get("package")
            .and_then(|pkg| pkg.get("version"))
            .and_then(toml::Value::as_str)
        {
            return Ok(version != PRE_RELEASE_ZERO);
        }
    }
    let root_manifest = root.join("Cargo.toml");
    if root_manifest.is_file() {
        let text = std::fs::read_to_string(&root_manifest)
            .with_context(|| format!("reading {}", root_manifest.display()))?;
        let table: toml::Table = toml::from_str(&text)
            .with_context(|| format!("parsing {}", root_manifest.display()))?;
        let version = table
            .get("workspace")
            .and_then(|ws| ws.get("package"))
            .and_then(|pkg| pkg.get("version"))
            .and_then(toml::Value::as_str)
            .or_else(|| {
                table
                    .get("package")
                    .and_then(|pkg| pkg.get("version"))
                    .and_then(toml::Value::as_str)
            });
        if let Some(version) = version {
            return Ok(version != PRE_RELEASE_ZERO);
        }
    }
    Ok(false)
}

/// Emits a pre-release report-only note and returns exit 0 when no stable
/// release is recorded in [`RELEASES`].
pub(crate) fn pre_release_skip_note(what: &str) -> ExitCode {
    check::note(&[Finding::new(
        "pre-release-skip",
        RELEASES,
        format!("{what} is report-only before the first published release in {RELEASES}"),
    )]);
    ExitCode::SUCCESS
}

/// What an API breakage check compares with: the previous release's commit
/// and the breaks announced for the next major, from [`API`].
pub(crate) struct Baseline {
    /// The previous release's commit, its full name.
    pub(crate) commit: String,
    announced: Vec<Announced>,
    mode: Mode,
}

/// Reads [`API`] and resolves its previous release's commit.
pub(crate) fn baseline(root: &Path) -> Result<Baseline> {
    let mode = enforcement_mode(root)?;
    let text = std::fs::read_to_string(root.join(API)).with_context(|| format!("reading {API}"))?;
    let api: Api = toml::from_str(&text).with_context(|| format!("parsing {API}"))?;
    let commit = git::commit(root, &api.previous)
        .with_context(|| format!("resolving {API}'s previous release `{}`", api.previous))?;
    Ok(Baseline {
        commit,
        announced: api.announced,
        mode,
    })
}

/// Writes the files of `commit` under `paths` into the new folder `into`,
/// with `git archive`: the whole tree when `paths` is empty, and only the
/// paths the commit has otherwise.
pub(crate) fn archive(root: &Path, commit: &str, paths: &[&str], into: &Path) -> Result<()> {
    std::fs::create_dir_all(into).with_context(|| format!("creating {}", into.display()))?;
    let mut listing = vec!["ls-tree", "--name-only", commit, "--"];
    listing.extend(paths);
    let present = if paths.is_empty() {
        Vec::new()
    } else {
        let listed = git::text(root, &listing)
            .with_context(|| format!("listing {} in {commit}", paths.join(", ")))?;
        let present: Vec<String> = listed.lines().map(str::to_owned).collect();
        if present.is_empty() {
            return Ok(());
        }
        present
    };
    let mut archive = git::command(root)
        .args(["archive", "--format=tar", commit, "--"])
        .args(&present)
        .stdout(Stdio::piped())
        .spawn()
        .context("running git archive")?;
    let tar = archive
        .stdout
        .take()
        .context("invariant: git archive's output is piped")?;
    let extracted = std::process::Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(into)
        .stdin(tar)
        .status()
        .context("running tar")?;
    let archived = archive.wait().context("waiting for git archive")?;
    if !archived.success() || !extracted.success() {
        bail!(
            "writing the tree of {commit} under {} failed",
            into.display()
        );
    }
    Ok(())
}

impl Baseline {
    /// Whether this workspace is pre-release report-only (zero published
    /// releases in [`RELEASES`]).
    pub(crate) fn is_report_only(&self) -> bool {
        self.mode == Mode::ReportOnly
    }

    /// Validates the announcements owned by the calling check, returning any
    /// `announcement-without-reason` or `duplicate-announcement` findings.
    /// These structural errors always fail, even in [`Mode::ReportOnly`].
    pub(crate) fn announcement_errors(&self, owns: impl Fn(&str) -> bool) -> Vec<Finding> {
        self.collect_announced(owns).1
    }

    fn collect_announced(
        &self,
        owns: impl Fn(&str) -> bool,
    ) -> (BTreeMap<&str, &Announced>, Vec<Finding>) {
        let mut announced: BTreeMap<&str, &Announced> = BTreeMap::new();
        let mut findings = Vec::new();
        for announcement in self
            .announced
            .iter()
            .filter(|announcement| owns(&announcement.entry))
        {
            if announcement.reason.trim().is_empty() {
                findings.push(Finding::new(
                    "announcement-without-reason",
                    &announcement.entry,
                    "an announced break says why, for the release notes",
                ));
            }
            if announced.contains_key(announcement.entry.as_str()) {
                findings.push(Finding::new(
                    "duplicate-announcement",
                    &announcement.entry,
                    format!(
                        "{API} announces this entry more than once; combine the reasons into one `[[announced]]` entry"
                    ),
                ));
            } else {
                announced.insert(announcement.entry.as_str(), announcement);
            }
        }
        (announced, findings)
    }

    /// Judges the changes of each entry against the announcements whose
    /// subject `owns` gives to the calling check: a break fails unless
    /// announced, an announcement fails without a reason or without a break
    /// to pass, and additions and announced breaks are notes. In
    /// [`Mode::ReportOnly`], unannounced breaks and stale announcements are
    /// reported as notes rather than blocking findings, while duplicate and
    /// reasonless announcements still fail.
    pub(crate) fn verdict(
        &self,
        owns: impl Fn(&str) -> bool,
        entries: &BTreeMap<String, Changes>,
    ) -> Outcome {
        let (mut announced, mut findings) = self.collect_announced(owns);
        let mut notes = Vec::new();
        for (entry, changes) in entries {
            if !changes.breaks.is_empty() {
                let breaks = changes.breaks.join("; ");
                match announced.remove(entry.as_str()) {
                    Some(announcement) => notes.push(Finding::new(
                        "announced-break",
                        entry,
                        format!("{breaks} (announced: {})", announcement.reason),
                    )),
                    None => match self.mode {
                        Mode::Enforce => findings.push(Finding::new(
                            "unannounced-break",
                            entry,
                            format!(
                                "{breaks}; a break waits for the next major: announce it in {API}, or keep the entry compatible"
                            ),
                        )),
                        Mode::ReportOnly => notes.push(Finding::new(
                            "pre-release-break",
                            entry,
                            format!(
                                "{breaks} (report-only before the first published release in {RELEASES})"
                            ),
                        )),
                    },
                }
            } else if !changes.additions.is_empty() {
                notes.push(Finding::new(
                    "addition",
                    entry,
                    changes.additions.join("; "),
                ));
            }
        }
        for entry in announced.keys() {
            match self.mode {
                Mode::Enforce => findings.push(Finding::new(
                    "announced-without-break",
                    *entry,
                    format!("{API} announces a break that the comparison with the previous release no longer finds"),
                )),
                Mode::ReportOnly => notes.push(Finding::new(
                    "pre-release-announced-without-break",
                    *entry,
                    format!(
                        "{API} announces a break that the comparison with the previous release no longer finds (report-only before the first published release in {RELEASES})"
                    ),
                )),
            }
        }
        Outcome { findings, notes }
    }
}

/// What changed in one entry since the previous release.
#[derive(Default)]
pub(crate) struct Changes {
    breaks: Vec<String>,
    additions: Vec<String>,
}

impl Changes {
    pub(crate) fn breaks(&mut self, at: &str, what: impl std::fmt::Display) {
        self.breaks.push(format!("{at}: {what}"));
    }

    pub(crate) fn adds(&mut self, at: &str, what: impl std::fmt::Display) {
        self.additions.push(format!("{at}: {what}"));
    }

    /// Whether nothing changed.
    pub(crate) fn is_empty(&self) -> bool {
        self.breaks.is_empty() && self.additions.is_empty()
    }
}

/// What the comparison found: the breaks that fail and the notes beside them.
pub(crate) struct Outcome {
    pub(crate) findings: Vec<Finding>,
    pub(crate) notes: Vec<Finding>,
}

impl Outcome {
    /// Writes the notes, then the findings, and returns the exit code.
    pub(crate) fn report(&self) -> ExitCode {
        check::note(&self.notes);
        check::report(&self.findings)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::{
        API, Announced, Api, Baseline, Changes, Mode, RELEASES, TYPESCRIPT, enforcement_mode,
    };

    const ONE_RELEASE_TOML: &str = r#"
[[release]]
version = "0.1.0"
formats = {}

[release.collie.helm_chart]
name = "ghcr.io/goodfetch/charts/goodfetch-collie"
url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-collie/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000001"
attestation = { url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-collie/manifests/sha256-1.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000002" }

[release.collie.image]
name = "ghcr.io/goodfetch/goodfetch-collie"
url = "https://ghcr.io/v2/goodfetch/goodfetch-collie/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000003"
attestation = { url = "https://ghcr.io/v2/goodfetch/goodfetch-collie/manifests/sha256-3.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000004" }

[release.foxhound.helm_chart]
name = "ghcr.io/goodfetch/charts/goodfetch-foxhound"
url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-foxhound/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000005"
attestation = { url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-foxhound/manifests/sha256-5.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000006" }

[release.foxhound.image]
name = "ghcr.io/goodfetch/goodfetch-foxhound"
url = "https://ghcr.io/v2/goodfetch/goodfetch-foxhound/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000007"
attestation = { url = "https://ghcr.io/v2/goodfetch/goodfetch-foxhound/manifests/sha256-7.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000008" }

[release.collie_client.npm]
name = "@goodfetch/collie-client"
url = "https://registry.npmjs.org/@goodfetch/collie-client/-/collie-client-0.1.0.tgz"
sha256 = "0000000000000000000000000000000000000000000000000000000000000009"
attestation = { url = "https://registry.npmjs.org/-/npm/v1/attestations/@goodfetch/collie-client@0.1.0", sha256 = "000000000000000000000000000000000000000000000000000000000000000a" }

[release.collie_client.pypi]
name = "goodfetch_collie_client-0.1.0-py3-none-any.whl"
url = "https://files.pythonhosted.org/packages/goodfetch_collie_client-0.1.0-py3-none-any.whl"
sha256 = "000000000000000000000000000000000000000000000000000000000000000b"
attestation = { url = "https://pypi.org/integrity/goodfetch-collie-client/0.1.0/goodfetch_collie_client-0.1.0-py3-none-any.whl/provenance", sha256 = "000000000000000000000000000000000000000000000000000000000000000c" }

[release.collie_client.crates_io]
name = "goodfetch-collie-client"
url = "https://static.crates.io/crates/goodfetch-collie-client/goodfetch-collie-client-0.1.0.crate"
sha256 = "000000000000000000000000000000000000000000000000000000000000000d"
attestation = { url = "https://github.com/goodfetch/goodfetch/releases/download/v0.1.0/goodfetch-collie-client-0.1.0.crate.sigstore.json", sha256 = "000000000000000000000000000000000000000000000000000000000000000e" }
"#;

    #[test]
    fn enforcement_mode_is_fail_closed_when_missing_malformed_or_populated() {
        let dir = tempfile::tempdir().unwrap();
        // Missing compat/releases.toml -> Enforce (fail-closed)
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::Enforce);

        std::fs::create_dir_all(dir.path().join("compat")).unwrap();
        let releases_path = dir.path().join(RELEASES);

        // Present with zero [[release]] entries -> ReportOnly
        std::fs::write(&releases_path, "# Nothing is released yet.\n").unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::ReportOnly);

        // Present with >=1 [[release]] entry -> Enforce
        std::fs::write(&releases_path, ONE_RELEASE_TOML).unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::Enforce);

        // Malformed compat/releases.toml -> Err
        std::fs::write(&releases_path, "not valid = [toml\n").unwrap();
        assert!(enforcement_mode(dir.path()).is_err());
    }

    #[test]
    fn enforcement_mode_enforces_on_non_zero_version_or_git_release_tag() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("compat")).unwrap();
        std::fs::write(dir.path().join(RELEASES), "# Nothing is released yet.\n").unwrap();

        // Workspace version 0.0.0 -> ReportOnly.
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\n\n[workspace.package]\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::ReportOnly);

        // Non-0.0.0 workspace version (e.g. 0.1.0-rc.1) -> Enforce even with empty releases.toml.
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\n\n[workspace.package]\nversion = \"0.1.0-rc.1\"\n",
        )
        .unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::Enforce);

        // Reset workspace to 0.0.0, set Collie crate version to 0.1.0-rc.1 (as `release prepare` does).
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\n\n[workspace.package]\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        let collie_dir = dir.path().join("crates/goodfetch-collie");
        std::fs::create_dir_all(&collie_dir).unwrap();
        std::fs::write(
            collie_dir.join("Cargo.toml"),
            "[package]\nname = \"goodfetch-collie\"\nversion = \"0.1.0-rc.1\"\n",
        )
        .unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::Enforce);

        // Reset Collie crate to workspace-inherited 0.0.0 -> back to ReportOnly.
        std::fs::write(
            collie_dir.join("Cargo.toml"),
            "[package]\nname = \"goodfetch-collie\"\nversion.workspace = true\n",
        )
        .unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::ReportOnly);

        // Initialize a git repo with a commit and no v* tag -> ReportOnly.
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Test"][..],
            &["config", "user.email", "test@example.com"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            crate::git::bytes(dir.path(), args).unwrap();
        }
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::ReportOnly);

        // Add a v* release tag -> Enforce even with empty releases.toml and 0.0.0 version.
        crate::git::bytes(dir.path(), &["tag", "v0.1.0-rc.1"]).unwrap();
        assert_eq!(enforcement_mode(dir.path()).unwrap(), Mode::Enforce);
    }

    #[test]
    fn report_only_mode_downgrades_breaks_and_stale_announcements_but_keeps_structural_errors() {
        let broken = "typescript @goodfetch/collie OpenOptions";
        let stale = "typescript @goodfetch/collie StaleType";
        let dup = "typescript @goodfetch/collie DupType";
        let baseline = Baseline {
            commit: "0000000000000000000000000000000000000000".to_owned(),
            announced: vec![
                Announced {
                    entry: stale.to_owned(),
                    reason: "No longer broken.".to_owned(),
                },
                Announced {
                    entry: dup.to_owned(),
                    reason: "First.".to_owned(),
                },
                Announced {
                    entry: dup.to_owned(),
                    reason: "   ".to_owned(),
                },
            ],
            mode: Mode::ReportOnly,
        };
        assert!(baseline.is_report_only());

        let mut entries = BTreeMap::new();
        let mut changes = Changes::default();
        changes.breaks("member", "removed");
        entries.insert(broken.to_owned(), changes);

        let outcome = baseline.verdict(|name| name.starts_with(TYPESCRIPT), &entries);

        let note_kinds: Vec<(&str, &str)> = outcome
            .notes
            .iter()
            .map(|n| (n.kind, n.subject.as_str()))
            .collect();
        assert!(note_kinds.contains(&("pre-release-break", broken)));
        assert!(note_kinds.contains(&("pre-release-announced-without-break", stale)));

        let finding_kinds: Vec<(&str, &str)> = outcome
            .findings
            .iter()
            .map(|f| (f.kind, f.subject.as_str()))
            .collect();
        assert!(finding_kinds.contains(&("duplicate-announcement", dup)));
        assert!(finding_kinds.contains(&("announcement-without-reason", dup)));
        assert!(
            !finding_kinds
                .iter()
                .any(|(kind, _)| matches!(*kind, "unannounced-break" | "announced-without-break"))
        );
    }

    #[test]
    fn duplicate_announced_entry_is_rejected() {
        let entry = "typescript @goodfetch/collie-client/generated CollieOperationTypes";
        let baseline = Baseline {
            commit: "0000000000000000000000000000000000000000".to_owned(),
            announced: vec![
                Announced {
                    entry: entry.to_owned(),
                    reason: "First breaking change rationale.".to_owned(),
                },
                Announced {
                    entry: entry.to_owned(),
                    reason: "Second breaking change rationale.".to_owned(),
                },
            ],
            mode: Mode::Enforce,
        };
        let mut entries = BTreeMap::new();
        let mut changes = Changes::default();
        changes.breaks("member", "added");
        entries.insert(entry.to_owned(), changes);

        let outcome = baseline.verdict(|name| name.starts_with(TYPESCRIPT), &entries);

        assert!(
            outcome
                .findings
                .iter()
                .any(|finding| finding.kind == "duplicate-announcement" && finding.subject == entry),
            "expected duplicate-announcement finding, got: {:?}",
            outcome
                .findings
                .iter()
                .map(|finding| (finding.kind, finding.subject.as_str()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn committed_compat_api_toml_has_no_duplicate_entries() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("invariant: xtask lives one level beneath repository root");
        let text = std::fs::read_to_string(root.join(API)).unwrap();
        let api: Api = toml::from_str(&text).unwrap();
        let baseline = Baseline {
            commit: api.previous,
            announced: api.announced,
            mode: Mode::Enforce,
        };
        let outcome = baseline.verdict(|_| true, &BTreeMap::new());
        let duplicates: Vec<&str> = outcome
            .findings
            .iter()
            .filter(|finding| finding.kind == "duplicate-announcement")
            .map(|finding| finding.subject.as_str())
            .collect();
        assert_eq!(duplicates, Vec::<&str>::new());
    }
}
