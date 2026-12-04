//! The gate's records, which every worktree of the repository shares in
//! `goodfetch-gate-runs/` of its common directory (`ci/gate-records.sh`;
//! ADR 0135's amendment of 2026-11-22) and which are never committed:
//! `<head>.tsv`, each unit's result for the run on that head; `<head>.plan`,
//! the plan that run follows; and `<head>.earned`, the clean passes of the
//! members its stress run has short of their counts.
//! A record is a `base\t<commit>` line and a `host\t<fingerprint>` line,
//! then one `<unit>\t<pass|fail|waived>\t<origin commit>\t<origin tree>\t<unix time>\t<layer>`
//! line per result, the layer being the one that ran it ([`Layer`]), with
//! `\t<commit>` after it for a stress result that counted passes from an
//! earlier head; the last line for a unit wins, so a run appends each step's
//! result as it ends.
//! An earned file is one `<member>\t<origin commit>\t<unix time>\t<passes>\t<test>`
//! line per test. For a plan or a selection, one that is missing or cannot be
//! read earns nothing; `gate record`, which must mark what the selection
//! counted, fails instead.
//!
//! Every local record line ends in `\t<mac>`, the HMAC-SHA256 of the run's
//! head and the line under the host's gate key, a file kept outside every
//! worktree ([`Key`]): a line the key did not sign for that head, which a
//! test, a tool or a hand wrote, edited or copied from another run's record,
//! makes the whole record unreadable, so nothing of it is reused (ADR 0135).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};

use super::host::FingerprintInput;
use super::plan::{EarnedPasses, GateRun, Layer, Outcome, Status};

/// Prefix used when serializing a content key into the optional 7th field of
/// `<head>.tsv` records for `Step::DocsSiteAxe`.
const CONTENT_KEY_PREFIX: &str = "content:";
pub(crate) use crate::gate_key::{Key, signed_line};
use crate::output;

const PASS: &str = "pass";
const FAIL: &str = "fail";
const WAIVED: &str = "waived";
const NOT_RUN: &str = "not-run";
const CLOSED_KEY: &str = "closed";
const CLOSED_VALUE: &str = "complete";
/// Prefix for the HMAC-signed 7th TSV field recording the signed ancestor
/// commit backing a scoped `cross-compile` or `lint` pass (`SC1`, #4364).
pub(crate) const SCOPED_PREFIX: &str = "scoped:";

/// Identity of one local gate ledger slot (`E3`, #4322): keyed by `(head,
/// host_tag)` (`<head>--<host_tag>.{tsv,plan,earned}`) for newly written
/// records, or legacy `<head>.{tsv,plan,earned}` (`host_tag: None`) for
/// pre-existing single-head records.
///
/// Ordering sorts keyed slots (`host_tag: Some(_)`) ahead of legacy slots
/// (`host_tag: None`) for the same `head` so `earlier::nearest` agrees with
/// `read_for_host_or_legacy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordKey {
    pub(crate) head: String,
    pub(crate) host_tag: Option<String>,
}

impl Ord for RecordKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.head
            .cmp(&other.head)
            .then_with(|| other.host_tag.is_some().cmp(&self.host_tag.is_some()))
            .then_with(|| self.host_tag.cmp(&other.host_tag))
    }
}

impl PartialOrd for RecordKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl RecordKey {
    /// Returns the keyed ledger slot for `(head, host)`.
    pub(crate) fn for_host(head: &str, host: &str) -> Self {
        Self {
            head: head.to_owned(),
            host_tag: Some(host_tag(host)),
        }
    }

    /// Returns the legacy single-head ledger slot `<head>`.
    pub(crate) fn legacy(head: &str) -> Self {
        Self {
            head: head.to_owned(),
            host_tag: None,
        }
    }

    /// Parses a `.tsv` / `.plan` / `.earned` filename stem into a `RecordKey`.
    pub(crate) fn from_stem(stem: &str) -> Self {
        if let Some((head, tag)) = stem.split_once("--")
            && !head.is_empty()
            && is_valid_host_tag(tag)
        {
            return Self {
                head: head.to_owned(),
                host_tag: Some(tag.to_owned()),
            };
        }
        Self::legacy(stem)
    }

