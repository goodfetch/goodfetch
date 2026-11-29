//! `sink deliver redeliver|recover|replay|backfill` (ADR 0026; spec #611,
//! ticket #1515): the hand-written subcommand surface of `sink.deliver`,
//! replacing the generated raw-JSON `--action` flag with the four ADR 0026
//! delivery forms:
//!
//! - `sink deliver redeliver --delivery <id> [--run <id>] [--sink <name>]`
//! - `sink deliver recover --since <date> --run <id> --sink <name>`
//! - `sink deliver replay --run <id> --sink <name>`
//! - `sink deliver backfill --run <id> --sink <name>`
//!
//! All four forms accept `--run-id` as an alias for `--run`, and inherit
//! `sink.deliver`'s `--settings`, `--set`, `--project`, `--json`, `--daemon`
//! and `--attached` flags before or after the subcommand.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{Call, OwnCall, OwnCommand};
use goodfetch_collie::executable::engine_choice::{self, CommandCall};
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::output::Human;
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::cli;
use goodfetch_protocol::foxhound::sink::SINK_DELIVER;
use serde_json::{Map, Value, json};

/// `sink deliver`, written by hand in place of `sink.deliver`'s generated
/// `--action` / `--run-id` / `--sink` flags.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: SINK_DELIVER.name,
    replaces: &["action", "run_id", "sink"],
    about: None,
    args,
    read: read_flags,
};

const SUB_REDELIVER: &str = "redeliver";
const SUB_RECOVER: &str = "recover";
const SUB_REPLAY: &str = "replay";
const SUB_BACKFILL: &str = "backfill";

const ARG_DELIVERY: &str = "delivery";
const ARG_SINCE: &str = "since";
const ARG_RUN: &str = "run";
const ARG_SINK: &str = "sink";

/// Builds the `--run` / `--run-id` flag.
fn run_arg(required: bool) -> Arg {
    Arg::new(ARG_RUN)
        .long(ARG_RUN)
        .visible_alias("run-id")
        .value_name("ID")
        .required(required)
        .help("The Run whose Records or dead letters to deliver")
}

/// Builds the `--sink` flag.
fn sink_arg(required: bool) -> Arg {
    Arg::new(ARG_SINK)
        .long(ARG_SINK)
        .value_name("NAME")
        .required(required)
        .help("The Sink's name, its key under `sinks`")
}

/// Attaches the four `sink deliver` subcommands to `command`.
fn args(command: Command, _operation: &Operation) -> Command {
    command
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new(SUB_REDELIVER)
                .about("Resends one delivery by its delivery ID (`<run>/<sink>/<dataset>/<number>`)")
                .arg(
                    Arg::new(ARG_DELIVERY)
                        .long(ARG_DELIVERY)
                        .value_name("ID")
                        .required(true)
                        .help("The delivery ID to redeliver (`<run_id>/<sink>/<dataset>/<number>`)"),
                )
                .arg(run_arg(false))
                .arg(sink_arg(false)),
        )
        .subcommand(
            Command::new(SUB_RECOVER)
                .about("Retries dead letters committed at or after an RFC 3339 UTC timestamp")
                .arg(
                    Arg::new(ARG_SINCE)
                        .long(ARG_SINCE)
                        .value_name("DATE")
                        .required(true)
                        .help("RFC 3339 UTC timestamp lower bound (inclusive), e.g. `2026-01-01T00:00:00Z`"),
                )
                .arg(run_arg(true))
                .arg(sink_arg(true)),
        )
        .subcommand(
            Command::new(SUB_REPLAY)
                .about("Delivers committed Records of a Run that were never delivered to the Sink")
                .arg(run_arg(true))
                .arg(sink_arg(true)),
        )
        .subcommand(
            Command::new(SUB_BACKFILL)
                .about("Delivers every committed Record of a past Run to any configured Sink")
                .arg(run_arg(true))
                .arg(sink_arg(true)),
        )
}

/// Parses `<run_id>/<sink>/<dataset>/<number>` into `(run_id, sink)`.
fn infer_run_and_sink(delivery_id: &str) -> Option<(&str, &str)> {
    let mut parts = delivery_id.splitn(4, '/');
    let run_id = parts.next().filter(|part| !part.is_empty())?;
    let sink = parts.next().filter(|part| !part.is_empty())?;
    let dataset = parts.next().filter(|part| !part.is_empty())?;
    let number = parts.next().filter(|part| !part.is_empty())?;
    let _ = (dataset, number);
    Some((run_id, sink))
}

