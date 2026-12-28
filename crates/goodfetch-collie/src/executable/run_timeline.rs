//! `run timeline <run> [--after N] [--limit N] [--kinds K]... [--step N [--out DIR]]`
//! (ADRs 0031, 0099 and 0116): reads paged Run trace Timeline steps via
//! `run.timeline`, and with `--step <1..> --out <folder>` fetches that step
//! (`after = step - 1`, `limit = 1`) and streams its `frame` and `dom_snapshot`
//! artifacts sequentially on the same Connection through `trace.step_artifact`,
//! writing each file atomically through [`Saving`].

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use data_encoding::BASE64;
use goodfetch_engine::run_files::{SaveError, Saving};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::checkpoint::{
    FILE_WRITE_FAILED, FileWriteFailedDetails, PATH_NOT_WRITABLE, PathNotWritableDetails, WriteSide,
};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::page::CHUNK;
use goodfetch_protocol::run_trace::{RUN_TIMELINE, TRACE_STEP_ARTIFACT};
use serde_json::{Map, Value, json};

use super::catalog_commands::{Call, OwnCall, OwnCommand};
use super::daemon::Machine;
use super::engine_choice::{self, CommandCall, Next};
use super::exit_codes;
use super::output::Human;

/// `run timeline`, adding `--step <1..>` and `--out <folder>` beside the
/// generated flags of `run.timeline`.
pub const COMMAND: OwnCommand = OwnCommand {
    operation: RUN_TIMELINE.name,
    replaces: &[],
    about: None,
    args,
    read: read_flags,
};

const STEP: &str = "step";
const OUT: &str = "out";

fn args(command: Command, _operation: &Operation) -> Command {
    command
        .arg(
            Arg::new(STEP)
                .long(STEP)
                .value_name("STEP")
                .value_parser(clap::value_parser!(u64).range(1..))
                .conflicts_with_all(["after", "limit", "kinds"])
                .help("Reads one Timeline step by 1-based step number"),
        )
        .arg(
            Arg::new(OUT)
                .long(OUT)
                .value_name("DIR")
                .requires(STEP)
                .value_parser(parse_out_dir)
                .help("Writes the step's frame and DOM snapshot artifacts into DIR"),
        )
}

#[derive(Clone, Debug)]
struct OutFolder {
    given: PathBuf,
    resolved: PathBuf,
}

fn parse_out_dir(raw: &str) -> Result<OutFolder, String> {
    if raw.is_empty() {
        return Err("`--out` requires a folder path".to_owned());
    }
    let resolved = std::path::absolute(raw)
        .map_err(|error| format!("`{raw}` is not a valid path: {error}"))?;
    Ok(OutFolder {
        given: PathBuf::from(raw),
        resolved,
    })
}

fn read_flags(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    let step = matches.get_one::<u64>(STEP).copied();
    if let Some(step) = step {
        params.insert("after".to_owned(), Value::from(step.saturating_sub(1)));
        params.insert("limit".to_owned(), Value::from(1_u64));
    }
    let out = matches.get_one::<OutFolder>(OUT).cloned();
    Box::new(TimelineCall { step, out })
}

struct TimelineCall {
    step: Option<u64>,
    out: Option<OutFolder>,
}

impl OwnCall for TimelineCall {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        run_timeline(call, &self, engine, dependencies, machine, human)
    }
}

struct ArtifactJob {
    handle_id: String,
    digest: String,
    display_path: PathBuf,
    resolved_path: PathBuf,
}

struct ActiveArtifact {
    saving: Saving,
    display_path: PathBuf,
}

struct ExtractionState {
    run_id: String,
    step: u64,
    out: OutFolder,
    timeline: Option<Value>,
    queue: VecDeque<ArtifactJob>,
    active: Option<ActiveArtifact>,
    written_files: Vec<String>,
    write_error: Option<(SaveError, PathBuf)>,
}

impl ExtractionState {
    fn queue_from_timeline(&mut self, answer: &Value) {
        let Some(steps) = answer["steps"].as_array() else {
            return;
        };
        let Some(entry) = steps
            .iter()
            .find(|item| item["step_id"].as_u64() == Some(self.step))
        else {
            return;
        };
        for slot in ["frame", "dom_snapshot"] {
            let Some(art) = entry.get(slot).and_then(Value::as_object) else {
                continue;
            };
            let (Some(handle_id), Some(digest)) = (
                art.get("handle_id").and_then(Value::as_str),
                art.get("digest").and_then(Value::as_str),
            ) else {
                continue;
            };
            let content_type = art
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let filename = artifact_filename(slot, content_type);
            self.queue.push_back(ArtifactJob {
                handle_id: handle_id.to_owned(),
                digest: digest.to_owned(),
                display_path: self.out.given.join(filename),
                resolved_path: self.out.resolved.join(filename),
            });
        }
    }

