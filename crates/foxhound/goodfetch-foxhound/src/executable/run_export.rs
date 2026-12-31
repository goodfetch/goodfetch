//! `run export <run> <dataset> --format <f> [--compression gzip|zstd] --out
//! <path|->` (ADRs 0103 and 0116; spec #611's CLI): it calls `run.export`
//! for the Dataset its second positional argument names, then, on the same
//! Connection, `export.stream` of the Export it answered, and writes the
//! bytes that arrive to `--out`'s path or, for `-`, to standard output. A
//! path is written whole or not at all, under ADR 0116's rule, whichever
//! engine runs the call: through a hidden temporary file beside it, renamed
//! over it once every byte arrived, so a refusal or a dropped Connection
//! leaves it as it was. A path that cannot be written exits `13`,
//! `path_not_writable`, and storage that fails `14`, `file_write_failed`
//! of side `program`. Once written, it prints the Export, as JSON under
//! `--json`; standard output holding the bytes, `--out -` takes no `--json`.
//! A standard output that takes no more bytes stops `export.stream` at
//! once: a pipe whose reader left ends the command quietly, and any other
//! failure exits `14`, `file_write_failed` with no path.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{Call, OwnCall, OwnCommand, parameter_help};
use goodfetch_collie::executable::engine_choice::{self, Answer, CommandCall, Next};
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::output::{self, Human};
use goodfetch_collie_client::Error as ClientError;
use goodfetch_collie_client::ErrorCode;
use goodfetch_collie_client::file_saving::FolderSaving;
use goodfetch_engine::run_files::{SaveError, Saving};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::{ErrorCodeDefinition, Operation};
use goodfetch_protocol::checkpoint::{
    FILE_WRITE_FAILED, FileWriteFailedDetails, PATH_NOT_WRITABLE, PathNotWritableDetails, WriteSide,
};
use goodfetch_protocol::cli;
use goodfetch_protocol::entries::operations_of;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::page::CHUNK;
use serde::Serialize;
use serde_json::{Map, Value, json};

/// `run export <run> <dataset> --out <path|->`, written by hand in place of
/// `run.export`'s generated command.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: OPERATION,
    replaces: REPLACES,
    about: None,
    args,
    read: read_flags,
};

/// `run export-static <run> --out <dir>`, written by hand in place of
/// `run.export_static`'s generated command.
pub(super) const STATIC_COMMAND: OwnCommand = OwnCommand {
    operation: STATIC_OPERATION,
    replaces: STATIC_REPLACES,
    about: None,
    args: static_args,
    read: read_static_flags,
};

/// The operation whose command this is.
const OPERATION: &str = "run.export";

/// The static-folder export operation.
const STATIC_OPERATION: &str = "run.export_static";

/// The params `run export`'s own flags give.
const REPLACES: &[&str] = &[DATASET];

/// The params `run export-static`'s own flags replace.
const STATIC_REPLACES: &[&str] = &["path"];

/// The operation that sends an Export's bytes.
const EXPORT_STREAM: &str = "export.stream";

/// The operation that streams a static Export's `GFSE` folder bundle.
const STATIC_EXPORT_SAVE_AS: &str = "static_export.save_as";

/// The param, and positional argument, that names the Dataset.
const DATASET: &str = "dataset";

/// The flag that says where the Export's file goes.
const OUT: &str = "out";

/// `command` with the Dataset as its second positional argument, after the
/// Run ID, and `--out`; `operation`'s params give the Dataset's help.
fn args(command: Command, operation: &Operation) -> Command {
    let help = parameter_help(operation, DATASET);
    command
        .arg(
            Arg::new(DATASET)
                .value_name("DATASET")
                .required(true)
                .help(help),
        )
        .arg(
            Arg::new(OUT)
                .long(OUT)
                .value_name("PATH|-")
                .required(true)
                .value_parser(out)
                .help("Writes the Export's file to PATH, whole or not at all, or its bytes to standard output for `-`"),
        )
}

/// Where the Export's file goes.
#[derive(Clone, Debug)]
enum Out {
    /// Standard output, `-`.
    Stdout,
    /// The path as given and its absolute resolution.
    Path { given: PathBuf, resolved: PathBuf },
}

/// Reads `--out`: `-`, or a path, made absolute against the working
/// folder.
fn out(text: &str) -> Result<Out, String> {
    if text == "-" {
        return Ok(Out::Stdout);
    }
    std::path::absolute(text)
        .map(|resolved| Out::Path {
            given: PathBuf::from(text),
            resolved,
        })
        .map_err(|error| format!("`{text}` is no path: {error}"))
}

/// Reads `run export`'s own flags from the parse `matches`, adding the
/// Dataset it names to `params`.
fn read_flags(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    Box::new(Flags::read(matches, params))
}