    /// Filename stem without extension (`<head>--<host_tag>` or legacy `<head>`).
    pub(crate) fn stem(&self) -> String {
        match &self.host_tag {
            Some(tag) => format!("{}--{tag}", self.head),
            None => self.head.clone(),
        }
    }

    /// HMAC signing context binding every line to this record slot's identity.
    pub(crate) fn signing_context(&self) -> String {
        self.stem()
    }
}

/// Validates that `tag` is a 16-character lowercase hex host tag matching
/// [`host_tag`], preventing path traversal through `.active` or `--host-tag`.
pub(crate) fn is_valid_host_tag(tag: &str) -> bool {
    tag.len() == 16
        && tag
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compact 16-char lowercase hex tag derived from a host fingerprint.
pub(crate) fn host_tag(host: &str) -> String {
    if host.len() >= 16 && host.bytes().all(|b| b.is_ascii_hexdigit()) {
        host[..16].to_ascii_lowercase()
    } else {
        let digest = format!("{:x}", Sha256::digest(host.as_bytes()));
        digest[..16].to_owned()
    }
}

fn is_mac_field(field: &str) -> bool {
    field.len() == 64 && field.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_payload_line(
    line: &str,
    base: &mut Option<String>,
    host: &mut Option<String>,
    closed: &mut bool,
    units: &mut BTreeMap<String, Outcome>,
) -> Result<()> {
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.as_slice() {
        ["base", commit] => *base = Some((*commit).to_owned()),
        ["host", fingerprint] => *host = Some((*fingerprint).to_owned()),
        [CLOSED_KEY, CLOSED_VALUE] => *closed = true,
        [CLOSED_KEY, other] => {
            bail!("the closed marker must be `{CLOSED_KEY}\\t{CLOSED_VALUE}`, not {other:?}")
        }
        [unit, status, origin, tree, at, by, extra @ ..] if extra.len() <= 1 => {
            let status = match *status {
                PASS => Status::Pass,
                FAIL => Status::Fail,
                WAIVED => Status::Waived,
                NOT_RUN => Status::NotRun,
                other => {
                    bail!("the status of {unit} is pass, fail, waived, or not-run, not {other}")
                }
            };
            let by = Layer::from_name(by)
                .with_context(|| format!("{unit} names no layer the gate knows: {by:?}"))?;
            let (earned_on, content_key, scoped_from) = match extra.first().copied() {
                Some(field) if let Some(key) = field.strip_prefix(CONTENT_KEY_PREFIX) => {
                    (None, Some(key.to_owned()), None)
                }
                Some(field) if let Some(ancestor) = field.strip_prefix(SCOPED_PREFIX) => {
                    (None, None, Some(ancestor.to_owned()))
                }
                Some(commit) => (Some(commit.to_owned()), None, None),
                None => (None, None, None),
            };
            units.insert(
                (*unit).to_owned(),
                Outcome {
                    status,
                    origin: (*origin).to_owned(),
                    tree: (*tree).to_owned(),
                    at: at
                        .parse()
                        .with_context(|| format!("the time of {unit} is {at:?}"))?,
                    by,
                    earned_on,
                    content_key,
                    scoped_from,
                },
            );
        }
        _ => bail!(
            "a record line is `<unit>\\t<status>\\t<origin>\\t<tree>\\t<time>\\t<layer>`, not {line:?}"
        ),
    }
    Ok(())
}

/// Parses a local record, requiring every non-empty line to carry a valid
/// HMAC-SHA256 signature under `key` for `id.signing_context()`.
pub(crate) fn parse_keyed(id: &RecordKey, text: &str, key: &Key) -> Result<GateRun> {
    let context = id.signing_context();
    let mut base = None;
    let mut host = None;
    let mut closed = false;
    let mut units = BTreeMap::new();
    for (number, signed) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
    {
        let line = match signed.rsplit_once('\t') {
            Some((line, mac)) if key.signed(&context, line, mac) => line,
            _ => bail!(
                "line {} of the record of {} is not signed by this host's gate key",
                number + 1,
                id.stem()
            ),
        };
        parse_payload_line(line, &mut base, &mut host, &mut closed, &mut units)?;
    }
    let base = base.context("a record names its base on a `base` line")?;
    let host = host.context("a record names its host on a `host` line")?;
    if let Some(tag) = &id.host_tag {
        ensure!(
            host_tag(&host) == *tag,
            "the record {} names host {host} whose tag {} does not match slot tag {tag}",
            id.stem(),
            host_tag(&host)
        );
    }
    Ok(GateRun {
        head: id.head.clone(),
        base,
        host,
        units,
        earned: BTreeMap::new(),
        closed,
    })
}

/// Parses a legacy single-head local record signed under `head`.
#[cfg(test)]
pub(crate) fn parse(head: &str, text: &str, key: &Key) -> Result<GateRun> {
    parse_keyed(&RecordKey::legacy(head), text, key)
}

/// Parses a hosted run's record produced on another host (GitHub Actions),
/// stripping a trailing MAC field if the hosted runner signed its own copy.
pub(crate) fn parse_unsigned(head: &str, text: &str) -> Result<GateRun> {
    let mut base = None;
    let mut host = None;
    let mut closed = false;
    let mut units = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let stripped = match line.rsplit_once('\t') {
            Some((rest, tail)) if is_mac_field(tail) => {
                let count = rest.split('\t').count();
                if matches!(count, 2 | 6 | 7) {
                    rest
                } else {
                    line
                }
            }
            _ => line,
        };
        parse_payload_line(stripped, &mut base, &mut host, &mut closed, &mut units)?;
    }
    Ok(GateRun {
        head: head.to_owned(),
        base: base.context("a record names its base on a `base` line")?,
        host: host.context("a record names its host on a `host` line")?,
        units,
        earned: BTreeMap::new(),
        closed,
    })
}

pub(crate) fn render_keyed(id: &RecordKey, record: &GateRun, key: &Key) -> String {
    let context = id.signing_context();
    let mut text = signed_line(&context, &format!("base\t{}", record.base), key);
    text.push_str(&signed_line(
        &context,
        &format!("host\t{}", record.host),
        key,
    ));
    for (unit, outcome) in &record.units {
        text.push_str(&line_keyed(id, unit, outcome, key));
    }
    if record.closed {
        text.push_str(&closed_line_keyed(id, key));
    }
    text
}

/// The HMAC-SHA256-authenticated run-closed marker line for `id` (`R3`, `P19`).
pub(crate) fn closed_line_keyed(id: &RecordKey, key: &Key) -> String {
    signed_line(
        &id.signing_context(),
        &format!("{CLOSED_KEY}\t{CLOSED_VALUE}"),
        key,
    )
}

#[cfg(test)]
pub(crate) fn render(record: &GateRun, key: &Key) -> String {
    render_keyed(&RecordKey::legacy(&record.head), record, key)
}

/// One unit's signed line in the record of `id`.
pub(crate) fn line_keyed(id: &RecordKey, unit: &str, outcome: &Outcome, key: &Key) -> String {
    let mut text = String::new();
    let status = outcome.status.as_str();
    let _ = write!(
        text,
        "{unit}\t{status}\t{}\t{}\t{}\t{}",
        outcome.origin,
        outcome.tree,
        outcome.at,
        outcome.by.name()
    );
    if let Some(earned_on) = &outcome.earned_on {
        let _ = write!(text, "\t{earned_on}");
    } else if let Some(content_key) = &outcome.content_key {
        let _ = write!(text, "\t{CONTENT_KEY_PREFIX}{content_key}");
    } else if let Some(ancestor) = &outcome.scoped_from {
        let _ = write!(text, "\t{SCOPED_PREFIX}{ancestor}");
    }
    signed_line(&id.signing_context(), &text, key)
}

/// The earned passes an earned file's text holds; a line that cannot be read,
/// or a member's lines that disagree on where its passes began, is an error.
pub(crate) fn parse_earned(text: &str) -> Result<BTreeMap<String, EarnedPasses>> {
    let mut earned: BTreeMap<String, EarnedPasses> = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [member, origin, at, passes, id] = fields.as_slice() else {
            bail!(
                "an earned line is `<member>\\t<origin>\\t<time>\\t<passes>\\t<test>`, not {line:?}"
            );
        };
        let at = at
            .parse()
            .with_context(|| format!("the time of {member} is {at:?}"))?;
        let passes = passes
            .parse()
            .with_context(|| format!("the passes of {id} are {passes:?}"))?;
        let held = earned
            .entry((*member).to_owned())
            .or_insert_with(|| EarnedPasses {
                origin: (*origin).to_owned(),
                at,
                passes: BTreeMap::new(),
            });
        ensure!(
            held.origin == *origin && held.at == at,
            "the lines of {member} name two heads or times"
        );
        held.passes.insert((*id).to_owned(), passes);
    }
    Ok(earned)
}

