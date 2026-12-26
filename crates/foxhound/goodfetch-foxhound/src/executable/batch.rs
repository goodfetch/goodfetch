//! `batch start <url>…` (spec #4753, #4819, #4820; ADR 0069): starts an indexed
//! batch Run with positional URLs and/or `--inputs-file` entries, optional
//! code-free extraction flags (`--format`, `--field`, `--fields`), and
//! `--recording`.

use std::process::ExitCode;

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

use super::input::{
    ExtractionFlags, RECORDING, add_extraction_and_recording_args, add_recording, input_lines,
    resolve_recording_path,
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
    RECORDING,
];

const URL: &str = "url";
const INPUTS_FILE: &str = "inputs-file";

fn args(command: Command, _operation: &Operation) -> Command {
    let command = command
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
                .value_parser(|file: &str| input_lines(file, url_input))
                .help("Reads more batch inputs from FILE or `-`, one per line: a URL or a BatchInput JSON object"),
        );
    add_extraction_and_recording_args(
        command,
        "A format each page's Record holds; repeatable; defaults to `markdown` when neither `--format` nor `--field`/`--fields` is given",
        "A named field each page's Record holds: CSS selector, or XPath expression after `xpath:`; repeatable",
    )
}

fn url_input(url: &str) -> Value {
    json!({ "url": url })
}

fn read_own(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    let mut inputs: Vec<Value> = matches
        .get_many::<String>(URL)
        .into_iter()
        .flatten()
        .map(|url| url_input(url))
        .collect();
    if let Some(filed) = matches.get_one::<Vec<Value>>(INPUTS_FILE) {
        inputs.extend(filed.iter().cloned());
    }
    params.insert("inputs".to_owned(), Value::Array(inputs));

    let extraction = ExtractionFlags::read(matches);
    if !extraction.is_empty() {
        params.insert("extraction".to_owned(), extraction.into_crawl(Some("none")));
    }
    add_recording(matches, params);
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