/// What `run export`'s own flags gave beside its params.
struct Flags {
    /// `--out`.
    out: Out,
}

impl OwnCall for Flags {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        run(call, &self, engine, dependencies, machine, human)
    }
}

impl Flags {
    /// Reads the parse `matches`, adding the Dataset it names to `params`.
    fn read(matches: &ArgMatches, params: &mut Map<String, Value>) -> Self {
        if let Some(dataset) = matches.get_one::<String>(DATASET) {
            params.insert(DATASET.to_owned(), Value::from(dataset.as_str()));
        }
        Self {
            out: matches.get_one::<Out>(OUT).cloned().unwrap_or(Out::Stdout),
        }
    }
}

/// Where the bytes that arrive go.
enum Destination {
    Stdout,
    File(Saving),
}

/// Runs `call`, the command `run export`, whose own flags gave `flags`, on
/// the engine its command line chooses, and answers its exit code.
fn run(
    call: &Call,
    flags: &Flags,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    human: &Human,
) -> ExitCode {
    let mut destination = match &flags.out {
        Out::Stdout if call.json() => {
            human.failure(
                "`--json` prints the Export on standard output, which `--out -` gives to its bytes: give `--out` a path",
                &[],
            );
            return ExitCode::from(cli::USAGE.code);
        }
        Out::Stdout => Destination::Stdout,
        Out::Path { given, resolved } => {
            match Saving::check_path(given).and_then(|()| Saving::create(resolved)) {
                Ok(saving) => Destination::File(saving),
                Err(error) => return call.fail(save_failed(error, given), human),
            }
        }
    };
    let stream = operations_of(call.product()).find(|operation| operation.name == EXPORT_STREAM);
    let mut export: Option<Value> = None;
    let mut next = |answer: &Value| -> Option<Next> {
        if export.is_some() {
            return None;
        }
        export = Some(answer.clone());
        Some(Next {
            method: stream.map_or(EXPORT_STREAM, |operation| operation.name),
            params: json!({ "export_id": answer["export_id"] }),
            cancellable: stream.is_some_and(|operation| operation.cancellable),
            followed: true,
        })
    };
    let mut failed: Option<SaveError> = None;
    // Whether stdout's reader left, a closed pipe, which ends the command
    // quietly once the call stopped.
    let mut reader_left = false;
    let mut write = |method: &str, sent: &Value| -> Option<u32> {
        if method != CHUNK {
            return Some(0);
        }
        write_export_chunk(sent, &mut destination, &mut failed, &mut reader_left)
    };
    let command_call = CommandCall {
        method: call.operation().name,
        params: call.params_value(),
        cancellable: call.operation().cancellable,
        follower: Some(&mut write),
        pager: Some(&mut next),
        input: None,
        stopper: None,
    };
    let progress = human.progress("run export");
    let warn = |text: &str| human.warning(text);
    let reach = call.reach(machine, &warn);
    let answer = engine_choice::call(engine, dependencies, call.product(), &reach, command_call);
    drop(progress);
    if !matches!(answer, Answer::Interrupted(_)) {
        if let Some(error) = failed.take() {
            return match &flags.out {
                Out::Stdout => call.fail(stdout_failed(error), human),
                Out::Path { given: path, .. } => {
                    drop(destination);
                    call.fail(save_failed(error, path), human)
                }
            };
        }
        if matches!(&flags.out, Out::Stdout) && reader_left {
            return ExitCode::from(exit_codes::SUCCESS);
        }
    }
    match answer.into_result() {
        Ok(_) => finished(
            call,
            &flags.out,
            (failed, destination),
            export.as_ref(),
            human,
        ),
        Err(failure) => call.failed(failure, human),
    }
}

fn write_export_chunk(
    sent: &Value,
    destination: &mut Destination,
    failed: &mut Option<SaveError>,
    reader_left: &mut bool,
) -> Option<u32> {
    let bytes = match decode_chunk(sent) {
        Ok(bytes) => bytes,
        Err(message) => {
            if failed.is_none() {
                *failed = Some(SaveError::of_storage(
                    &std::io::Error::new(std::io::ErrorKind::InvalidData, message),
                    "decode export chunk",
                ));
            }
            return None;
        }
    };
    match destination {
        // A stdout that takes no more stops the call at once.
        Destination::Stdout => match output::bytes(&bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                *reader_left = true;
                return None;
            }
            Err(error) => {
                *failed = Some(SaveError::of_storage(&error, "write standard output"));
                return None;
            }
        },
        Destination::File(saving) if failed.is_none() => {
            *failed = saving.write(&bytes).err();
        }
        // Once a write failed, the bytes left are read and dropped, so
        // the engine ends the call.
        Destination::File(_) => {}
    }
    Some(1)
}

