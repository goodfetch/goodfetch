//! Match the exact adapter on disk with the version and configuration under
//! review. Take these readings outside all measured intervals.

use std::collections::BTreeMap;

use super::{LoadedCompetitor, MicroError};
use crate::publication_inputs::{
    GitInspector, SystemGitInspector, competitor_config_digest_at_commit,
    compute_competitor_config_digest, normalize_git_rel_path,
};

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
