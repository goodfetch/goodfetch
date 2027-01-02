//! Verify recorded arm versions against the manifests and lockfiles at the
//! run's source commits (ADR 0025).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;

use super::builds::RunSources;
use super::types::{CommitSha, PublishError, PublishVersion, is_first_party_arm, sha256_prefixed};
use crate::competitor::{COMPETITOR_MANIFEST_FILE, competitor_dir_candidates};
use crate::identity::HostIdentity;
use crate::publication_inputs::{
    GitInspector, compute_commit_config_digest, normalize_git_rel_path, resolve_arm_at_commit,
};
use crate::stats::StandingComparison;
use crate::trial_schema::Layer3TrialRecord;
use crate::views::CellThreePlusOneViews;

pub(super) struct VerifiedArmInfo {
    pub(super) version: String,
    pub(super) config_digest: String,
    pub(super) manifest_path: Option<String>,
    pub(super) licenses_path: Option<String>,
}

#[derive(Deserialize)]
struct MinimalCompetitorManifest {
    version: String,
    #[serde(default)]
    lockfile: Option<String>,
}

pub(super) fn verify_competitor_locks_and_digests(
    repo_root: &Path,
    sources: &RunSources<'_>,
    host: &HostIdentity,
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
    trials: &[Layer3TrialRecord],
    git: &dyn GitInspector,
) -> Result<BTreeMap<String, VerifiedArmInfo>, PublishError> {
    let mut arms: BTreeSet<String> = BTreeSet::new();
    for cell in views {
        arms.insert(cell.arm.clone());
    }
    for standing in standings {
        arms.insert(standing.candidate_arm.clone());
        arms.insert(standing.rival_arm.clone());
    }

    let mut trial_versions_by_arm: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for trial in trials.iter().filter(|t| t.is_active()) {
        trial_versions_by_arm
            .entry(trial.key.arm.clone())
            .or_default()
            .insert(trial.key.product_version.clone());
    }

    let mut result = BTreeMap::new();
    let commit = sources.current.as_str();
    if let Some(prior) = &sources.previous {
        let version = PublishVersion::parse(prior.version)?;
        let tag = CommitSha::parse(&git.version_commit(repo_root, &version)?)?;
        if !prior.commit.matches(tag.as_str()) {
            return Err(PublishError::InvalidCommit {
                commit: prior.commit.as_str().to_owned(),
                reason: format!("previous release v{version} points to {tag}"),
            });
        }
    }
    for arm in arms {
        let host_version = host.pinned_version(&arm);
        let trial_versions = trial_versions_by_arm.get(&arm);
        if is_first_party_arm(super::types::measured_product_arm(&arm))
            && let Some(measured) = trial_versions
            && (measured.len() != 1
                || host_version.is_some_and(|version| !measured.contains(version)))
        {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!("inconsistent measured or host version for `{arm}`"),
            });
        }

        let info =
            if let Some(base) = arm.strip_suffix("@previous") {
                let prior = sources.previous.as_ref().ok_or_else(|| {
                    PublishError::InvalidClaimsEvidence {
                        reason: format!("missing validated source for `{arm}`"),
                    }
                })?;
                verify_first_party_arm(
                    repo_root,
                    prior.commit.as_str(),
                    base,
                    prior.version.to_owned(),
                    git,
                )?
            } else if is_first_party_arm(&arm) {
                let version = host_version
                    .map(str::to_owned)
                    .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
                    .unwrap_or_else(|| "0.0.0".to_owned());
                verify_first_party_arm(repo_root, commit, &arm, version, git)?
            } else {
                verify_external_competitor_arm(repo_root, commit, &arm, host, trial_versions, git)?
            };
        result.insert(arm, info);
    }

    Ok(result)
}