/// The exit code of `call` once `export.stream` ended: for a path, the
/// file `destination` wrote finished, unless a write `failed`, and the Export
/// `export` printed.
fn finished(
    call: &Call,
    out: &Out,
    (failed, destination): (Option<SaveError>, Destination),
    export: Option<&Value>,
    human: &Human,
) -> ExitCode {
    if let Out::Path { given: path, .. } = out {
        let written = match (failed, destination) {
            (Some(error), _) => Err(error),
            (None, Destination::File(saving)) => saving.finish(),
            (None, Destination::Stdout) => Ok(()),
        };
        if let Err(error) = written {
            return call.fail(save_failed(error, path), human);
        }
        if let Some(export) = export {
            call.print(export, human);
        }
    }
    ExitCode::from(exit_codes::SUCCESS)
}

/// The failure of a write of the Export's bytes to standard output that
/// failed with `error` (ADR 0116): `file_write_failed` of side `program`,
/// which names no path.
fn stdout_failed(error: SaveError) -> ErrorObject {
    let (reason, os_code, message) = match error {
        SaveError::Path {
            reason,
            os_code,
            message,
        }
        | SaveError::Storage {
            reason,
            os_code,
            message,
        }
        | SaveError::Source {
            reason,
            os_code,
            message,
        }
        | SaveError::ReplacedDurabilityUncertain {
            reason,
            os_code,
            message,
        } => (reason, os_code, message),
        SaveError::Cancelled => ("other", None, "the write stopped".to_owned()),
    };
    failure(
        &FILE_WRITE_FAILED,
        format!(
            "The Export's bytes could not be written to standard output ({message}); what it holds is incomplete. Free space where it goes, then run the command again."
        ),
        &FileWriteFailedDetails::before_replacement(
            reason,
            os_code.map(str::to_owned),
            None,
            WriteSide::Program,
        ),
    )
}

/// The failure of a write of `path` that failed with `error` (ADR 0116):
/// `path_not_writable` for a reason the path causes, `file_write_failed`
/// of side `program` for the storage's.
fn save_failed(error: SaveError, path: &Path) -> ErrorObject {
    let shown = path.display().to_string();
    match error {
        SaveError::Path {
            reason,
            os_code,
            message,
        } => failure(
            &PATH_NOT_WRITABLE,
            format!("The path `{shown}` cannot be written ({message}); nothing was written there."),
            &PathNotWritableDetails {
                reason: reason.to_owned(),
                os_code: os_code.map(str::to_owned),
                path: shown,
                fix: "Give `--out` a path in a folder this user can write, whose parents are folders.".to_owned(),
            },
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
        } => failure(
            &FILE_WRITE_FAILED,
            format!(
                "The Export could not be written at `{shown}` ({message}); the path holds what it held before. Free space there, then run the command again."
            ),
            &FileWriteFailedDetails::before_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(shown),
                WriteSide::Program,
            ),
        ),
        SaveError::ReplacedDurabilityUncertain {
            reason,
            os_code,
            message,
        } => failure(
            &FILE_WRITE_FAILED,
            format!(
                "The Export replaced `{shown}`, but synchronizing its folder failed ({message}); survival of a power cut is not confirmed, and a later writer may have changed that path since. Inspect `{shown}` or run the command again."
            ),
            &FileWriteFailedDetails::after_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(shown),
                WriteSide::Program,
            ),
        ),
        SaveError::Cancelled => failure(
            &FILE_WRITE_FAILED,
            format!("The Export's write at `{shown}` stopped; the path holds what it held before."),
            &FileWriteFailedDetails::before_replacement(
                "other",
                None,
                Some(shown),
                WriteSide::Program,
            ),
        ),
    }
}

/// The failure of Error code `definition` with `message` and `details`.
fn failure(
    definition: &ErrorCodeDefinition,
    message: String,
    details: &impl Serialize,
) -> ErrorObject {
    let details = match serde_json::to_value(details) {
        Ok(Value::Object(details)) => details,
        _ => Map::new(),
    };
    ErrorObject {
        code: definition.group.json_rpc_class(),
        message,
        data: ErrorData {
            code: definition.name.to_owned(),
            retryable: definition.retryable,
            details,
        },
    }
}

/// Destination folder parsed from `run export-static --out <DIR>`.
#[derive(Clone, Debug)]
struct OutDir {
    given: PathBuf,
}

fn static_args(command: Command, _operation: &Operation) -> Command {
    command.arg(
        Arg::new(OUT)
            .long(OUT)
            .value_name("DIR")
            .required(true)
            .value_parser(out_dir)
            .help("Writes the sanitized offline static HTML folder to DIR, whole or not at all"),
    )
}

fn out_dir(text: &str) -> Result<OutDir, String> {
    if text.is_empty() {
        return Err("`--out` requires a folder path".to_owned());
    }
    std::path::absolute(text)
        .map(|_| OutDir {
            given: PathBuf::from(text),
        })
        .map_err(|error| format!("`{text}` is no path: {error}"))
}

