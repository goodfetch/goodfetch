//! Match the exact adapter on disk with the version and configuration under
//! review. Take these readings outside all measured intervals.

use std::collections::BTreeMap;
use std::path::Path;

use super::{CampaignTier, LoadedCompetitor, MicroError, canonical_competitor_name};
use crate::competitor::{CompetitorTier, discover_competitors};
use crate::publication_inputs::{
    GitInspector, SystemGitInspector, competitor_config_digest_at_commit,
    compute_competitor_config_digest, normalize_git_rel_path,
};

pub(super) fn select(
    workspace_root: &Path,
    registry_dir: &Path,
    tier: CampaignTier,
    explicit: &[String],
    excluded: &[String],
) -> Result<Vec<LoadedCompetitor>, MicroError> {
    let all = discover_competitors(registry_dir, workspace_root)
        .map_err(|err| MicroError::InvalidArgument(format!("discovering competitors: {err}")))?;
    let alias_is_core = all.iter().any(|c| {
        c.manifest.name == "puppeteer-stagehand" && c.manifest.tier == CompetitorTier::Core
    });
    let mut normalized_excluded = Vec::with_capacity(excluded.len());
    for raw in excluded {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(MicroError::InvalidArgument(
                "exclude_competitors entry must not be empty or whitespace".to_owned(),
            ));
        }
        if !all
            .iter()
            .any(|c| trimmed.eq_ignore_ascii_case(&c.manifest.name))
        {
            let known = all
                .iter()
                .map(|c| c.manifest.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(MicroError::InvalidArgument(format!(
                "unknown competitor `{trimmed}` in exclude_competitors (discovered: {known})"
            )));
        }
        normalized_excluded.push(canonical_competitor_name(trimmed));
    }

    let is_excluded = |c: &LoadedCompetitor| {
        c.manifest.name == "puppeteer-stagehand"
            || normalized_excluded
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&c.manifest.name))
    };
    if !explicit.is_empty() {
        return Ok(all
            .into_iter()
            .filter(|c| {
                !is_excluded(c)
                    && explicit
                        .iter()
                        .any(|name| canonical_competitor_name(name) == c.manifest.name)
            })
            .collect());
    }
    Ok(all
        .into_iter()
        .filter(|c| {
            !is_excluded(c)
                && match tier {
                    CampaignTier::Core => {
                        c.manifest.tier == CompetitorTier::Core
                            || (alias_is_core && c.manifest.name == "puppeteer")
                    }
                    CampaignTier::Full => c.manifest.tier != CompetitorTier::Scaffold,
                }
        })
        .collect())
}

pub(super) fn capture(
    competitors: &[LoadedCompetitor],
    commit: Option<&str>,
) -> Result<BTreeMap<String, String>, MicroError> {
    let mut digests = BTreeMap::new();
    for comp in competitors {
        let name = &comp.manifest.name;
        let digest = compute_competitor_config_digest(&comp.dir)
            .map_err(|error| MicroError::InvalidArgument(format!("{name}: {error}")))?;
        if let Some(sha) = commit {
            verify_committed(comp, &digest, sha, &SystemGitInspector)?;
        }
        digests.insert(name.clone(), digest);
    }
    Ok(digests)
}

fn verify_committed(
    comp: &LoadedCompetitor,
    digest: &str,
    commit: &str,
    git: &dyn GitInspector,
) -> Result<(), MicroError> {
    let root = &comp.workspace_root;
    let name = comp.manifest.name.as_str();
    let dir = format!("goodfetch-bench/competitors/{name}");
    let differs = |input: &str| {
        MicroError::InvalidArgument(format!(
            "strict comparison requires {name} {input} from commit {commit}"
        ))
    };
    let expected = root
        .join(&dir)
        .canonicalize()
        .map_err(|_| differs("registry"))?;
    if comp.dir.canonicalize().map_err(|_| differs("registry"))? != expected {
        return Err(differs("registry"));
    }
    // The configuration digest deliberately survives a version-only update.
    // The program used in a strict run must also have the exact pin and lock.
    let verify = |relative: &str| -> Result<(), MicroError> {
        let source = git
            .file_at_commit(root, commit, relative)
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?
            .ok_or_else(|| differs(relative))?;
        let actual = std::fs::read(root.join(relative)).map_err(|_| differs(relative))?;
        if actual != source.as_bytes() {
            return Err(differs(relative));
        }
        Ok(())
    };
    verify(&format!("{dir}/competitor.toml"))?;
    let lockfile = &comp.manifest.lockfile;
    if lockfile != "stdlib" {
        let path = lockfile
            .strip_prefix("{workspace}/")
            .map_or_else(|| format!("{dir}/{lockfile}"), str::to_owned);
        verify(&normalize_git_rel_path(&path).map_err(|_| differs("lockfile"))?)?;
    }
    // The Node handler imports the workspace SDK from source. A clean
    // release executable alone cannot attest those files at dispatch time.
    if name == "foxhound"
        && comp.manifest.scenarios.contains_key("handled")
        && !SystemGitInspector::unchanged_inputs(
            root,
            commit,
            &[
                "pnpm-lock.yaml",
                "pnpm-workspace.yaml",
                "package.json",
                "sdks/typescript/foxhound/package.json",
                "sdks/typescript/foxhound/src",
                "sdks/typescript/collie-client/package.json",
                "sdks/typescript/collie-client/src",
            ],
        )
        .map_err(|error| MicroError::InvalidArgument(error.to_string()))?
    {
        return Err(differs("TypeScript SDK"));
    }
    let from_git = competitor_config_digest_at_commit(root, commit, name, git)
        .map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
    if digest != from_git {
        return Err(differs("configuration digest"));
    }
    Ok(())
}