fn verify_first_party_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    run_version: String,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let (config_digest, manifest_path, licenses_path) =
        if let Some(resolved) = resolve_arm_at_commit(repo_root, commit, arm, git)? {
            let digest = compute_commit_config_digest(
                repo_root,
                commit,
                &resolved.competitor_dir,
                &resolved.manifest_text,
                git,
            )?;
            (digest, Some(resolved.manifest_rel), resolved.licenses_rel)
        } else {
            (sha256_prefixed(arm.as_bytes()), None, None)
        };
    Ok(VerifiedArmInfo {
        version: if run_version.is_empty() {
            "0.0.0".to_owned()
        } else {
            run_version
        },
        config_digest,
        manifest_path,
        licenses_path,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "external competitor arm verification checks manifest, host/trial version pins, lockfile pin, licenses.toml, and config digest cohesively"
)]
fn verify_external_competitor_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    host: &HostIdentity,
    trial_versions: Option<&BTreeSet<String>>,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let primary_candidate = competitor_dir_candidates(arm)
        .into_iter()
        .next()
        .unwrap_or_else(|| arm.to_owned());
    let fallback_manifest_rel =
        format!("goodfetch-bench/competitors/{primary_candidate}/{COMPETITOR_MANIFEST_FILE}");
    let display_run_ver = host
        .pinned_version(arm)
        .map(str::to_owned)
        .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
        .unwrap_or_default();

    let resolved = resolve_arm_at_commit(repo_root, commit, arm, git)?.ok_or_else(|| {
        PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: display_run_ver.clone(),
            locked_version: "<missing manifest>".to_owned(),
            lockfile: fallback_manifest_rel,
        }
    })?;
    let manifest: MinimalCompetitorManifest =
        toml::from_str(&resolved.manifest_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", resolved.manifest_rel),
        })?;

    let host_version = host
        .pinned_version(arm)
        .or_else(|| host.pinned_version(&resolved.competitor_dir));

    // Read lockfile upfront when declared so separated shared-manifest arms
    // (such as `stagehand` under `puppeteer-stagehand`) can verify their exact
    // package version directly against the committed lockfile.
    let lock_info: Option<(String, String, String)> = if let Some(lockfile_name) =
        manifest.lockfile.as_deref()
        && !lockfile_name.trim().is_empty()
        && lockfile_name != "stdlib"
        && !lockfile_name.contains("{workspace}")
    {
        let raw_lock_rel = format!(
            "goodfetch-bench/competitors/{}/{lockfile_name}",
            resolved.competitor_dir
        );
        let lock_rel = normalize_git_rel_path(&raw_lock_rel)?;
        let lock_text = git
            .file_at_commit(repo_root, commit, &lock_rel)?
            .ok_or_else(|| PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: manifest.version.clone(),
                locked_version: "<missing lockfile>".to_owned(),
                lockfile: lock_rel.clone(),
            })?;
        Some((lockfile_name.to_owned(), lock_rel, lock_text))
    } else {
        None
    };

    let arm_norm = arm.trim().to_ascii_lowercase();
    let is_shared_stagehand =
        arm_norm == "stagehand" && resolved.competitor_dir == "puppeteer-stagehand";

    // Validate host pinned_versions (if recorded) AND every active trial's product_version.
    let mut verified_versions: BTreeSet<String> = BTreeSet::new();
    let mut check_version = |ver: &str| -> Result<(), PublishError> {
        if ver == manifest.version {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        if is_shared_stagehand
            && let Some((lockfile_name, _, lock_text)) = lock_info.as_ref()
            && lockfile_pins_packages(
                &["@browserbasehq/stagehand", "stagehand"],
                lockfile_name,
                lock_text,
                ver,
            )
        {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: ver.to_owned(),
            locked_version: manifest.version.clone(),
            lockfile: resolved.manifest_rel.clone(),
        })
    };

    if let Some(ver) = host_version {
        check_version(ver)?;
    }
    if let Some(versions) = trial_versions {
        for ver in versions {
            check_version(ver)?;
        }
    }
    if verified_versions.is_empty() {
        return Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: "<missing>".to_owned(),
            locked_version: manifest.version,
            lockfile: resolved.manifest_rel,
        });
    }

    let resolved_version = verified_versions
        .iter()
        .find(|v| *v != &manifest.version)
        .or_else(|| verified_versions.iter().next())
        .cloned()
        .unwrap_or_else(|| manifest.version.clone());

    if let Some((lockfile_name, lock_rel, lock_text)) = lock_info.as_ref() {
        let packages = competitor_lock_packages(arm, &resolved.competitor_dir);
        if !lockfile_pins_packages(&packages, lockfile_name, lock_text, &resolved_version) {
            return Err(PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: resolved_version.clone(),
                locked_version: format!(
                    "<package `{arm}` at version `{resolved_version}` absent in lockfile>"
                ),
                lockfile: lock_rel.clone(),
            });
        }
    }

    let config_digest = compute_commit_config_digest(
        repo_root,
        commit,
        &resolved.competitor_dir,
        &resolved.manifest_text,
        git,
    )?;

    Ok(VerifiedArmInfo {
        version: resolved_version,
        config_digest,
        manifest_path: Some(resolved.manifest_rel),
        licenses_path: resolved.licenses_rel,
    })
}