    fn start_next(&mut self) -> Option<Next> {
        if self.write_error.is_some() {
            return None;
        }
        let job = self.queue.pop_front()?;
        match Saving::create(&job.resolved_path) {
            Ok(saving) => {
                self.active = Some(ActiveArtifact {
                    saving,
                    display_path: job.display_path,
                });
                Some(Next {
                    method: TRACE_STEP_ARTIFACT.name,
                    params: json!({
                        "run_id": self.run_id,
                        "handle_id": job.handle_id,
                        "digest": job.digest,
                    }),
                    cancellable: TRACE_STEP_ARTIFACT.cancellable,
                    followed: true,
                })
            }
            Err(error) => {
                self.write_error = Some((error, job.display_path));
                self.queue.clear();
                None
            }
        }
    }

    fn finish_active(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        if self.write_error.is_some() {
            return;
        }
        match active.saving.finish() {
            Ok(()) => self
                .written_files
                .push(active.display_path.display().to_string()),
            Err(error) => {
                self.write_error = Some((error, active.display_path));
                self.queue.clear();
            }
        }
    }

    fn receive_chunk(&mut self, sent: &Value) {
        if self.write_error.is_some() {
            return;
        }
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let result = sent["data"]
            .as_str()
            .ok_or_else(|| SaveError::Source {
                reason: "invalid_chunk",
                os_code: None,
                message: "missing base64 `data` field in `$/chunk`".to_owned(),
            })
            .and_then(|b64| {
                BASE64
                    .decode(b64.as_bytes())
                    .map_err(|error| SaveError::Source {
                        reason: "invalid_chunk",
                        os_code: None,
                        message: format!("malformed base64 in `$/chunk`: {error}"),
                    })
            })
            .and_then(|bytes| active.saving.write(&bytes));
        if let Err(error) = result {
            let path = active.display_path.clone();
            self.active = None;
            self.write_error = Some((error, path));
            self.queue.clear();
        }
    }
}

fn artifact_filename(slot: &str, content_type: &str) -> &'static str {
    match slot {
        "frame" => match content_type {
            "image/jpeg" => "frame.jpg",
            "image/png" => "frame.png",
            "image/webp" => "frame.webp",
            _ => "frame.bin",
        },
        "dom_snapshot" => match content_type {
            "application/json" => "dom_snapshot.json",
            "text/html" => "dom_snapshot.html",
            _ => "dom_snapshot.bin",
        },
        _ => "artifact.bin",
    }
}

