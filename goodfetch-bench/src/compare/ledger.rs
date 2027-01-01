//! Keep the site and plan fixed when ordering another generation of trials.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::{CompareRequest, Layer3TrialRecord, MicroError};
use crate::session::format_utc_now;
use crate::trial_schema::{apply_interleaved_redo, parse_ndjson, serialize_ndjson};

impl CompareRequest {
    pub(super) fn ledger_path(&self) -> Option<&Path> {
        self.ndjson_out.as_deref().or(self.redo_ledger.as_deref())
    }

    pub(super) fn evidence_path(&self) -> Option<&Path> {
        self.ledger_path().or(self.json_out.as_deref())
    }

    pub(super) fn check_output_paths(&self) -> Result<(), MicroError> {
        let mut paths = BTreeMap::new();
        let mut register = |path: &Path, role| {
            let path = resolve_path(path)?;
            if let Some(other) = paths.insert(path.clone(), role)
                && other != role
            {
                return Err(MicroError::InvalidArgument(format!(
                    "conflicting output paths for {other} and {role} at `{}`",
                    path.display()
                )));
            }
            Ok(())
        };
        if let Some(report) = &self.json_out {
            register(report, "report")?;
        }
        // A redo may update the ledger in place or write a new archive, but
        // no report, plan or partial run may overwrite its input evidence.
        for ledger in [self.redo_ledger.as_deref(), self.ndjson_out.as_deref()]
            .into_iter()
            .flatten()
        {
            register(ledger, "ledger")?;
            register(&ledger.with_extension("claims.json"), "plan")?;
            register(&ledger.with_extension("profiles.json"), "selection")?;
        }
        if let Some(path) = self.evidence_path() {
            register(&path.with_extension("claims.json"), "plan")?;
            register(&path.with_extension("profiles.json"), "selection")?;
            register(&path.with_extension("partial.ndjson"), "partial ledger")?;
        }
        Ok(())
    }
}

fn resolve_path(path: &Path) -> Result<PathBuf, MicroError> {
    let absolute = std::path::absolute(path).map_err(|source| MicroError::Io {
        context: format!("resolving `{}`", path.display()),
        source,
    })?;
    // The destination may be new even if an existing parent is a symlink.
    for parent in absolute.ancestors() {
        if let Ok(existing) = parent.canonicalize()
            && let Ok(tail) = absolute.strip_prefix(parent)
        {
            return Ok(existing.join(tail));
        }
    }
    Ok(absolute)
}

pub(super) struct TrialOrder {
    invocation: String,
    originals: Vec<Layer3TrialRecord>,
    generation: u32,
    pub seed: u64,
}

/// Distinguish invocations even if two callers select the same experiment
/// seed and run in the same process during the same second.
fn invocation_id() -> String {
    thread_local! {
        static INVOCATION: Cell<u64> = const { Cell::new(0) };
    }
    let serial = INVOCATION.with(|next| next.replace(next.get().wrapping_add(1)));
    let nanos = crate::identity::unix_time_now()
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos}-{}-{:?}-{serial}",
        std::process::id(),
        std::thread::current().id()
    )
}

#[derive(Clone, Copy)]
pub(super) struct Attempt<'a> {
    pub invocation: &'a str,
    pub block: u32,
    pub id: &'a str,
}

#[cfg(test)]
impl<'a> Attempt<'a> {
    pub(super) fn fixture(block: u32, id: &'a str) -> Self {
        Self {
            invocation: "fixture",
            block,
            id,
        }
    }
}

impl TrialOrder {
    pub(super) fn attempt<'a>(&'a self, block: u32, id: &'a str) -> Attempt<'a> {
        Attempt {
            invocation: &self.invocation,
            block,
            id,
        }
    }

    pub(super) fn load(req: &CompareRequest) -> Result<Self, MicroError> {
        let Some(path) = req.redo_ledger.as_ref() else {
            return Ok(Self {
                invocation: invocation_id(),
                originals: Vec::new(),
                generation: 0,
                seed: req.seed,
            });
        };
        let raw = std::fs::read_to_string(path).map_err(|source| MicroError::Io {
            context: format!("reading redo ledger `{}`", path.display()),
            source,
        })?;
        let originals =
            parse_ndjson(&raw).map_err(|err| MicroError::InvalidArgument(err.to_string()))?;
        let generation = originals
            .iter()
            .filter(|r| r.is_active())
            .map(|r| r.redo_generation)
            .max()
            .and_then(|previous| previous.checked_add(1))
            .ok_or_else(|| {
                MicroError::InvalidArgument(
                    "redo needs an active ledger and an available generation".into(),
                )
            })?;
        // Each generation has a different deterministic random stream, even
        // when the original seed is u64::MAX. The site still uses req.seed.
        let seed = req.seed.wrapping_add(u64::from(generation));
        Ok(Self {
            invocation: invocation_id(),
            originals,
            generation,
            seed,
        })
    }

    pub(super) fn suffix(&self, label: &str) -> String {
        if self.generation == 0 {
            label.to_owned()
        } else {
            format!("{label}-redo{}", self.generation)
        }
    }

    pub(super) fn finish(
        self,
        req: &CompareRequest,
        records: Vec<Layer3TrialRecord>,
    ) -> Result<Vec<Layer3TrialRecord>, MicroError> {
        let merged = if self.generation == 0 {
            records
        } else {
            apply_interleaved_redo(
                &self.originals,
                &records,
                &format_utc_now(),
                self.seed,
                req.redo_reason,
            )
            .map_err(|err| MicroError::InvalidArgument(err.to_string()))?
        };
        if let Some(path) = req.ledger_path() {
            write_ledger(path, &merged)?;
        }
        Ok(merged)
    }
}

// Never truncate the previous generation on a failed or interrupted write.
pub(super) fn write_ledger(path: &Path, records: &[Layer3TrialRecord]) -> Result<(), MicroError> {
    let text = serialize_ndjson(records).map_err(|source| MicroError::Json {
        context: "serializing Layer 3 NDJSON ledger".to_owned(),
        source,
    })?;
    let error = |source| MicroError::Io {
        context: format!("writing `{}`", path.display()),
        source,
    };
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(folder).map_err(error)?;
    tmp.write_all(text.as_bytes()).map_err(error)?;
    tmp.as_file().sync_all().map_err(error)?;
    tmp.persist(path).map_err(|err| error(err.error))?;
    Ok(())
}