/// Reads the chosen `sink deliver` subcommand into `params`.
fn read_flags(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    let error = match matches.subcommand() {
        Some((SUB_REDELIVER, sub)) => {
            let delivery_id = sub
                .get_one::<String>(ARG_DELIVERY)
                .map(String::as_str)
                .unwrap_or_default();
            let inferred = infer_run_and_sink(delivery_id);
            let run_id = sub
                .get_one::<String>(ARG_RUN)
                .map(String::as_str)
                .or_else(|| inferred.map(|(run, _)| run));
            let sink = sub
                .get_one::<String>(ARG_SINK)
                .map(String::as_str)
                .or_else(|| inferred.map(|(_, sink)| sink));
            match (run_id, sink) {
                (Some(run_id), Some(sink)) => {
                    params.insert("run_id".to_owned(), Value::from(run_id));
                    params.insert("sink".to_owned(), Value::from(sink));
                    params.insert(
                        "action".to_owned(),
                        json!({ "kind": "redeliver", "delivery_id": delivery_id }),
                    );
                    None
                }
                _ => Some(format!(
                    "`--delivery {delivery_id}` does not have the `<run>/<sink>/<dataset>/<number>` shape: pass `--run <id>` and `--sink <name>`"
                )),
            }
        }
        Some((SUB_RECOVER, sub)) => {
            let since = sub
                .get_one::<String>(ARG_SINCE)
                .map(String::as_str)
                .unwrap_or_default();
            let run_id = sub
                .get_one::<String>(ARG_RUN)
                .map(String::as_str)
                .unwrap_or_default();
            let sink = sub
                .get_one::<String>(ARG_SINK)
                .map(String::as_str)
                .unwrap_or_default();
            params.insert("run_id".to_owned(), Value::from(run_id));
            params.insert("sink".to_owned(), Value::from(sink));
            params.insert(
                "action".to_owned(),
                json!({ "kind": "recover", "since": since }),
            );
            None
        }
        Some((SUB_REPLAY, sub)) => {
            let run_id = sub
                .get_one::<String>(ARG_RUN)
                .map(String::as_str)
                .unwrap_or_default();
            let sink = sub
                .get_one::<String>(ARG_SINK)
                .map(String::as_str)
                .unwrap_or_default();
            params.insert("run_id".to_owned(), Value::from(run_id));
            params.insert("sink".to_owned(), Value::from(sink));
            params.insert("action".to_owned(), json!({ "kind": "replay" }));
            None
        }
        Some((SUB_BACKFILL, sub)) => {
            let run_id = sub
                .get_one::<String>(ARG_RUN)
                .map(String::as_str)
                .unwrap_or_default();
            let sink = sub
                .get_one::<String>(ARG_SINK)
                .map(String::as_str)
                .unwrap_or_default();
            params.insert("run_id".to_owned(), Value::from(run_id));
            params.insert("sink".to_owned(), Value::from(sink));
            params.insert("action".to_owned(), json!({ "kind": "backfill" }));
            None
        }
        _ => Some("choose one of `redeliver`, `recover`, `replay` or `backfill`".to_owned()),
    };
    Box::new(Deliver { error })
}

struct Deliver {
    error: Option<String>,
}

impl OwnCall for Deliver {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        if let Some(message) = self.error {
            human.failure(&message, &[]);
            return ExitCode::from(cli::USAGE.code);
        }
        let command_call = CommandCall {
            method: call.operation().name,
            params: Value::Object(call.params().clone()),
            cancellable: call.operation().cancellable,
            follower: None,
            pager: None,
            input: None,
            stopper: None,
        };
        let warn = |text: &str| human.warning(text);
        let reach = call.reach(machine, &warn);
        let answer =
            engine_choice::call(engine, dependencies, call.product(), &reach, command_call);
        match answer.into_result() {
            Ok(result) => {
                call.print(&result, human);
                ExitCode::from(exit_codes::SUCCESS)
            }
            Err(failure) => call.failed(failure, human),
        }
    }
}
