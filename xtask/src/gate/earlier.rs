//! The earlier runs a plan reads, found among the records by ancestry (ADR
//! 0135): the nearest run on the head or one of its ancestors, whose green
//! results the plan may reuse.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result};

use super::plan::{GateRun, Head, Layer, LocalAncestor, Status, unit};
use super::runs::{self, Key, RecordKey};
use super::steps::Step;
use crate::{git, output};

/// A nearer record of another host fingerprint that the planner passed over.
pub(super) struct OtherHost {
    pub(super) key: RecordKey,
    pub(super) host: String,
    pub(super) layers: Vec<Layer>,
}

/// The ordered same-host ancestor chain a plan reads, and the nearer records
/// of other host fingerprints it passed over (`R3`, owner decision `P19`).
struct AncestorChain {
    chain: Vec<LocalAncestor>,
    nearest_key: Option<RecordKey>,
    /// Each nearer record of another host fingerprint passed over before the
    /// first same-host record, with its fingerprint and layers.
    other_hosts: Vec<OtherHost>,
}

/// Walks recorded ancestors of `head` from nearest to oldest, collecting an
/// ordered same-host-fingerprint chain (`R3`, owner decision `P19`):
/// - Logs and skips records belonging to other host fingerprints (recording
///   those nearer than the first same-host record in `other_hosts`);
/// - Logs and skips valid pre-HMAC unsigned legacy `<head>.tsv` records
///   (`host_tag: None`, strict 64-char lowercase hex `host` distinct from
///   `host` case-insensitively, unclosed pre-HMAC schema with only `pass`/`fail`
///   raw unit lines and no `content:`/`scoped:` fields, no trailing MACs,
///   7-column lines restricted to `stress:` with 40-char lowercase hex,
///   parseable by [`runs::parse_unsigned`]) without reusing them or blocking
///   older records;
/// - Stops immediately (fail closed) and appends a [`LocalAncestor::Unreadable`]
///   barrier upon encountering any unreadable, malformed, or invalidly signed
///   record belonging to this host's tag or a legacy single-head slot;
/// - With no same-host record and no unreadable barrier, returns the single
///   nearest record of any host so the plan reports that the host changed.
fn ancestor_chain(
    root: &Path,
    records: &Path,
    head: &str,
    host: &str,
    key: &Key,
) -> Result<AncestorChain> {
    let this_tag = runs::host_tag(host);
    let mut other_hosts = Vec::new();
    let mut nearest_of_any: Option<(RecordKey, GateRun)> = None;
    let mut chain: Vec<LocalAncestor> = Vec::new();
    let mut nearest_key: Option<RecordKey> = None;
    let ancestors = recorded_ancestors(root, records, head)?;
    let mut idx = 0;
    while idx < ancestors.len() {
        let current_distance = ancestors[idx].0;
        let mut same_distance_matches: Vec<(RecordKey, GateRun)> = Vec::new();
        let mut same_distance_others: Vec<OtherHost> = Vec::new();
        let mut same_distance_unreadable: Option<(RecordKey, String)> = None;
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
                    if is_unsigned_legacy_record(records, candidate, host) {
                        continue;
                    }
                    let could_be_this_host = candidate
                        .host_tag
                        .as_deref()
                        .is_none_or(|tag| tag == this_tag);
                    if could_be_this_host && same_distance_unreadable.is_none() {
                        same_distance_unreadable = Some((candidate.clone(), format!("{error:#}")));
                    }
                    continue;
                }
            };
            if record.host == host {
                same_distance_matches.push((candidate.clone(), record));
                continue;
            }
            same_distance_others.push(OtherHost {
                key: candidate.clone(),
                host: record.host.clone(),
                layers: other_host_layers(&record),
            });
            if nearest_of_any.is_none() {
                nearest_of_any = Some((candidate.clone(), record));
            }
        }
        if let Some((rk, why)) = same_distance_unreadable {
            if nearest_key.is_none() {
                nearest_key = Some(rk.clone());
            }
            chain.push(LocalAncestor::Unreadable { head: rk.head, why });
            return Ok(AncestorChain {
                chain,
                nearest_key,
                other_hosts,
            });
        }
        if !same_distance_matches.is_empty() {
            for (rk, record) in same_distance_matches {
                let closed = record.closed;
                if nearest_key.is_none() {
                    nearest_key = Some(rk);
                }
                chain.push(LocalAncestor::Record(record));
                if !closed {
                    // An unclosed same-host record stops the walk for every unit;
                    // no older record can ever be reached past it.
                    return Ok(AncestorChain {
                        chain,
                        nearest_key,
                        other_hosts,
                    });
                }
            }
        }
        if chain.is_empty() {
            other_hosts.extend(same_distance_others);
        }
    }
    if chain.is_empty()
        && let Some((rk, record)) = nearest_of_any
    {
        return Ok(AncestorChain {
            chain: vec![LocalAncestor::Record(record)],
            nearest_key: Some(rk),
            other_hosts: Vec::new(),
        });
    }
    Ok(AncestorChain {
        chain,
        nearest_key,
        other_hosts,
    })
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Returns whether `candidate` is a genuine pre-HMAC unsigned legacy
/// `<head>.tsv` record (`host_tag: None`) from another host fingerprint:
/// - readable UTF-8 and non-empty;
/// - every `host\t<val>` line carries a strict 64-char lowercase hex
///   fingerprint distinct from `host` (case-insensitively), and
///   `!parsed.host.eq_ignore_ascii_case(host)`;
/// - no line carries a trailing 64-hex MAC field (distinguishing `host\t<64-hex>`
///   fingerprints from signed 3/7/8-column lines);
/// - every raw unit line has column 2 strictly `"pass"` or `"fail"` (so an
///   overwritten `not-run`/`waived` line cannot bypass `parsed.units`);
/// - any 7-column unit line is strictly a `stress:` unit with a 40-char
///   lowercase hex commit SHA in column 7 (pre-HMAC `earned_on`), rejecting
///   non-stress 7-column lines and truncated/corrupted MACs;
/// - [`runs::parse_unsigned`] succeeds with `!parsed.closed`, every unit status
///   in `Pass | Fail`, and zero `content:` / `scoped:` metadata.
///
/// Signed records with bad, tampered, or truncated MACs, malformed files,
/// post-HMAC unsigned files, same-host unsigned files, and keyed
/// `<head>--<tag>.tsv` slots all return `false` so callers fail closed.
fn is_unsigned_legacy_record(records: &Path, candidate: &RecordKey, host: &str) -> bool {
    if candidate.host_tag.is_some() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(runs::file_for(records, candidate)) else {
        return false;
    };
    let mut has_lines = false;
    for line in text.lines().filter(|line| !line.is_empty()) {
        has_lines = true;
        if let Some(val) = line.strip_prefix("host\t") {
            if !is_lower_hex(val, 64) || val.eq_ignore_ascii_case(host) {
                return false;
            }
            continue;
        }
        let Some((rest, tail)) = line.rsplit_once('\t') else {
            return false;
        };
        let prefix_cols = rest.split('\t').count();
        if tail.len() == 64
            && tail.bytes().all(|byte| byte.is_ascii_hexdigit())
            && matches!(prefix_cols, 2 | 6 | 7)
        {
            return false;
        }
        if matches!(prefix_cols, 5 | 6) {
            let status = line.split('\t').nth(1).unwrap_or_default();
            if !matches!(status, "pass" | "fail") {
                return false;
            }
        }
        if prefix_cols == 6 && (!line.starts_with("stress:") || !is_lower_hex(tail, 40)) {
            return false;
        }
    }
    if !has_lines {
        return false;
    }
    let Ok(parsed) = runs::parse_unsigned(&candidate.head, &text) else {
        return false;
    };
    !parsed.host.eq_ignore_ascii_case(host)
        && !parsed.closed
        && parsed.units.values().all(|outcome| {
            matches!(outcome.status, Status::Pass | Status::Fail)
                && outcome.content_key.is_none()
                && outcome.scoped_from.is_none()
        })
}

