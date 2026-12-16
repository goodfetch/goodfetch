//! `batch start <url>…` (spec #4753, #4819, #4820; ADR 0069): starts an indexed
//! batch Run with positional URLs and/or `--inputs-file` entries, optional
//! code-free extraction flags (`--format`, `--field`, `--fields`), and
//! `--recording`.

use std::process::ExitCode;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, ArgMatches, Command};
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{Call, OwnCall, OwnCommand};
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::operation::run_operation;
use goodfetch_collie::executable::output::{self, Human};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::foxhound::batch::BATCH_START;
use serde_json::{Map, Value, json};

use super::crawl_start::{
    field, fields, format_names, read_source, recording, resolve_recording_path,
};

/// `batch start <url>…`, written by hand in place of `batch.start`'s generated
/// command so positional URLs, `--inputs-file`, and extraction flags replace
/// raw JSON arrays.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: BATCH_START.name,
    replaces: REPLACES,
    about: Some(ABOUT),
    args,
    read: read_own,
};

const ABOUT: &str = "Starts an indexed batch Run of the URLs given and `--inputs-file` entries, assigning an immutable input position per input, and prints its Run ID or structured JSON under `--json`";

const REPLACES: &[&str] = &[
    "inputs",
    "extraction",
    "labels",
    "datasets",
    "hooks",
    "recording",
];

const URL: &str = "url";
const INPUTS_FILE: &str = "inputs-file";
const FORMAT: &str = "format";
const FIELD: &str = "field";
const FIELDS: &str = "fields";
const RECORDING: &str = "recording";

fn args(command: Command, _operation: &Operation) -> Command {
    command
        .arg(
            Arg::new(URL)
                .value_name("URL")
                .num_args(1..)
                .action(ArgAction::Append)
                .required_unless_present(INPUTS_FILE)
                .help("An input URL for the batch; repeatable"),
        )
        .arg(
            Arg::new(INPUTS_FILE)
                .long(INPUTS_FILE)
                .value_name("FILE|-")
                .value_parser(inputs_file)
                .help("Reads more batch inputs from FILE or `-`, one per line: a URL or a BatchInput JSON object"),
        )
        .arg(
            Arg::new(FORMAT)
                .long(FORMAT)
                .value_name("NAME")
                .action(ArgAction::Append)
                .value_parser(PossibleValuesParser::new(
                    format_names().into_iter().map(PossibleValue::new),
                ))
                .help("A format each page's Record holds; repeatable; defaults to `markdown` when neither `--format` nor `--field`/`--fields` is given"),
        )
        .arg(
            Arg::new(FIELD)
                .long(FIELD)
                .value_name("NAME=LOCATOR")
                .action(ArgAction::Append)
                .value_parser(field)
                .help("A named field each page's Record holds: CSS selector, or XPath expression after `xpath:`; repeatable"),
        )
        .arg(
            Arg::new(FIELDS)
                .long(FIELDS)
                .value_name("FILE|-")
                .value_parser(fields)
                .help("Reads named fields as one JSON object by name from FILE or `-`; `--field` overrides matching keys"),
        )
        .arg(
            Arg::new(RECORDING)
                .long(RECORDING)
                .value_name("PATH")
                .value_parser(recording)
                .help("Replays a Response recording WARC file at PATH, or takes a Recording JSON object (ADR 0105)"),
        )
}

fn inputs_file(source: &str) -> Result<Vec<Value>, String> {
    Ok(read_source(source)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match serde_json::from_str(line) {
            Ok(Value::Object(input)) => Value::Object(input),
            _ => json!({ "url": line }),
        })
        .collect())
}

fn read_own(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    let mut inputs: Vec<Value> = matches
        .get_many::<String>(URL)
        .into_iter()
        .flatten()
        .map(|url| json!({ "url": url }))
        .collect();
    if let Some(filed) = matches.get_one::<Vec<Value>>(INPUTS_FILE) {
        inputs.extend(filed.iter().cloned());
    }
    params.insert("inputs".to_owned(), Value::Array(inputs));

    let mut named = matches
        .get_one::<Map<String, Value>>(FIELDS)
        .cloned()
        .unwrap_or_default();
    for (name, spec) in matches
        .get_many::<(String, Value)>(FIELD)
        .into_iter()
        .flatten()
    {
        named.insert(name.clone(), spec.clone());
    }
    let formats: Map<String, Value> = matches
        .get_many::<String>(FORMAT)
        .into_iter()
        .flatten()
        .map(|name| (name.clone(), Value::Bool(true)))
        .collect();
    if !formats.is_empty() || !named.is_empty() {
        let mut extraction = Map::new();
        extraction.insert("formats".to_owned(), Value::Object(formats));
        extraction.insert("follow".to_owned(), Value::String("none".to_owned()));
        if !named.is_empty() {
            extraction.insert("fields".to_owned(), Value::Object(named));
        }
        params.insert("extraction".to_owned(), Value::Object(extraction));
    }
    if let Some(rec) = matches.get_one::<Value>(RECORDING) {
        params.insert(RECORDING.to_owned(), rec.clone());
    }
    Box::new(OwnBatchStart)
}

struct OwnBatchStart;

impl OwnCall for OwnBatchStart {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        let mut params = call.params_value();
        if let Some(object) = params.as_object_mut() {
            resolve_recording_path(object);
        }
        let warn = |text: &str| human.warning(text);
        let reach = call.reach(machine, &warn);
        let answer = match run_operation(
            engine,
            dependencies,
            &reach,
            &BATCH_START,
            params,
            call.json(),
            human,
        ) {
            Ok(answer) => answer,
            Err(exit) => return exit,
        };
        if call.json() {
            output::json(&answer);
        } else {
            output::line(answer["run_id"].as_str().unwrap_or_default());
        }
        ExitCode::from(exit_codes::SUCCESS)
    }
}
