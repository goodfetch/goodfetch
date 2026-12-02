//! The earlier runs a plan reads, found among the records by ancestry (ADR
//! 0135): the nearest run on the head or one of its ancestors, whose green
//! results the plan may reuse.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result};

use super::plan::{GateRun, Head, Layer, unit};
use super::runs::{self, Key, RecordKey};
use super::steps::Step;
use crate::{git, output};

/// A nearer record of another host fingerprint that the planner passed over.
pub(super) struct OtherHost {
    pub(super) key: RecordKey,
    pub(super) host: String,
    pub(super) layers: Vec<Layer>,
}

/// The nearest run a plan reads, and the nearer records it passed over.
struct Nearest {
    record: Option<(RecordKey, GateRun)>,
    /// Each nearer record of another host fingerprint, by its record key, with
    /// its fingerprint and the layers that ran its results.
    other_hosts: Vec<OtherHost>,
}

/// The record of the nearest run on `head` or one of its ancestors, the
/// fewest commits away, among those of this `host`: every layer of every
/// worktree records into the one folder (ADR 0135's amendment of
/// 2026-11-22), and a result of another host fingerprint is never reused, so
/// a nearer record of another host would leave the plan nothing to reuse.
/// With no record of this host, the nearest record of any, whose plan then
/// says the host changed since it.
///
/// Records at the same commit distance are checked for a matching `host` first
/// so multiple `(head, host)` ledger slots on the same commit never falsely
/// mark a sibling host slot as passed over (`E3`, #4322).
fn nearest(root: &Path, records: &Path, head: &str, host: &str, key: &Key) -> Result<Nearest> {
    let mut other_hosts = Vec::new();
    let mut nearest_of_any: Option<(RecordKey, GateRun)> = None;
    let ancestors = recorded_ancestors(root, records, head)?;
    let mut idx = 0;
    while idx < ancestors.len() {
        let current_distance = ancestors[idx].0;
        let mut same_distance_others = Vec::new();
        while idx < ancestors.len() && ancestors[idx].0 == current_distance {
            let candidate = &ancestors[idx].1;
            idx += 1;
            let record = match runs::read_keyed(records, candidate, key) {
                Ok(record) => record,
                Err(error) => {
                    output::error(&format!(
                        "Gate: ignoring the record of {}: {error:#}",
                        candidate.stem()
                    ));
                    continue;
                }
            };
            if record.host == host {
                return Ok(Nearest {
                    record: Some((candidate.clone(), record)),
                    other_hosts,
                });
            }
            let mut layers: Vec<Layer> = Vec::new();
            for outcome in record.units.values() {
                if !layers.contains(&outcome.by) {
                    layers.push(outcome.by);
                }
            }
            same_distance_others.push(OtherHost {
                key: candidate.clone(),
                host: record.host.clone(),
                layers,
            });
            if nearest_of_any.is_none() {
                nearest_of_any = Some((candidate.clone(), record));
            }
        }
        other_hosts.extend(same_distance_others);
    }
    Ok(Nearest {
        record: nearest_of_any,
        other_hosts: Vec::new(),
    })
}

/// The earlier run a plan reads.
pub(super) struct Previous {
    pub(super) record: Option<GateRun>,
    pub(super) record_key: Option<RecordKey>,
    /// Why there is none, when there is none.
    pub(super) why_none: String,
    /// The nearer records passed over, of another host fingerprint, with
    /// their record keys, fingerprints, and layers.
    pub(super) other_hosts: Vec<OtherHost>,
}

/// The earlier run a plan on `head` reads, or why it reads none: none for a
/// `full` run, the `assumed` green run for a dry run that names one, else
/// the nearest recorded run on the head or an ancestor, this host's before a
/// nearer one of another host.
pub(super) fn previous(
    root: &Path,
    records: &Path,
    head: &str,
    gated: &Head<'_>,
    key: &Key,
    full: bool,
    assumed: Option<&str>,
) -> Result<Previous> {
    let none = |why: &str| Previous {
        record: None,
        record_key: None,
        why_none: why.to_owned(),
        other_hosts: Vec::new(),
    };
    if full {
        return Ok(none("a full run was asked for (GOODFETCH_GATE_FULL)"));
    }
    if let Some(assumed) = assumed {
        let assumed = git::commit(root, assumed)?;
        let assumed_key = RecordKey::for_host(&assumed, gated.host);
        return Ok(Previous {
            record: Some(super::assumed_green(root, &assumed, gated)?),
            record_key: Some(assumed_key),
            ..none("")
        });
    }
    let Nearest {
        record,
        other_hosts,
    } = nearest(root, records, head, gated.host, key)?;
    let (record_key, record) = match record {
        Some((rk, run)) => (Some(rk), Some(run)),
        None => (None, None),
    };
    Ok(Previous {
        why_none: if record.is_some() {
            String::new()
        } else {
            "no earlier gate run on this head or an ancestor".to_owned()
        },
        record,
        record_key,
        other_hosts,
    })
}