pub(crate) fn render_earned(earned: &BTreeMap<String, EarnedPasses>) -> String {
    let mut text = String::new();
    for (member, held) in earned {
        for (test, passes) in &held.passes {
            let _ = writeln!(
                text,
                "{member}\t{}\t{}\t{passes}\t{test}",
                held.origin, held.at
            );
        }
    }
    text
}

/// What each member of `clean` keeps after a red stress run on `head` that
/// began at `started`: the passes it had in `earned` and those the run gave
/// it, begun where and when its earliest run did. No other member keeps any:
/// one that went red, one that has its counts, and every one when the files do
/// not account for the failure.
pub(crate) fn add_earned(
    earned: &BTreeMap<String, EarnedPasses>,
    clean: BTreeMap<String, BTreeMap<String, u32>>,
    head: &str,
    started: u64,
) -> BTreeMap<String, EarnedPasses> {
    clean
        .into_iter()
        .filter_map(|(member, passes)| {
            let mut kept = earned
                .get(&member)
                .cloned()
                .unwrap_or_else(|| EarnedPasses {
                    origin: head.to_owned(),
                    at: started,
                    passes: BTreeMap::new(),
                });
            for (test, count) in passes {
                *kept.passes.entry(test).or_default() += count;
            }
            kept.passes.retain(|_, count| *count > 0);
            (!kept.passes.is_empty()).then_some((member, kept))
        })
        .collect()
}

