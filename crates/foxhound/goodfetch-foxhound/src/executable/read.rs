//! `read <url>` and `crawl read <url>` (spec #4753, #4816; ADR 0069): reads
//! one URL directly through `crawl.read`. In human mode, writes raw unmodified
//! Markdown bytes directly to stdout via [`output::raw`] (never injecting a
//! title heading or trailing noise); under `--json`, prints the structured
//! `CrawlReadResult` JSON object on stdout.

use std::process::ExitCode;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, ArgMatches, Command};
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{
    Call, OwnCall, OwnCommand, StandaloneCall, StandaloneCommand,
};
use goodfetch_collie::executable::engine_choice::EngineChoice;
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::operation::run_operation;
use goodfetch_collie::executable::output::{self, Human};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::foxhound::read::CRAWL_READ;
use serde_json::{Map, Value};

use super::crawl_start::{field, fields, format_names, recording, resolve_recording_path};
use super::standalone::{add_standalone_flags, fill_settings, make_standalone_call};

/// `crawl read <url>`, written by hand in place of `crawl.read`'s generated
/// command so human mode writes raw Markdown bytes directly to stdout.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: CRAWL_READ.name,
    replaces: REPLACES,
    about: Some(ABOUT),
    args,
    read: read_own,
};

/// `read <url>`, a top-level Foxhound command backed by `crawl.read`.
pub(super) const STANDALONE: StandaloneCommand = StandaloneCommand {
    name: NAME,
    command: standalone_command,
    read: read_standalone,
};

const NAME: &str = "read";
const ABOUT: &str = "Reads one URL directly without following links, printing raw Markdown to stdout or structured JSON under `--json`";
const REPLACES: &[&str] = &["url", "formats", "fields", "recording"];

const URL: &str = "url";
const FORMAT: &str = "format";
const FIELD: &str = "field";
const FIELDS: &str = "fields";
const RECORDING: &str = "recording";
const RUN_ID: &str = "run-id";
const TAG: &str = "tag";

fn common_args(command: Command) -> Command {
    command
        .arg(
            Arg::new(URL)
                .value_name("URL")
                .required(true)
                .help("The URL to read"),
        )
        .arg(
            Arg::new(FORMAT)
                .long(FORMAT)
                .value_name("NAME")
                .action(ArgAction::Append)
                .value_parser(PossibleValuesParser::new(
                    format_names().into_iter().map(PossibleValue::new),
                ))
                .help("A format to read, as `page.formats` gives it; repeatable; defaults to `markdown` when neither `--format` nor `--field`/`--fields` is given"),
        )
        .arg(
            Arg::new(FIELD)
                .long(FIELD)
                .value_name("NAME=LOCATOR")
                .action(ArgAction::Append)
                .value_parser(field)
                .help("A named field to read: CSS selector, or XPath expression after `xpath:`; repeatable"),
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

fn args(command: Command, _operation: &Operation) -> Command {
    common_args(command)
}

fn standalone_command() -> Command {
    let command = common_args(Command::new(NAME).about(ABOUT))
        .arg(
            Arg::new(RUN_ID)
                .long(RUN_ID)
                .value_name("ID")
                .help("Names the Run for good"),
        )
        .arg(
            Arg::new(TAG)
                .long(TAG)
                .value_name("TAG")
                .action(ArgAction::Append)
                .help("Tags the Run; repeatable"),
        );
    add_standalone_flags(
        command,
        "Prints the structured `CrawlReadResult` as one line of JSON on stdout",
    )
}

fn fill_common_params(matches: &ArgMatches, params: &mut Map<String, Value>) {
    if let Some(url) = matches.get_one::<String>(URL) {
        params.insert(URL.to_owned(), Value::String(url.clone()));
    }
    let mut formats = Map::new();
    for name in matches.get_many::<String>(FORMAT).into_iter().flatten() {
        formats.insert(name.clone(), Value::Bool(true));
    }
    if !formats.is_empty() {
        params.insert("formats".to_owned(), Value::Object(formats));
    }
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
    if !named.is_empty() {
        params.insert("fields".to_owned(), Value::Object(named));
    }
    if let Some(rec) = matches.get_one::<Value>(RECORDING) {
        params.insert(RECORDING.to_owned(), rec.clone());
    }
}

fn read_own(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    fill_common_params(matches, params);
    Box::new(OwnReadCall)
}

struct OwnReadCall;

impl OwnCall for OwnReadCall {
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
        execute(engine, dependencies, &reach, params, call.json(), human)
    }
}

fn read_standalone(matches: &ArgMatches) -> Box<dyn StandaloneCall> {
    let mut params = Map::new();
    fill_common_params(matches, &mut params);
    if let Some(run_id) = matches.get_one::<String>(RUN_ID) {
        params.insert("run_id".to_owned(), Value::String(run_id.clone()));
    }
    let tags: Vec<Value> = matches
        .get_many::<String>(TAG)
        .into_iter()
        .flatten()
        .map(|tag| Value::String(tag.clone()))
        .collect();
    if !tags.is_empty() {
        params.insert("tags".to_owned(), Value::Array(tags));
    }
    fill_settings(matches, &mut params);
    resolve_recording_path(&mut params);
    make_standalone_call(matches, params, execute)
}

fn execute(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    params: Value,
    json: bool,
    human: &Human,
) -> ExitCode {
    let answer = match run_operation(
        engine,
        dependencies,
        reach,
        &CRAWL_READ,
        params,
        json,
        human,
    ) {
        Ok(answer) => answer,
        Err(exit) => return exit,
    };
    if json {
        output::json(&answer);
        return ExitCode::from(exit_codes::SUCCESS);
    }
    if let Some(markdown) = answer.get("markdown").and_then(Value::as_str) {
        output::raw(markdown.as_bytes());
    } else if let Some(text) = answer.get("text").and_then(Value::as_str) {
        output::raw(text.as_bytes());
    } else if let Some(html) = answer.get("html").and_then(Value::as_str) {
        output::raw(html.as_bytes());
    } else if let Some(fields) = answer.get("fields").and_then(Value::as_object)
        && !fields.is_empty()
    {
        output::fields(&Value::Object(fields.clone()), human);
    }
    ExitCode::from(exit_codes::SUCCESS)
}
