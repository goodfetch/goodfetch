//! A Run's folder (ADRs 0002 and 0031): the Run's own row as it begins and
//! as it ends, with the settings fixed for its life as it began (ADRs 0102
//! and 0120) and the digests of those it runs with past them, compared on
//! a resume, and the readers that open its state without a lock to compare
//! a start's inputs and fixed settings, read its report or read what it
//! recorded of itself. Its calls block: the registry runs them under its owner's
//! blocking policy.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::SystemTime;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::{
    Lifecycle, MAX_TAG_CHARACTERS, RunId, RunInstance, RunKind, RunReport, StartInput, Tags,
};
use goodfetch_protocol::settings::{SettingsLayer, WeakenedSetting};
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use super::FixedSettingChanged;
use crate::durable;
use crate::engine_context::CALLER;
use crate::mask::{Masks, Scope};
use crate::settings::{RunSettings, SavedFixed, fixed_keys};
use crate::sqlite_store::{Access, File};
use crate::stored_time::StoredTime;

/// The Run's own row, written once when it begins.
pub(super) struct RunRow {
    pub(super) run_id: RunId,
    pub(super) kind: RunKind,
    pub(super) needs: Product,
    pub(super) epoch: u64,
    pub(super) inputs: String,
    pub(super) started_at: SystemTime,
    pub(super) policy_version: Option<String>,
    pub(super) weakened: Vec<WeakenedSetting>,
    /// What binds it, as JSON.
    pub(super) binding: Option<String>,
    pub(super) clean_up_digest: Option<String>,
    pub(super) clean_up_published_at: Option<SystemTime>,
    /// The settings fixed for its life, as [`FixedSettings::kept`] writes
    /// them.
    pub(super) fixed_settings: String,
    /// The digests of the settings it runs with past those, as
    /// [`ChangeableSettings::kept`] writes them.
    pub(super) setting_digests: String,
    /// Immutable 128-bit per-Run-instance identifier drawn on start.
    pub(super) instance_id: [u8; 16],
}