/// The earned file of the run slot `id`.
pub(crate) fn earned_file_for(folder: &Path, id: &RecordKey) -> PathBuf {
    folder.join(format!("{}.earned", id.stem()))
}

/// The earned passes in `file`: none when it is missing, and an error when it
/// cannot be read.
pub(crate) fn read_earned_strictly(file: &Path) -> Result<BTreeMap<String, EarnedPasses>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    parse_earned(&text).with_context(|| format!("reading {}", file.display()))
}

/// Each test's clean passes in the earned file `xtask gate plan` wrote, which
/// `xtask stress select` takes from their counts; none when it is missing or
/// cannot be read, and none of a member's past the age limit by now, since the
/// stress run reads the file later than the plan that kept them.
pub(crate) fn earned_passes(file: &Path) -> BTreeMap<String, u32> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(u64::MAX, |since_the_epoch| since_the_epoch.as_secs());
    read_earned(file)
        .into_values()
        .filter(|earned| !super::plan::past_max_age(now, earned.at))
        .flat_map(|earned| earned.passes)
        .collect()
}

/// The earned passes of the run on `head`, for its record. The selection counted
/// what the plan kept, the members `kept`, and a green result must carry that
/// mark for the backstop: a file that cannot be read or has lost one of them is
/// an error, never a green result without it.
pub(crate) fn earned_the_plan_kept_for(
    folder: &Path,
    id: &RecordKey,
    kept: &[String],
) -> Result<BTreeMap<String, EarnedPasses>> {
    let file = earned_file_for(folder, id);
    let earned = read_earned_strictly(&file)?;
    if let Some(lost) = kept.iter().find(|member| !earned.contains_key(*member)) {
        bail!(
            "the plan kept passes of {lost}, and {} no longer holds them",
            file.display()
        );
    }
    Ok(earned)
}