fn competitor_lock_packages<'a>(arm: &'a str, resolved_dir: &'a str) -> Vec<&'a str> {
    match arm {
        "playwright" | "playwright-guard-off" => vec!["playwright", "playwright-core"],
        "puppeteer" | "puppeteer-guard-off" => vec!["puppeteer", "puppeteer-core"],
        "stagehand" | "stagehand-guard-off" if resolved_dir == "puppeteer-stagehand" => {
            vec![
                "@browserbasehq/stagehand",
                "stagehand",
                "puppeteer",
                "puppeteer-core",
            ]
        }
        "stagehand" | "stagehand-guard-off" => vec!["@browserbasehq/stagehand", "stagehand"],
        _ => match resolved_dir {
            "spider" => vec!["spider"],
            "crawlee-js" => vec![
                "@crawlee/cheerio",
                "@crawlee/playwright",
                "@crawlee/core",
                "crawlee",
            ],
            "crawlee-py" => vec!["crawlee"],
            "scrapy" => vec!["scrapy"],
            "playwright" => vec!["playwright", "playwright-core"],
            "puppeteer-stagehand" => {
                vec!["@browserbasehq/stagehand", "puppeteer", "puppeteer-core"]
            }
            "colly" => vec!["github.com/gocolly/colly/v2"],
            "playwright-mcp" => vec!["@playwright/mcp", "playwright-mcp"],
            "playwright-cli" => vec!["@playwright/cli", "playwright-cli"],
            other => vec![other],
        },
    }
}

fn lockfile_pins_packages(
    packages: &[&str],
    lockfile_name: &str,
    lockfile_contents: &str,
    version: &str,
) -> bool {
    let basename = lockfile_name.rsplit('/').next().unwrap_or(lockfile_name);
    match basename {
        "Cargo.lock" | "uv.lock" => toml_lock_pins_package(packages, lockfile_contents, version),
        "pnpm-lock.yaml" => pnpm_lock_pins_package(packages, lockfile_contents, version),
        "go.sum" | "go.mod" => go_lock_pins_package(packages, lockfile_contents, version),
        _ => {
            toml_lock_pins_package(packages, lockfile_contents, version)
                || pnpm_lock_pins_package(packages, lockfile_contents, version)
                || go_lock_pins_package(packages, lockfile_contents, version)
        }
    }
}

fn go_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let v_prefixed = if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    };
    lockfile_contents.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let (Some(module), Some(ver)) = (parts.next(), parts.next()) else {
            return false;
        };
        let clean_ver = ver.strip_suffix("/go.mod").unwrap_or(ver);
        packages.contains(&module) && (clean_ver == version || clean_ver == v_prefixed)
    })
}

fn toml_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let Ok(val) = toml::from_str::<toml::Value>(lockfile_contents) else {
        return false;
    };
    let Some(entries) = val.get("package").and_then(toml::Value::as_array) else {
        return false;
    };
    entries.iter().any(|entry| {
        let name = entry.get("name").and_then(toml::Value::as_str);
        let ver = entry.get("version").and_then(toml::Value::as_str);
        matches!((name, ver), (Some(n), Some(v)) if packages.contains(&n) && v == version)
    })
}