fn run_timeline(
    call: &Call,
    flags: &TimelineCall,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    human: &Human,
) -> ExitCode {
    let warn = |text: &str| human.warning(text);
    let reach = call.reach(machine, &warn);

    let Some(out) = flags.out.clone() else {
        let progress = human.progress("run timeline");
        let answer = engine_choice::call(
            engine,
            dependencies,
            call.product(),
            &reach,
            CommandCall::of(call.operation(), call.params_value()),
        );
        drop(progress);
        return match answer.into_result() {
            Ok(result) => {
                call.print(&result, human);
                ExitCode::from(exit_codes::SUCCESS)
            }
            Err(failure) => call.failed(failure, human),
        };
    };

    if let Err(error) = check_out_folder(&out.given) {
        return call.fail(artifact_save_error(error, &out.given), human);
    }

    let state = RefCell::new(ExtractionState {
        run_id: call.param_str("run_id").unwrap_or_default().to_owned(),
        step: flags.step.unwrap_or(1),
        out,
        timeline: None,
        queue: VecDeque::new(),
        active: None,
        written_files: Vec::new(),
        write_error: None,
    });

    let mut advance = |answer: &Value| -> Option<Next> {
        let mut s = state.borrow_mut();
        if s.timeline.is_none() {
            s.timeline = Some(answer.clone());
            s.queue_from_timeline(answer);
        } else {
            s.finish_active();
        }
        s.start_next()
    };

    let mut receive_chunk = |method: &str, sent: &Value| -> Option<u32> {
        if method != CHUNK {
            return Some(0);
        }
        state.borrow_mut().receive_chunk(sent);
        Some(1)
    };

    let command_call = CommandCall {
        method: call.operation().name,
        params: call.params_value(),
        cancellable: call.operation().cancellable,
        follower: Some(&mut receive_chunk),
        pager: Some(&mut advance),
        input: None,
        stopper: None,
    };

    let progress = human.progress("run timeline");
    let answer = engine_choice::call(engine, dependencies, call.product(), &reach, command_call);
    drop(progress);

    let mut finished = state.into_inner();
    match answer.into_result() {
        Err(failure) => call.failed(failure, human),
        Ok(last) => {
            if let Some((error, path)) = finished.write_error {
                return call.fail(artifact_save_error(error, &path), human);
            }
            let mut shown = finished.timeline.take().unwrap_or(last);
            if let Some(fields) = shown.as_object_mut() {
                fields.insert(
                    "written_files".to_owned(),
                    Value::Array(
                        finished
                            .written_files
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                );
            }
            call.print(&shown, human);
            ExitCode::from(exit_codes::SUCCESS)
        }
    }
}

/// Validates `--out <DIR>` as a target folder for extracted step artifacts
/// (ADR 0116): accepts standard folder paths including `.`, `./`, and
/// trailing separators (`/`) while refusing parent traversal (`..`), control
/// characters, and non-NFC paths.
fn check_out_folder(given: &Path) -> Result<(), SaveError> {
    let probe = match given.to_str() {
        Some(raw) if raw.len() > 1 => {
            let trimmed = raw.trim_end_matches(['/', '\\']);
            let base = if trimmed.is_empty() { "/" } else { trimmed };
            Path::new(base).join("frame.jpg")
        }
        _ => given.join("frame.jpg"),
    };
    Saving::check_path(&probe)
}

fn artifact_save_error(error: SaveError, target: &Path) -> ErrorObject {
    let shown = target.display().to_string();
    let (def, message, encoded) = match error {
        SaveError::Path {
            reason,
            os_code,
            message,
        } => (
            &PATH_NOT_WRITABLE,
            format!("Cannot write Timeline artifact `{shown}`: {message}."),
            serde_json::to_value(PathNotWritableDetails {
                reason: reason.to_owned(),
                os_code: os_code.map(str::to_owned),
                path: shown,
                fix: "Pass `--out` a writable folder path.".to_owned(),
            }),
        ),
        SaveError::ReplacedDurabilityUncertain {
            reason,
            os_code,
            message,
        } => (
            &FILE_WRITE_FAILED,
            format!("Timeline artifact replaced `{shown}`, but folder sync failed: {message}."),
            serde_json::to_value(FileWriteFailedDetails::after_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(shown),
                WriteSide::Program,
            )),
        ),
        SaveError::Storage {
            reason,
            os_code,
            message,
        }
        | SaveError::Source {
            reason,
            os_code,
            message,
        } => (
            &FILE_WRITE_FAILED,
            format!("Failed writing Timeline artifact `{shown}`: {message}."),
            serde_json::to_value(FileWriteFailedDetails::before_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(shown),
                WriteSide::Program,
            )),
        ),
        SaveError::Cancelled => (
            &FILE_WRITE_FAILED,
            format!("Writing Timeline artifact `{shown}` was cancelled."),
            serde_json::to_value(FileWriteFailedDetails::before_replacement(
                "other",
                None,
                Some(shown),
                WriteSide::Program,
            )),
        ),
    };
    let details = match encoded {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    ErrorObject {
        code: def.group.json_rpc_class(),
        message,
        data: ErrorData {
            code: def.name.to_owned(),
            retryable: def.retryable,
            details,
        },
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;
    use goodfetch_protocol::catalog::Product;
    use serde_json::json;

    use crate::executable::OwnCommands;
    use crate::executable::catalog_commands::{Call, Generated};

    use super::{artifact_filename, check_out_folder};

    fn parse_collie(args: &[&str]) -> Result<Call, clap::Error> {
        let generated = Generated::beside(
            Product::Collie,
            OwnCommands::COLLIE,
            &clap::Command::new("goodfetch"),
        );
        let cmd = generated.add_to(clap::Command::new("goodfetch"));
        let matches =
            cmd.try_get_matches_from(std::iter::once("goodfetch").chain(args.iter().copied()))?;
        Ok(generated
            .call(&matches)
            .expect("generated run timeline command"))
    }

    #[test]
    fn step_flag_sets_after_and_limit_one() {
        let call = parse_collie(&["run", "timeline", "r1", "--step", "3"]).unwrap();
        assert_eq!(
            call.params_value(),
            json!({ "run_id": "r1", "after": 2, "limit": 1 })
        );
    }

    #[test]
    fn step_zero_and_out_without_step_are_refused() {
        let zero = parse_collie(&["run", "timeline", "r1", "--step", "0"])
            .err()
            .unwrap();
        let no_step = parse_collie(&["run", "timeline", "r1", "--out", "/tmp/out"])
            .err()
            .unwrap();
        let conflict = parse_collie(&["run", "timeline", "r1", "--step", "2", "--after", "1"])
            .err()
            .unwrap();
        assert_eq!(zero.kind(), ErrorKind::ValueValidation);
        assert_eq!(no_step.kind(), ErrorKind::MissingRequiredArgument);
        assert_eq!(conflict.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn artifact_filenames_map_content_types() {
        assert_eq!(artifact_filename("frame", "image/jpeg"), "frame.jpg");
        assert_eq!(artifact_filename("frame", "image/png"), "frame.png");
        assert_eq!(
            artifact_filename("dom_snapshot", "application/json"),
            "dom_snapshot.json"
        );
    }

    #[test]
    fn out_folder_validation_accepts_dot_and_trailing_slashes_and_rejects_traversal() {
        use std::path::Path;

        for valid in [
            ".",
            "./",
            "artifacts",
            "artifacts/",
            "/tmp/out/",
            "/tmp/out//",
        ] {
            assert!(
                check_out_folder(Path::new(valid)).is_ok(),
                "expected `{valid}` to be accepted"
            );
        }
        for invalid in ["../escape", "artifacts/../escape", "artifacts/../escape/"] {
            assert!(
                check_out_folder(Path::new(invalid)).is_err(),
                "expected `{invalid}` to be refused"
            );
        }
    }
}