/// Layers recorded by a run belonging to another host fingerprint, preferring
/// executed units over `not-run` rows when any executed unit is present.
fn other_host_layers(record: &GateRun) -> Vec<Layer> {
    let mut layers = Vec::new();
    for outcome in record.units.values() {
        if !outcome.status.is_not_run() && !layers.contains(&outcome.by) {
            layers.push(outcome.by);
        }
    }
    if layers.is_empty() {
        for outcome in record.units.values() {
            if !layers.contains(&outcome.by) {
                layers.push(outcome.by);
            }
        }
    }
    layers
}

/// The earlier runs a plan reads.
pub(super) struct Previous {
    pub(super) chain: Vec<LocalAncestor>,
    pub(super) nearest_key: Option<RecordKey>,
    /// Why there is none, when `chain` is empty.
    pub(super) why_none: String,
    /// The nearer records passed over, of another host fingerprint, with
    /// their record keys, fingerprints, and layers.
    pub(super) other_hosts: Vec<OtherHost>,
}

impl Previous {
    /// The nearest readable ancestor record, if the chain starts with one.
    pub(super) fn nearest_record(&self) -> Option<&GateRun> {
        match self.chain.first() {
            Some(LocalAncestor::Record(run)) => Some(run),
            _ => None,
        }
    }

    /// Valid closed same-host records in `chain` up to any unreadable or
    /// unclosed barrier, for computing `touched_by_origin`.
    pub(super) fn reachable_runs(&self) -> impl Iterator<Item = &GateRun> {
        self.chain.iter().map_while(|entry| match entry {
            LocalAncestor::Record(run) if run.closed => Some(run),
            _ => None,
        })
    }
}

/// The earlier runs a plan on `head` reads, or why it reads none: none for a
/// `full` run, the `assumed` green run for a dry run that names one, else
/// the ordered chain of same-host recorded runs on the head or its ancestors
/// (nearest first, stopping on any unreadable or unclosed record).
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
        chain: Vec::new(),
        nearest_key: None,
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
            chain: vec![LocalAncestor::Record(super::assumed_green(
                root, &assumed, gated,
            )?)],
            nearest_key: Some(assumed_key),
            ..none("")
        });
    }
    let AncestorChain {
        chain,
        nearest_key,
        other_hosts,
    } = ancestor_chain(root, records, head, gated.host, key)?;
    Ok(Previous {
        why_none: if chain.is_empty() {
            "no earlier gate run on this head or an ancestor".to_owned()
        } else {
            String::new()
        },
        chain,
        nearest_key,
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