impl RunRow {
    pub(super) fn insert(&self, connection: &Connection) -> rusqlite::Result<()> {
        let epoch = i64::try_from(self.epoch).unwrap_or(i64::MAX);
        connection
            .prepare_cached(
                "INSERT INTO run (run_id, kind, needs, caller, epoch, inputs, lifecycle, started_at, \
                 policy_version, weakened, binding, clean_up_digest, clean_up_published_at, \
                 fixed_settings, setting_digests, instance_id, live_epoch) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )?
            .execute(rusqlite::params![
                self.run_id.as_str(),
                self.kind.as_str(),
                text(&self.needs),
                CALLER,
                epoch,
                &self.inputs,
                Lifecycle::Running.as_str(),
                StoredTime(self.started_at),
                self.policy_version.as_deref(),
                serde_json::to_string(&self.weakened)
                    .expect("invariant: setting limits encode"),
                self.binding.as_deref(),
                self.clean_up_digest.as_deref(),
                self.clean_up_published_at.map(StoredTime),
                &self.fixed_settings,
                &self.setting_digests,
                self.instance_id.as_slice(),
                epoch,
            ])?;
        Ok(())
    }
}

/// Records `kept`, as [`ChangeableSettings::kept`] wrote it, as the
/// digests of the settings the Run runs with from a resume on (ADR 0102).
pub(super) fn record_setting_digests(connection: &Connection, kept: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE run SET setting_digests = ?1")?
        .execute([kept])?;
    Ok(())
}

/// Records `weakened` as what the Run's report lists as weakened, in place
/// of what its run file listed: a resume whose settings weaken more adds
/// to it (ADR 0016).
pub(super) fn record_weakened(
    connection: &Connection,
    weakened: &[WeakenedSetting],
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("UPDATE run SET weakened = ?1")?
        .execute([serde_json::to_string(weakened).expect("invariant: setting limits encode")])?;
    Ok(())
}

/// What a start compares of a Run found under its Run ID.
pub(super) struct Found {
    pub(super) kind: RunKind,
    pub(super) needs: Product,
    pub(super) caller: String,
    pub(super) inputs: String,
    pub(super) lifecycle: Lifecycle,
    /// The settings fixed for its life, as [`FixedSettings::kept`] wrote
    /// them.
    pub(super) fixed_settings: String,
}

pub(super) fn text<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value).expect("invariant: a value encodes") {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

pub(super) fn parsed<T: serde::de::DeserializeOwned>(text: &str) -> rusqlite::Result<T> {
    serde_json::from_value(Value::String(text.to_owned()))
        .or_else(|_| serde_json::from_str(text))
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// The inputs as canonical JSON: an object of each input by its name, in
/// the order of the names.
pub(super) fn canonical_inputs(inputs: &BTreeMap<StartInput, Value>) -> String {
    let object: Map<String, Value> = inputs
        .iter()
        .map(|(input, value)| (text(input), value.clone()))
        .collect();
    Value::Object(object).to_string()
}

/// `tags` with every value `masks` keeps masked replaced by its `%name%`
/// (spec #564), a tag the replacement lengthens past
/// [`MAX_TAG_CHARACTERS`] cut there, which leaves no value whole.
pub(super) fn masked_tags(masks: &Masks, tags: &Tags) -> Tags {
    let masked: Vec<Value> = tags
        .iter()
        .map(|tag| {
            let masked = masks.apply(tag.as_str(), Scope::Kept);
            Value::String(masked.chars().take(MAX_TAG_CHARACTERS).collect())
        })
        .collect();
    serde_json::from_value(Value::Array(masked))
        .expect("invariant: as many tags, none longer than a tag holds")
}

/// The object a JSON column of the run file holds, or an empty one when it
/// no longer reads as one: what no longer reads differs in nothing.
fn stored_object(text: &str) -> Map<String, Value> {
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

/// Each input whose value differs between two canonical inputs.
pub(super) fn input_differences(found: &str, given: &str) -> Vec<StartInput> {
    let (found, given) = (stored_object(found), stored_object(given));
    let mut names: Vec<&String> = found.keys().chain(given.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| found.get(*name) != given.get(*name))
        .filter_map(|name| parsed::<StartInput>(name).ok())
        .collect()
}

/// The settings fixed for a Run's life (ADRs 0102 and 0120) as a start or
/// a resume resolves them: each key the Run's Product honours, with its
/// value masked as the run file keeps it, its value as given, and the
/// layer that set it.
pub(super) struct FixedSettings(Vec<FixedSetting>);

struct FixedSetting {
    key: &'static str,
    kept: Value,
    given: Value,
    layer: SettingsLayer,
}

/// Which of a [`FixedSettings`]' keys a comparison reads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Compared {
    /// Every key: a start declares the whole Run again.
    Every,
    /// Only the keys a layer above the catalog default sets: a key a
    /// resume leaves out is no change, since the Run reads its own.
    Given,
}

impl FixedSettings {
    const MASKED: &str = "$masked";

    pub(super) fn of(settings: Option<&RunSettings>, masks: &Masks) -> Self {
        let Some(resolved) = settings.map(RunSettings::resolved) else {
            return Self(Vec::new());
        };
        Self(
            fixed_keys()
                .filter_map(|setting| {
                    let effective = resolved.effective(setting)?;
                    let mut kept = effective.value.clone();
                    masks.apply_value(&mut kept, Scope::Kept);
                    Some(FixedSetting {
                        key: setting.name,
                        kept,
                        given: effective.value.clone(),
                        layer: effective.layer,
                    })
                })
                .collect(),
        )
    }

    /// Keep each value for comparison and name the keys a Mask changed.
    /// A literal `%name%` and a Mask's replacement otherwise look identical.
    pub(super) fn kept(&self) -> String {
        let mut object = Map::new();
        let mut masked = Vec::new();
        for fixed in &self.0 {
            object.insert(fixed.key.to_owned(), fixed.kept.clone());
            if fixed.kept != fixed.given {
                masked.push(Value::String(fixed.key.to_owned()));
            }
        }
        if !masked.is_empty() {
            object.insert(Self::MASKED.to_owned(), Value::Array(masked));
        }
        Value::Object(object).to_string()
    }

    /// A malformed list or a name absent from the object makes it unreadable.
    pub(super) fn read(text: &str) -> Option<BTreeMap<String, SavedFixed>> {
        let mut object = serde_json::from_str::<Map<String, Value>>(text).ok()?;
        let mut fixed = BTreeMap::new();
        if let Some(masked) = object.remove(Self::MASKED) {
            for name in masked.as_array()? {
                let name = name.as_str()?;
                fixed.insert(name.to_owned(), SavedFixed::Masked(object.remove(name)?));
            }
        }
        for (name, value) in object {
            fixed.insert(name, SavedFixed::Value(value));
        }
        Some(fixed)
    }

    /// Whether every key `compared` reads keeps the value the Run `run_id`
    /// began with. Compare a literal as given even if a new Mask covers it.
    /// A saved replacement matches only another actual Mask replacement.
    ///
    /// # Errors
    ///
    /// The first key that differs, with the layer that set it.
    pub(super) fn unchanged(
        &self,
        run_id: &RunId,
        began: &BTreeMap<String, SavedFixed>,
        compared: Compared,
    ) -> Result<(), FixedSettingChanged> {
        match self
            .0
            .iter()
            .filter(|fixed| compared == Compared::Every || fixed.layer != SettingsLayer::Default)
            .find(|fixed| match began.get(fixed.key) {
                Some(SavedFixed::Value(value)) => *value != fixed.given,
                Some(SavedFixed::Masked(value)) => {
                    fixed.kept == fixed.given || *value != fixed.kept
                }
                None => false,
            }) {
            Some(fixed) => Err(FixedSettingChanged {
                run_id: run_id.clone(),
                key: fixed.key,
                layer: fixed.layer,
            }),
            None => Ok(()),
        }
    }
}

/// The settings a Run runs with that a resume may change, those not fixed
/// for its life (ADR 0102): each key its Product honours, with the digest
/// of its value, the layer that set it and the digest of its catalog
/// default. The run file keeps digests, never values: a value such as a
/// `session.source` endpoint may carry a credential that no Mask holds
/// (ADR 0067).
pub(super) struct ChangeableSettings(Vec<ChangeableSetting>);

struct ChangeableSetting {
    key: &'static str,
    digest: String,
    layer: SettingsLayer,
    default: String,
}

/// A setting a resume changed, as the Run trace records it: its key, the
/// layer that sets its value from the resume on, and the run epoch the
/// resume began, which tells one resume's lines from another's. No value:
/// the run file keeps none to compare it with, and a value may carry a
/// credential.
#[derive(Debug, serde::Serialize)]
pub(super) struct ChangedSetting {
    pub(super) key: &'static str,
    pub(super) layer: SettingsLayer,
    pub(super) epoch: u64,
}

/// The SHA-256 of `value`'s canonical JSON (RFC 8785), in lowercase
/// hexadecimal.
fn value_digest(value: &Value) -> String {
    let canonical =
        serde_json_canonicalizer::to_string(value).expect("invariant: a setting value encodes");
    data_encoding::HEXLOWER.encode(&Sha256::digest(canonical.as_bytes()))
}

impl ChangeableSettings {
    pub(super) fn of(settings: Option<&RunSettings>) -> Self {
        let Some(resolved) = settings.map(RunSettings::resolved) else {
            return Self(Vec::new());
        };
        Self(
            resolved
                .changeable()
                .map(|(key, effective, default)| ChangeableSetting {
                    key,
                    digest: value_digest(&effective.value),
                    layer: effective.layer,
                    default: value_digest(default),
                })
                .collect(),
        )
    }

    /// As the run file keeps them: an object of the digest of each key
    /// whose value is not its catalog default.
    pub(super) fn kept(&self) -> String {
        let object: Map<String, Value> = self
            .0
            .iter()
            .filter(|setting| setting.digest != setting.default)
            .map(|setting| {
                (
                    setting.key.to_owned(),
                    Value::String(setting.digest.clone()),
                )
            })
            .collect();
        Value::Object(object).to_string()
    }

    /// Each key whose value differs from the one the Run ran with, `ran`
    /// as [`kept`](Self::kept) wrote it, where a key it does not hold ran
    /// with its catalog default, as a resume that began run epoch `epoch`
    /// changed it. A `ran` that no longer reads holds no key, as an input
    /// that no longer reads is none.
    pub(super) fn changed(&self, ran: &str, epoch: u64) -> Vec<ChangedSetting> {
        let ran = stored_object(ran);
        self.0
            .iter()
            .filter(|setting| {
                let was = ran
                    .get(setting.key)
                    .and_then(Value::as_str)
                    .unwrap_or(&setting.default);
                was != setting.digest
            })
            .map(|setting| ChangedSetting {
                key: setting.key,
                layer: setting.layer,
                epoch,
            })
            .collect()
    }
}

/// Opens a Run's state read-only, as a reader that takes no lock.
pub(super) fn open_reader(file: &Path, vfs: Option<&str>) -> rusqlite::Result<Option<Connection>> {
    if vfs.is_none() && !file.exists() {
        return Ok(None);
    }
    File::new(file, vfs).connect_existing(Access::ReadOnly)
}

pub(super) fn read_found(file: &Path, vfs: Option<&str>) -> Result<Option<Found>, String> {
    let read = || -> rusqlite::Result<Option<Found>> {
        let Some(connection) = open_reader(file, vfs)? else {
            return Ok(None);
        };
        connection
            .prepare_cached(
                "SELECT kind, needs, caller, inputs, lifecycle, fixed_settings FROM run",
            )?
            .query_row([], |row| {
                Ok(Found {
                    kind: parsed(&row.get::<_, String>(0)?)?,
                    needs: parsed(&row.get::<_, String>(1)?)?,
                    caller: row.get(2)?,
                    inputs: row.get(3)?,
                    lifecycle: parsed(&row.get::<_, String>(4)?)?,
                    fixed_settings: row.get(5)?,
                })
            })
            .optional()
    };
    read().map_err(|error| error.to_string())
}

/// Outcome of a non-blocking read of an ended Run's stored report from its
/// run file.
pub(super) enum StoredReportRead {
    /// No run file or no `run` row exists.
    Missing,
    /// A `run` row exists, but `ended_at` is still `NULL`.
    NotEnded,
    /// The ended Run's stored report was read cleanly.
    Report(Box<RunReport>),
}

/// Reads an ended Run's stored report from `file` without waiting or taking
/// any writer lock.
pub(super) fn read_stored_report_now(
    file: &Path,
    vfs: Option<&str>,
) -> rusqlite::Result<StoredReportRead> {
    let Some(connection) = open_reader(file, vfs)? else {
        return Ok(StoredReportRead::Missing);
    };
    if let Some(report) = report(&connection)? {
        return Ok(StoredReportRead::Report(Box::new(report)));
    }
    let recorded: i64 = connection
        .prepare_cached("SELECT count(*) FROM run")?
        .query_row([], |row| row.get(0))?;
    if recorded > 0 {
        Ok(StoredReportRead::NotEnded)
    } else {
        Ok(StoredReportRead::Missing)
    }
}

pub(super) fn read_report(file: &Path, vfs: Option<&str>) -> rusqlite::Result<Option<RunReport>> {
    let Some(connection) = open_reader(file, vfs)? else {
        return Ok(None);
    };
    report(&connection)
}

/// The Run's report, once it ended: the one its end wrote.
fn report(connection: &Connection) -> rusqlite::Result<Option<RunReport>> {
    let report: Option<String> = connection
        .prepare_cached("SELECT report FROM run WHERE ended_at IS NOT NULL")?
        .query_row([], |row| row.get(0))
        .optional()?
        .flatten();
    report
        .map(|report| {
            serde_json::from_str(&report)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        })
        .transpose()
}

/// What a Run's state records of the Run, as a reader finds it.
pub(super) struct Recorded {
    pub(super) run_id: RunId,
    pub(super) kind: RunKind,
    pub(super) needs: Product,
    pub(super) tags: Tags,
    pub(super) lifecycle: Lifecycle,
    pub(super) started_at: SystemTime,
    pub(super) policy_version: Option<String>,
    pub(super) weakened: Vec<WeakenedSetting>,
    /// Its start's inputs, as canonical JSON.
    pub(super) inputs: String,
    /// Its report, once it ended.
    pub(super) report: Option<RunReport>,
    /// The program's own status line, once it set one.
    pub(super) progress_message: Option<String>,
    /// The digests of the settings it runs with past those fixed for its
    /// life, as [`ChangeableSettings::kept`] wrote them.
    pub(super) setting_digests: String,
    /// Immutable continuity identity of this Run instance, if recorded in its
    /// run file (`run.instance_id`).
    pub(super) run_instance: Option<RunInstance>,
}

/// What the Run's state at `file` records of the Run, or `None` when there
/// is no state there.
pub(super) fn read_recorded(file: &Path, vfs: Option<&str>) -> rusqlite::Result<Option<Recorded>> {
    let Some(connection) = open_reader(file, vfs)? else {
        return Ok(None);
    };
    let found = connection
        .prepare_cached(
            "SELECT run_id, kind, needs, lifecycle, started_at, policy_version, weakened, inputs, \
             progress_message, setting_digests, instance_id FROM run",
        )?
        .query_row([], |row| {
            Ok((
                parsed::<RunId>(&row.get::<_, String>(0)?)?,
                (
                    parsed::<RunKind>(&row.get::<_, String>(1)?)?,
                    parsed::<Product>(&row.get::<_, String>(2)?)?,
                    parsed::<Lifecycle>(&row.get::<_, String>(3)?)?,
                ),
                row.get::<_, StoredTime>(4)?.0,
                row.get::<_, Option<String>>(5)?,
                (row.get::<_, String>(6)?, row.get::<_, String>(7)?),
                (
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<Vec<u8>>>(10)?,
                ),
            ))
        })
        .optional()?;
    let Some((
        run_id,
        (kind, needs, lifecycle),
        started_at,
        policy_version,
        (weakened, inputs),
        (progress_message, setting_digests, instance_id),
    )) = found
    else {
        return Ok(None);
    };
    let run_instance = instance_id
        .as_deref()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .map(RunInstance::from_bytes);
    let mut statement = connection.prepare_cached("SELECT tag FROM tags ORDER BY position")?;
    let tags: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let decode =
        |error: serde_json::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
    Ok(Some(Recorded {
        run_id,
        kind,
        needs,
        tags: serde_json::from_value(Value::from(tags)).map_err(decode)?,
        lifecycle,
        started_at,
        policy_version,
        weakened: serde_json::from_str(&weakened).map_err(decode)?,
        inputs,
        report: report(&connection)?,
        progress_message,
        setting_digests,
        run_instance,
    }))
}

/// The machine's identity kept at `path`, or `drawn`, kept there first
/// when the file does not exist yet.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a file opened on no counted row yet; the Shared paths audit moves it onto its counted function"
)]
pub(super) fn machine_identity(path: &Path, drawn: &str) -> io::Result<String> {
    let read = |path: &Path| -> io::Result<String> {
        let mut text = String::new();
        std::fs::OpenOptions::new()
            .read(true)
            .open(path)?
            .read_to_string(&mut text)?;
        Ok(text.trim().to_owned())
    };
    match read(path) {
        Ok(machine) if !machine.is_empty() => return Ok(machine),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let folder = durable::parent_folder(path);
    durable::create_folder(folder)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(format!("{drawn}\n").as_bytes())?;
            file.sync_all()?;
            // A Run bound to this machine (ADR 0056) names it: its name
            // outlasts a power cut as the run file does.
            durable::sync_folder(folder)?;
            Ok(drawn.to_owned())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read(path),
        Err(error) => Err(error),
    }
}

/// Writes the Run's end, as `report` states it, into its own row, the
/// report itself with it, but for its `settings`: a value such as
/// `session.source` may hold a Secret, which never reaches a run file or a
/// Checkpoint (ADR 0067), so a report read back from run state goes without
/// them, as it goes without the stop's Checkpoint.
pub(super) fn write_end(connection: &Connection, report: &RunReport) -> rusqlite::Result<()> {
    let kept = RunReport {
        settings: None,
        ..report.clone()
    };
    connection
        .prepare_cached(
            "UPDATE run SET lifecycle = ?1, stop_reason = ?2, verdict = ?3, completeness = ?4, \
             ended_at = ?5, report = ?6",
        )?
        .execute((
            report.lifecycle.as_str(),
            report.stop_reason.as_ref().map(|reason| {
                serde_json::to_string(&reason).expect("invariant: a stop reason encodes")
            }),
            report.verdict.as_str(),
            report.completeness.as_str(),
            StoredTime(report.ended_at),
            serde_json::to_string(&kept).expect("invariant: a Run report encodes"),
        ))?;
    Ok(())
}