fn read_static_flags(matches: &ArgMatches, _params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    let out = matches
        .get_one::<OutDir>(OUT)
        .cloned()
        .unwrap_or_else(|| OutDir {
            given: PathBuf::new(),
        });
    Box::new(StaticFlags { out })
}

struct StaticFlags {
    out: OutDir,
}

impl OwnCall for StaticFlags {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        run_static(call, &self, engine, dependencies, machine, human)
    }
}

fn run_static(
    call: &Call,
    flags: &StaticFlags,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    human: &Human,
) -> ExitCode {
    let mut saving = match FolderSaving::create(&flags.out.given, "run export-static") {
        Ok(saving) => saving,
        Err(error) => return call.fail(folder_save_failed(&error, &flags.out.given), human),
    };
    let save_op =
        operations_of(call.product()).find(|operation| operation.name == STATIC_EXPORT_SAVE_AS);
    let mut export: Option<Value> = None;
    let mut next = |answer: &Value| -> Option<Next> {
        if export.is_some() {
            return None;
        }
        export = Some(answer.clone());
        Some(Next {
            method: save_op.map_or(STATIC_EXPORT_SAVE_AS, |operation| operation.name),
            params: json!({ "export_id": answer["export_id"] }),
            cancellable: save_op.is_some_and(|operation| operation.cancellable),
            followed: true,
        })
    };
    let mut failed: Option<ClientError> = None;
    let mut write = |method: &str, sent: &Value| -> Option<u32> {
        if method != CHUNK {
            return Some(0);
        }
        let bytes = match decode_chunk(sent) {
            Ok(bytes) => bytes,
            Err(message) => {
                if failed.is_none() {
                    failed = Some(ClientError::engine_failed(message));
                }
                return None;
            }
        };
        if failed.is_none() {
            failed = saving.write(&bytes).err();
        }
        Some(1)
    };
    let command_call = CommandCall {
        method: call.operation().name,
        params: call.params_value(),
        cancellable: call.operation().cancellable,
        follower: Some(&mut write),
        pager: Some(&mut next),
        input: None,
        stopper: None,
    };
    let progress = human.progress("run export-static");
    let warn = |text: &str| human.warning(text);
    let reach = call.reach(machine, &warn);
    let answer = engine_choice::call(engine, dependencies, call.product(), &reach, command_call);
    drop(progress);
    if !matches!(answer, Answer::Interrupted(_))
        && let Some(error) = failed.take()
    {
        drop(saving);
        return call.fail(folder_save_failed(&error, &flags.out.given), human);
    }
    match answer.into_result() {
        Ok(_) => {
            let written = match failed {
                Some(error) => Err(error),
                None => saving.finish(),
            };
            if let Err(error) = written {
                return call.fail(folder_save_failed(&error, &flags.out.given), human);
            }
            if let Some(mut export) = export {
                if let Some(fields) = export.as_object_mut() {
                    fields.insert("written".to_owned(), Value::Bool(true));
                }
                call.print(&export, human);
            }
            ExitCode::from(exit_codes::SUCCESS)
        }
        Err(failure) => call.failed(failure, human),
    }
}

fn folder_save_failed(error: &ClientError, path: &Path) -> ErrorObject {
    let shown = path.display().to_string();
    if error.code() == ErrorCode::PATH_NOT_WRITABLE {
        let mut details = error
            .details::<PathNotWritableDetails>()
            .unwrap_or_else(|| PathNotWritableDetails {
                reason: "other".to_owned(),
                os_code: None,
                path: shown.clone(),
                fix: String::new(),
            });
        details.fix = goodfetch_protocol::saved_file::render_call_path_fix(
            goodfetch_protocol::saved_file::SaveTargetKind::Folder,
            "--out",
            &details.reason,
        );
        return failure(&PATH_NOT_WRITABLE, error.message().to_owned(), &details);
    }
    let details = error
        .details::<FileWriteFailedDetails>()
        .unwrap_or_else(|| {
            FileWriteFailedDetails::before_replacement(
                "other",
                None,
                Some(shown.clone()),
                WriteSide::Program,
            )
        });
    let advice = if details.replaced {
        format!("Inspect `{shown}` or run the command again.")
    } else {
        "Free space there, then run the command again.".to_owned()
    };
    failure(
        &FILE_WRITE_FAILED,
        format!("{} {advice}", error.message()),
        &details,
    )
}

fn decode_chunk(sent: &Value) -> Result<Vec<u8>, String> {
    let encoded = sent
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "Export chunk arrived without a Base64 `data` field.".to_owned())?;
    data_encoding::BASE64
        .decode(encoded.as_bytes())
        .map_err(|error| format!("Export chunk carried invalid Base64 data: {error}."))
}