fn pnpm_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let lines: Vec<&str> = lockfile_contents.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        for pkg in packages {
            // Pattern 1: `'@crawlee/cheerio@3.18.2':` or `@crawlee/cheerio@3.18.2:` or `pkg@3.18.2(...)`
            let key_with_at = format!("{pkg}@{version}");
            if let Some(pos) = trimmed.find(&key_with_at) {
                let before_ok =
                    pos == 0 || matches!(trimmed.as_bytes()[pos - 1], b'\'' | b'"' | b'/' | b' ');
                let after_idx = pos + key_with_at.len();
                let after_ok = after_idx == trimmed.len()
                    || matches!(
                        trimmed.as_bytes()[after_idx],
                        b'\'' | b'"' | b':' | b'(' | b' ' | b'\t'
                    );
                if before_ok && after_ok {
                    return true;
                }
            }
            // Pattern 2: dependency key `pkg:` followed by `version: 3.18.2` (exact boundary).
            let key_colon = format!("{pkg}:");
            let quoted_colon = format!("'{pkg}':");
            if trimmed == key_colon || trimmed == quoted_colon {
                for next in lines.iter().skip(idx + 1).take(4) {
                    let next_trimmed = next.trim();
                    if let Some(rest) = next_trimmed.strip_prefix("version:") {
                        let candidate = rest.trim().trim_matches(|c| c == '\'' || c == '"');
                        let base = candidate.split('(').next().unwrap_or(candidate);
                        if base == version {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publication_inputs::competitor_config_digest_at_commit;
    use crate::publish::{compute_competitor_config_digest, compute_config_digest_from_parts};

    struct StubGit {
        files: BTreeMap<String, String>,
    }

    impl GitInspector for StubGit {
        fn version_commit(
            &self,
            _repo_root: &Path,
            _version: &PublishVersion,
        ) -> Result<String, PublishError> {
            Ok("1111111111111111111111111111111111111111".to_owned())
        }

        fn diff_files(
            &self,
            _repo_root: &Path,
            _from_commit: &str,
            _to_commit: &str,
        ) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }

        fn is_on_main(&self, _repo_root: &Path, _commit: &str) -> Result<bool, PublishError> {
            Ok(true)
        }

        fn file_at_commit(
            &self,
            _repo_root: &Path,
            _commit: &str,
            rel_path: &str,
        ) -> Result<Option<String>, PublishError> {
            Ok(self.files.get(rel_path).cloned())
        }

        fn list_dir_at_commit(
            &self,
            _repo_root: &Path,
            _commit: &str,
            rel_dir: &str,
        ) -> Result<Vec<String>, PublishError> {
            let prefix = format!("{rel_dir}/");
            Ok(self
                .files
                .keys()
                .filter(|path| path.starts_with(&prefix))
                .cloned()
                .collect())
        }

        fn dirty_files(&self, _repo_root: &Path) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }
    }

    fn minimal_manifest(name: &str, ecosystem: &str) -> String {
        format!(
            "name = \"{name}\"\n\
             display_name = \"{name}\"\n\
             ecosystem = \"{ecosystem}\"\n\
             tier = \"full\"\n\
             version = \"1.0.0\"\n\
             lockfile = \"stdlib\"\n\
             license = \"MIT\"\n\
             lifecycles = [\"cold\", \"warm\"]\n"
        )
    }

    #[rstest::rstest]
    #[case::adapter(
        "{dir}/../delegate/adapter.mjs",
        "competitors/delegate/adapter.mjs",
        true
    )]
    #[case::dependencies(
        "{dir}/../delegate/adapter.mjs",
        "competitors/delegate/package.json",
        true
    )]
    #[case::http_route("{dir}/adapter.py", "scaffolds/python/http_route.py", true)]
    #[case::frontier("{dir}/adapter.py", "scaffolds/python/http_frontier.py", true)]
    #[case::robots("{dir}/adapter.py", "scaffolds/python/robots.py", true)]
    #[case::unused("{dir}/adapter.py", "scaffolds/python/http_adapter_checks.py", false)]
    #[case::service_crawl("{dir}/adapter.py", "scaffolds/http/service_crawl.py", true)]
    #[case::container_pod("{dir}/adapter.py", "scaffolds/http/container_pod.py", true)]
    #[case::browser_type_only("{dir}/adapter.py", "scaffolds/http/service_browser.py", false)]
    #[case::service_browser(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/service_browser.py",
        true
    )]
    #[case::browser_without_crawl(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/service_crawl.py",
        false
    )]
    #[case::browser_without_pod(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/container_pod.py",
        false
    )]
    fn config_tracks_program_dependencies_on_disk_and_at_commit(
        #[case] entry: &str,
        #[case] changed: &str,
        #[case] affects_program: bool,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo");
        let eco = if Path::new(entry)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            "python"
        } else {
            "node"
        };
        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"{eco}\", \"{entry}\"]\n",
            minimal_manifest("demo", eco)
        );
        let mut files = BTreeMap::from([
            ("competitors/demo/competitor.toml", manifest.as_str()),
            ("scaffolds/node/runtime.mjs", "runtime"),
            ("scaffolds/python/runtime.py", "runtime"),
            ("scaffolds/python/http_route.py", "route"),
            (
                "scaffolds/python/http_frontier.py",
                "from robots import OriginRobots",
            ),
            ("scaffolds/python/robots.py", "robots"),
            ("scaffolds/python/http_adapter_checks.py", "test"),
            ("scaffolds/http/container_pod.py", "pod"),
            ("scaffolds/http/service_browser.py", "browser"),
            (
                "scaffolds/http/service_crawl.py",
                "if TYPE_CHECKING:\n    from service_browser import ServiceBrowser",
            ),
            (
                "competitors/delegate/adapter.py",
                "from service_browser import ServiceBrowser",
            ),
            ("competitors/delegate/adapter.mjs", "export default 1;"),
            ("competitors/delegate/package.json", r#"{"name":"demo"}"#),
        ]);
        if entry == "{dir}/adapter.py" {
            files.insert(
                "competitors/demo/adapter.py",
                "from http_route import HttpRoute\nfrom http_frontier import HttpTrial\n\
                 import container_pod\nimport service_crawl",
            );
        }
        let digest = |files: &BTreeMap<&str, &str>| {
            let mut git = StubGit {
                files: BTreeMap::new(),
            };
            for (&path, &source) in files {
                let full = tmp.path().join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, source).unwrap();
                git.files
                    .insert(format!("goodfetch-bench/{path}"), source.to_owned());
            }
            let disk = compute_competitor_config_digest(&comp_dir).unwrap();
            let committed =
                compute_commit_config_digest(tmp.path(), "abc", "demo", &manifest, &git).unwrap();
            assert_eq!(disk, committed);
            disk
        };
        let original = digest(&files);
        files.insert(changed, "new program");
        assert_eq!(digest(&files) != original, affects_program);
    }

    #[rstest::rstest]
    #[case::cli_log("playwright-cli", ".playwright-cli/console.log", "", false)]
    #[case::mcp_log("playwright-mcp", ".playwright-mcp/console.log", "", false)]
    #[case::go_test("colly", "main_test.go", "", false)]
    #[case::adapter_test("playwright", "adapter.test.mjs", "", false)]
    #[case::handler_test("foxhound", "handled.test.mjs", "", false)]
    #[case::checks("scrapy", "adapter_checks.py", "", false)]
    #[case::image_test("firecrawl-local", "test_build_image.py", "", false)]
    #[case::image_builder("firecrawl-local", "build_image.py", "", true)]
    #[case::unrelated_helper("demo", "adapter_checks.py", "", true)]
    #[case::run_command(
        "scrapy",
        "adapter_checks.py",
        "[run_cmd]\ndefault = ['python', '{dir}/adapter_checks.py']",
        true
    )]
    #[case::build_command(
        "firecrawl-local",
        "test_build_image.py",
        "[build_cmd]\nwindows = ['python', '{dir}\\test_build_image.py']",
        true
    )]
    fn configuration_tracks_only_program_inputs(
        #[case] name: &str,
        #[case] path: &str,
        #[case] commands: &str,
        #[case] affects_program: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("competitors").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!("{}\n{commands}", minimal_manifest(name, "http"));
        std::fs::write(dir.join("competitor.toml"), &manifest).unwrap();
        let prefix = format!("goodfetch-bench/competitors/{name}");
        let mut git = StubGit {
            files: BTreeMap::from([(format!("{prefix}/competitor.toml"), manifest.clone())]),
        };
        let committed = |git: &StubGit| {
            competitor_config_digest_at_commit(tmp.path(), "abc", name, git).unwrap()
        };
        let original = committed(&git);

        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "new file").unwrap();
        let disk = compute_competitor_config_digest(&dir).unwrap();
        assert_eq!(disk != original, affects_program);
        git.files
            .insert(format!("{prefix}/{path}"), "new file".into());
        assert_eq!(disk, committed(&git));
    }

    #[test]
    fn importing_a_test_module_makes_it_part_of_the_program() {
        let manifest = minimal_manifest("crawlee-py", "python");
        let mut files = BTreeMap::from([
            ("adapter.py".to_owned(), b"import adapter_checks".to_vec()),
            ("adapter_checks.py".to_owned(), b"limit = 2".to_vec()),
        ]);
        let original = compute_config_digest_from_parts(&manifest, &files).unwrap();
        files.insert("adapter_checks.py".to_owned(), b"limit = 3".to_vec());
        assert_ne!(
            compute_config_digest_from_parts(&manifest, &files).unwrap(),
            original
        );
    }

    #[test]
    fn committed_configuration_requires_a_manifest() {
        let git = StubGit {
            files: BTreeMap::new(),
        };
        assert!(matches!(
            competitor_config_digest_at_commit(Path::new("."), "abc", "demo", &git),
            Err(PublishError::InvalidRunData { .. })
        ));
    }

    #[test]
    fn competitor_digest_changes_when_python_shared_runtime_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-py");
        let scaffold_dir = tmp.path().join("scaffolds/python");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&scaffold_dir).expect("mkdir scaffold");

        let manifest = minimal_manifest("demo-py", "python");
        let adapter_src = b"import runtime\n";
        let runtime_v1 = b"def run(): return 1\n";
        let runtime_v2 = b"def run(): return 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.py"), adapter_src).expect("write adapter");
        std::fs::write(scaffold_dir.join("runtime.py"), runtime_v1).expect("write runtime v1");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("adapter.py".to_owned(), adapter_src.to_vec()),
                (
                    "scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_vec(),
                ),
            ]),
        )
        .expect("expected v1");
        assert_eq!(d1, expected_v1);

        std::fs::write(scaffold_dir.join("runtime.py"), runtime_v2).expect("write runtime v2");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("digest v2");
        assert_ne!(
            d1, d2,
            "modifying scaffolds/python/runtime.py must change Python competitor config digest"
        );
    }

    #[test]
    fn competitor_digest_changes_when_node_shared_runtime_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-node");
        let scaffold_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&scaffold_dir).expect("mkdir scaffold");

        let manifest = minimal_manifest("demo-node", "node");
        let adapter_src = b"import { runAdapterCli } from '../../scaffolds/node/runtime.mjs';\n";
        let runtime_v1 = b"export const VERSION = 1;\n";
        let runtime_v2 = b"export const VERSION = 2;\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.mjs"), adapter_src).expect("write adapter");
        std::fs::write(scaffold_dir.join("runtime.mjs"), runtime_v1).expect("write runtime v1");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("adapter.mjs".to_owned(), adapter_src.to_vec()),
                ("scaffolds/node/runtime.mjs".to_owned(), runtime_v1.to_vec()),
            ]),
        )
        .expect("expected v1");
        assert_eq!(d1, expected_v1);

        std::fs::write(scaffold_dir.join("runtime.mjs"), runtime_v2).expect("write runtime v2");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("digest v2");
        assert_ne!(
            d1, d2,
            "modifying scaffolds/node/runtime.mjs must change Node competitor config digest"
        );
    }

    #[test]
    fn competitor_digest_ignores_unrelated_runtime_and_missing_scaffolds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-rs");
        let py_dir = tmp.path().join("scaffolds/python");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = minimal_manifest("demo-rs", "rust");
        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("main.rs"), b"fn main() {}\n").expect("write main.rs");
        std::fs::write(py_dir.join("runtime.py"), b"v = 1\n").expect("write py runtime");
        std::fs::write(node_dir.join("runtime.mjs"), b"export const v = 1;\n")
            .expect("write node runtime");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("rust digest 1");
        std::fs::write(py_dir.join("runtime.py"), b"v = 2\n").expect("update py runtime");
        std::fs::write(node_dir.join("runtime.mjs"), b"export const v = 2;\n")
            .expect("update node runtime");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("rust digest 2");
        assert_eq!(
            d1, d2,
            "non-Python/Node competitor digest must not depend on scaffolds runtimes"
        );

        // Standalone temp dir without sibling `scaffolds/` must succeed cleanly.
        let isolated = tempfile::tempdir().expect("isolated tempdir");
        std::fs::write(
            isolated.path().join("competitor.toml"),
            minimal_manifest("iso-py", "python"),
        )
        .expect("write isolated manifest");
        std::fs::write(isolated.path().join("adapter.py"), b"pass\n")
            .expect("write isolated adapter");
        let iso_digest =
            compute_competitor_config_digest(isolated.path()).expect("isolated digest");
        assert!(iso_digest.starts_with("sha256:"));
    }

    #[test]
    fn commit_config_digest_matches_disk_digest_with_shared_runtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-py");
        let py_dir = tmp.path().join("scaffolds/python");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");

        let manifest = minimal_manifest("demo-py", "python");
        let adapter_src = "import runtime\n";
        let runtime_v1 = "def run(): return 1\n";
        let runtime_v2 = "def run(): return 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.py"), adapter_src).expect("write adapter");
        std::fs::write(py_dir.join("runtime.py"), runtime_v1).expect("write runtime");

        let disk_digest = compute_competitor_config_digest(&comp_dir).expect("disk digest");
        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/demo-py/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/competitors/demo-py/adapter.py".to_owned(),
                    adapter_src.to_owned(),
                ),
                (
                    "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "demo-py", &manifest, &git_v1)
                .expect("commit digest v1");
        assert_eq!(disk_digest, commit_v1);

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "demo-py", &manifest, &git_v2)
                .expect("commit digest v2");
        assert_ne!(commit_v1, commit_v2);
    }

    #[test]
    fn delegated_node_competitor_digest_tracks_shared_runtime_on_disk_and_commit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/puppeteer");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"node\", \"{{dir}}/../puppeteer-stagehand/adapter.mjs\", \"--arm\", \"puppeteer\"]\n",
            minimal_manifest("puppeteer", "node")
        );
        let licenses = "package = []\n";
        let runtime_v1 = "export const RUNTIME_VERSION = 1;\n";
        let runtime_v2 = "export const RUNTIME_VERSION = 2;\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("licenses.toml"), licenses).expect("write licenses");
        std::fs::write(node_dir.join("runtime.mjs"), runtime_v1).expect("write runtime v1");

        let disk_v1 = compute_competitor_config_digest(&comp_dir).expect("disk digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("licenses.toml".to_owned(), licenses.as_bytes().to_vec()),
                (
                    "scaffolds/node/runtime.mjs".to_owned(),
                    runtime_v1.as_bytes().to_vec(),
                ),
            ]),
        )
        .expect("expected v1");
        assert_eq!(disk_v1, expected_v1);

        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/puppeteer/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/competitors/puppeteer/licenses.toml".to_owned(),
                    licenses.to_owned(),
                ),
                (
                    "goodfetch-bench/scaffolds/node/runtime.mjs".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "puppeteer", &manifest, &git_v1)
                .expect("commit digest v1");
        assert_eq!(disk_v1, commit_v1);

        std::fs::write(node_dir.join("runtime.mjs"), runtime_v2).expect("write runtime v2");
        let disk_v2 = compute_competitor_config_digest(&comp_dir).expect("disk digest v2");
        assert_ne!(
            disk_v1, disk_v2,
            "modifying scaffolds/node/runtime.mjs must change delegated Node competitor digest"
        );

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/node/runtime.mjs".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "puppeteer", &manifest, &git_v2)
                .expect("commit digest v2");
        assert_eq!(disk_v2, commit_v2);
        assert_ne!(commit_v1, commit_v2);
    }

    #[test]
    fn delegated_python_run_cmd_competitor_digest_tracks_shared_runtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-http-delegate");
        let py_dir = tmp.path().join("scaffolds/python");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"python3\", \"{{dir}}/../webclaw/adapter.py\"]\n",
            minimal_manifest("demo-http-delegate", "http")
        );
        let runtime_v1 = "RUNTIME_VERSION = 1\n";
        let runtime_v2 = "RUNTIME_VERSION = 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(py_dir.join("runtime.py"), runtime_v1).expect("write py runtime v1");
        std::fs::write(node_dir.join("runtime.mjs"), "export const v = 1;\n")
            .expect("write node runtime");

        let disk_v1 = compute_competitor_config_digest(&comp_dir).expect("disk digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([(
                "scaffolds/python/runtime.py".to_owned(),
                runtime_v1.as_bytes().to_vec(),
            )]),
        )
        .expect("expected v1");
        assert_eq!(disk_v1, expected_v1);

        // Mutating unrelated Node runtime must not change a Python-delegated HTTP arm.
        std::fs::write(node_dir.join("runtime.mjs"), "export const v = 2;\n")
            .expect("update node runtime");
        let disk_after_node_edit =
            compute_competitor_config_digest(&comp_dir).expect("disk digest after node edit");
        assert_eq!(disk_v1, disk_after_node_edit);

        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/demo-http-delegate/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 = compute_commit_config_digest(
            tmp.path(),
            "deadbeef",
            "demo-http-delegate",
            &manifest,
            &git_v1,
        )
        .expect("commit digest v1");
        assert_eq!(disk_v1, commit_v1);

        std::fs::write(py_dir.join("runtime.py"), runtime_v2).expect("write py runtime v2");
        let disk_v2 = compute_competitor_config_digest(&comp_dir).expect("disk digest v2");
        assert_ne!(disk_v1, disk_v2);

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 = compute_commit_config_digest(
            tmp.path(),
            "deadbeef",
            "demo-http-delegate",
            &manifest,
            &git_v2,
        )
        .expect("commit digest v2");
        assert_eq!(disk_v2, commit_v2);
        assert_ne!(commit_v1, commit_v2);
    }

    #[rstest::rstest]
    #[case::puppeteer("puppeteer")]
    #[case::stagehand("stagehand")]
    #[case::playwright_cli("playwright-cli")]
    fn live_delegated_node_competitors_hash_node_shared_runtime(#[case] slug: &str) {
        let bench_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let runtime_bytes =
            std::fs::read(bench_root.join("scaffolds/node/runtime.mjs")).expect("read runtime.mjs");

        let live_dir = bench_root.join("competitors").join(slug);
        let manifest_toml =
            std::fs::read_to_string(live_dir.join("competitor.toml")).expect("read manifest");

        assert!(
            !live_dir.join("adapter.mjs").exists(),
            "{slug} is expected to be a dedicated-manifest delegating competitor without local adapter.mjs"
        );

        let mut files = BTreeMap::from([(
            "licenses.toml".to_owned(),
            std::fs::read(live_dir.join("licenses.toml")).expect("read licenses"),
        )]);
        let parent = match slug {
            "playwright-cli" => "playwright-mcp",
            _ => "puppeteer-stagehand",
        };
        for file in ["adapter.mjs", "package.json", "pnpm-workspace.yaml"] {
            let source = format!("competitors/{parent}/{file}");
            files.insert(
                source.clone(),
                std::fs::read(bench_root.join(source)).unwrap(),
            );
        }
        let without_runtime =
            compute_config_digest_from_parts(&manifest_toml, &files).expect("no runtime");
        files.insert("scaffolds/node/runtime.mjs".to_owned(), runtime_bytes);
        let expected_with_runtime =
            compute_config_digest_from_parts(&manifest_toml, &files).expect("with runtime");

        let actual = compute_competitor_config_digest(&live_dir).expect("live digest");
        assert_eq!(
            actual, expected_with_runtime,
            "live {slug} digest must include scaffolds/node/runtime.mjs"
        );
        assert_ne!(
            actual, without_runtime,
            "live {slug} digest must differ from digest without scaffolds/node/runtime.mjs"
        );
    }
}