/// The earned passes in `file`: none when it is missing or cannot be read,
/// which costs a rerun of the passes and never counts one that did not run.
pub(crate) fn read_earned(file: &Path) -> BTreeMap<String, EarnedPasses> {
    read_earned_strictly(file).unwrap_or_else(|error| {
        output::error(&format!("Gate: no earned passes: {error:#}"));
        BTreeMap::new()
    })
}

/// Writes `earned` for the run slot `id`, and removes the file when there are
/// none.
pub(crate) fn write_earned_for(
    folder: &Path,
    id: &RecordKey,
    earned: &BTreeMap<String, EarnedPasses>,
) -> Result<()> {
    let file = earned_file_for(folder, id);
    if earned.is_empty() {
        return match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("removing {}", file.display()))
            }
            _ => Ok(()),
        };
    }
    std::fs::write(&file, render_earned(earned))
        .with_context(|| format!("writing {}", file.display()))
}

/// The record file of the run slot `id`.
pub(crate) fn file_for(folder: &Path, id: &RecordKey) -> PathBuf {
    folder.join(format!("{}.tsv", id.stem()))
}

/// The plan file of the run slot `id`.
pub(crate) fn plan_file_for(folder: &Path, id: &RecordKey) -> PathBuf {
    folder.join(format!("{}.plan", id.stem()))
}

/// Pointer file naming the most recently planned `host_tag` for `head`, used
/// by `gate record` and `gate verify` when invoked with `--head` alone without
/// overwriting earlier host fingerprints' records (`E3`, #4322).
pub(crate) fn active_file(folder: &Path, head: &str) -> PathBuf {
    folder.join(format!("{head}.active"))
}