/// The hosted runs' records under `folder`, as `ci/hosted-records.sh` lays
/// them out, one folder a job's artifact, each `<head>.tsv` a run of its own:
/// those whose head is `tip` or one of its ancestors, the fewest commits from
/// it first. Each job records the units it ran beside those its plan carried,
/// so no record is merged with another.
pub(super) fn hosted(root: &Path, folder: &Path, tip: &str) -> Result<Vec<GateRun>> {
    let mut runs = Vec::new();
    for (head, path) in hosted_files(folder)? {
        let Some(distance) = distance(root, &head, tip)? else {
            continue;
        };
        runs.push((distance, hosted_run(&head, &path)?));
    }
    runs.sort_by_key(|(distance, _)| *distance);
    Ok(runs.into_iter().map(|(_, run)| run).collect())
}

/// Every hosted run's record under `folder`, whatever its head, for the
/// duplicate-run check.
pub(super) fn every_hosted(folder: &Path) -> Result<Vec<GateRun>> {
    hosted_files(folder)?
        .iter()
        .map(|(head, path)| hosted_run(head, path))
        .collect()
}

/// The hosted run on `head` its record at `path` holds.
fn hosted_run(head: &str, path: &Path) -> Result<GateRun> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    runs::parse_unsigned(head, &text).with_context(|| format!("reading {}", path.display()))
}

/// Each `<head>.tsv` under `folder` and its subfolders, with its head, in
/// order.
fn hosted_files(folder: &Path) -> Result<Vec<(String, std::path::PathBuf)>> {
    let mut files = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        if !folder.is_dir() {
            continue;
        }
        for entry in
            std::fs::read_dir(&folder).with_context(|| format!("reading {}", folder.display()))?
        {
            let path = entry
                .with_context(|| format!("reading {}", folder.display()))?
                .path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "hosts") {
                    folders.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "tsv")
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            {
                files.push((RecordKey::from_stem(stem).head, path));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// How many commits `tip` is from `candidate`, when `candidate` is `tip` or
/// one of its ancestors; none for any other commit, or one this clone lacks.
fn distance(root: &Path, candidate: &str, tip: &str) -> Result<Option<u64>> {
    let ancestor = git::succeeds(
        root,
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            candidate,
            tip,
        ],
    )?;
    if !ancestor {
        return Ok(None);
    }
    Ok(Some(
        git::line(
            root,
            &["rev-list", "--count", &format!("{candidate}..{tip}")],
        )?
        .parse()
        .context("reading git rev-list's count")?,
    ))
}

/// Every ledger slot whose head is `tip` or one of its ancestors, the fewest
/// commits from `tip` first.
fn recorded_ancestors(root: &Path, records: &Path, tip: &str) -> Result<Vec<(u64, RecordKey)>> {
    let mut ancestors = Vec::new();
    let mut distances: std::collections::BTreeMap<String, Option<u64>> =
        std::collections::BTreeMap::new();
    for candidate in runs::keys(records)? {
        let dist = if let Some(cached) = distances.get(&candidate.head) {
            *cached
        } else {
            let computed = distance(root, &candidate.head, tip)?;
            distances.insert(candidate.head.clone(), computed);
            computed
        };
        if let Some(d) = dist {
            ancestors.push((d, candidate));
        }
    }
    ancestors.sort();
    Ok(ancestors)
}
/// What `xtask perf` compares its head with: the head of the last full/T3 gate
/// whose `perf` step passed (so regressions merged through `quick` gates cannot
/// slip past), or the change's base and why (amended ADR 0071, #4161).
pub(super) enum PerfBase {
    /// The nearest recorded ancestor of `base` whose `perf` step passed, when
    /// newer `quick` merges landed on `base` since that checkpoint.
    LastGreenPerf(String),
    /// The change's base is the run's own head.
    RunOnTheBase,
    /// The change's base itself already has a green `perf` record.
    BaseAlreadyGreen,
    /// No recorded ancestor on `base`'s history has a green `perf` step.
    NoPerfRecorded,
}

impl PerfBase {
    /// The head that replaces the change's base for `xtask perf`, when walkback
    /// reaches an earlier checkpoint.
    pub(super) fn last_green_perf(&self) -> Option<&str> {
        match self {
            Self::LastGreenPerf(head) => Some(head),
            Self::RunOnTheBase | Self::BaseAlreadyGreen | Self::NoPerfRecorded => None,
        }
    }
}

/// Walks back from `base` through signed gate records in `records` to find the
/// nearest ancestor whose `perf` step passed (amended ADR 0071, #4161).
pub(super) fn perf_base(
    root: &Path,
    records: &Path,
    head: &str,
    base: &str,
    key: &Key,
) -> Result<PerfBase> {
    if head == base {
        return Ok(PerfBase::RunOnTheBase);
    }
    let Some((_, last_green_key)) = recorded_ancestors(root, records, base)?
        .into_iter()
        .find(|(_, candidate)| perf_passed(records, candidate, key))
    else {
        return Ok(PerfBase::NoPerfRecorded);
    };
    if last_green_key.head == base {
        return Ok(PerfBase::BaseAlreadyGreen);
    }
    Ok(PerfBase::LastGreenPerf(last_green_key.head))
}

fn perf_passed(records: &Path, id: &RecordKey, key: &Key) -> bool {
    let Ok(run) = runs::read_keyed(records, id, key) else {
        return false;
    };
    run.units
        .get(&unit(Step::Perf, None))
        .is_some_and(|outcome| outcome.status.is_pass())
}