/// Records `id`'s `host_tag` as the active ledger slot for `id.head`.
pub(crate) fn write_active(folder: &Path, id: &RecordKey) -> Result<()> {
    if let Some(tag) = &id.host_tag {
        let path = active_file(folder, &id.head);
        std::fs::write(&path, format!("{tag}\n"))
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// Resolves the [`RecordKey`] for `head`: uses an explicit validated
/// `--host-tag` when supplied, otherwise falls back to [`active_key`].
pub(crate) fn resolve_key(
    folder: &Path,
    head: &str,
    explicit_host_tag: Option<&str>,
) -> Result<RecordKey> {
    if let Some(tag) = explicit_host_tag {
        ensure!(
            is_valid_host_tag(tag),
            "invalid host tag {tag:?}: expected 16 lowercase hexadecimal characters"
        );
        return Ok(RecordKey {
            head: head.to_owned(),
            host_tag: Some(tag.to_owned()),
        });
    }
    Ok(active_key(folder, head))
}

/// Resolves the active [`RecordKey`] for `head` in `folder`: reads
/// `<head>.active` when present and valid (16 lowercase hex chars), falls back
/// to a legacy `<head>.tsv`/`.plan`, or a single `<head>--*.tsv`/`.plan` slot
/// if one exists.
pub(crate) fn active_key(folder: &Path, head: &str) -> RecordKey {
    if let Ok(text) = std::fs::read_to_string(active_file(folder, head)) {
        let tag = text.trim();
        if is_valid_host_tag(tag) {
            return RecordKey {
                head: head.to_owned(),
                host_tag: Some(tag.to_owned()),
            };
        }
    }
    let legacy = RecordKey::legacy(head);
    if file_for(folder, &legacy).is_file() || plan_file_for(folder, &legacy).is_file() {
        return legacy;
    }
    if let Ok(all) = keys(folder) {
        let matching: Vec<RecordKey> = all.into_iter().filter(|k| k.head == head).collect();
        if matching.len() == 1 {
            return matching.into_iter().next().unwrap_or(legacy);
        }
    }
    legacy
}

/// Safe flat filename stem for a host fingerprint digest table under
/// `records/hosts/`.
fn host_file_key(fingerprint: &str) -> String {
    if !fingerprint.is_empty()
        && fingerprint.len() <= 64
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        fingerprint.to_owned()
    } else {
        format!("{:x}", Sha256::digest(fingerprint.as_bytes()))
    }
}

/// The persisted `(input_name, sha256_digest)` table for `fingerprint` (`M3`).
pub(crate) fn host_file(folder: &Path, fingerprint: &str) -> PathBuf {
    folder
        .join("hosts")
        .join(format!("{}.tsv", host_file_key(fingerprint)))
}

/// Persists the host fingerprint's `(input_name, sha256_digest)` table without
/// any raw environment values (`M3`, #4319).
pub(crate) fn write_host_inputs(
    folder: &Path,
    fingerprint: &str,
    inputs: &[FingerprintInput],
) -> Result<()> {
    let path = host_file(folder, fingerprint);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut text = String::new();
    for entry in inputs {
        let _ = writeln!(text, "{}\t{}", entry.name, entry.digest);
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// Reads the persisted `(input_name, sha256_digest)` table for `fingerprint`,
/// returning `None` for older records that lack a stored digest table.
pub(crate) fn read_host_inputs(folder: &Path, fingerprint: &str) -> Option<Vec<FingerprintInput>> {
    let text = std::fs::read_to_string(host_file(folder, fingerprint)).ok()?;
    let mut inputs = Vec::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (name, digest) = line.split_once('\t')?;
        if !is_mac_field(digest) {
            return None;
        }
        inputs.push(FingerprintInput {
            name: name.to_owned(),
            digest: digest.to_owned(),
        });
    }
    Some(inputs)
}

/// Every ledger record slot (`<head>--<host_tag>.tsv` and legacy `<head>.tsv`)
/// present directly in `folder`, sorted deterministically.
pub(crate) fn keys(folder: &Path) -> Result<Vec<RecordKey>> {
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in
        std::fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))?
    {
        let path = entry
            .with_context(|| format!("reading {}", folder.display()))?
            .path();
        if path.is_file()
            && path.extension().is_some_and(|extension| extension == "tsv")
            && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
        {
            let record_key = RecordKey::from_stem(stem);
            if record_key.head.len() == 40
                && record_key.head.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                result.push(record_key);
            }
        }
    }
    result.sort();
    Ok(result)
}

/// Returns true if `folder` holds any keyed or legacy `.tsv` record for `head`.
pub(crate) fn has_record_for_head(folder: &Path, head: &str) -> Result<bool> {
    Ok(keys(folder)?.iter().any(|k| k.head == head))
}

/// Reads the signed ledger record for `id` and its sibling earned passes.
pub(crate) fn read_keyed(folder: &Path, id: &RecordKey, key: &Key) -> Result<GateRun> {
    let path = file_for(folder, id);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut run =
        parse_keyed(id, &text, key).with_context(|| format!("reading {}", path.display()))?;
    run.earned = read_earned(&earned_file_for(folder, id));
    Ok(run)
}

/// Reads the signed ledger record for `(head, host)`, falling back to a legacy
/// single-head `<head>.tsv` record when no keyed slot exists for that host.
pub(crate) fn read_for_host_or_legacy(
    folder: &Path,
    head: &str,
    host: &str,
    key: &Key,
) -> Result<GateRun> {
    let keyed = RecordKey::for_host(head, host);
    if file_for(folder, &keyed).is_file() {
        return read_keyed(folder, &keyed, key);
    }
    let legacy = RecordKey::legacy(head);
    if file_for(folder, &legacy).is_file() {
        return read_keyed(folder, &legacy, key);
    }
    // Fall back to reading the keyed path so the error names the expected file.
    read_keyed(folder, &keyed, key)
}
