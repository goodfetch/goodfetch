//! Shared standalone CLI helpers for Foxhound's top-level commands (`read`,
//! `map`, `batch`).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Args as _, Command, FromArgMatches as _};
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::StandaloneCall;
use goodfetch_collie::executable::engine_choice::{Choice, EngineChoice, EngineFlags};
use goodfetch_collie::executable::output::{ColourFlag, Human};
use goodfetch_engine::{Dependencies, Engine};
use serde_json::{Map, Value};

use super::crawl_start::json_object;

pub(super) const SET: &str = "set";
pub(super) const SETTINGS: &str = "settings";
pub(super) const JSON: &str = "json";

/// Adds `--set`, `--settings`, `--json`, engine flags, and colour flags to a
/// standalone Foxhound command.
pub(super) fn add_standalone_flags(command: Command, json_help: &'static str) -> Command {
    let command = command
        .arg(
            Arg::new(SET)
                .long(SET)
                .value_name("KEY=VALUE")
                .action(ArgAction::Append)
                .value_parser(parse_setting)
                .help("Sets a Run setting (`key=value`, parsed as JSON or string); repeatable"),
        )
        .arg(
            Arg::new(SETTINGS)
                .long(SETTINGS)
                .value_name("FILE|-")
                .value_parser(parse_settings_file)
                .help("Reads Run settings as one JSON object from FILE or `-`"),
        )
        .arg(
            Arg::new(JSON)
                .long(JSON)
                .action(ArgAction::SetTrue)
                .help(json_help),
        );
    let command = EngineFlags::augment_args(command);
    ColourFlag::augment_args(command)
}

fn parse_setting(text: &str) -> Result<(String, Value), String> {
    let (key, raw) = text
        .split_once('=')
        .ok_or_else(|| "expected `key=value`, such as `dataset.records=false`".to_owned())?;
    if key.is_empty() {
        return Err("a setting needs a key before `=`".to_owned());
    }
    let value = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
    Ok((key.to_owned(), value))
}

fn parse_settings_file(source: &str) -> Result<Map<String, Value>, String> {
    json_object(source, "expected a JSON object of Run settings")
}

/// Inserts merged `--settings` and `--set` entries into `params["settings"]`
/// when non-empty.
pub(super) fn fill_settings(matches: &ArgMatches, params: &mut Map<String, Value>) {
    let mut settings = matches
        .get_one::<Map<String, Value>>(SETTINGS)
        .cloned()
        .unwrap_or_default();
    for (key, value) in matches
        .get_many::<(String, Value)>(SET)
        .into_iter()
        .flatten()
    {
        settings.insert(key.clone(), value.clone());
    }
    if !settings.is_empty() {
        params.insert("settings".to_owned(), Value::Object(settings));
    }
}

/// Constructs a boxed [`StandaloneCall`] from parsed `matches`, `params`, and
/// an executor function.
pub(super) fn make_standalone_call(
    matches: &ArgMatches,
    params: Map<String, Value>,
    run: fn(&Engine, Dependencies, &EngineChoice<'_>, Value, bool, &Human) -> ExitCode,
) -> Box<dyn StandaloneCall> {
    let engine_flags = EngineFlags::from_arg_matches(matches).unwrap_or_default();
    Box::new(StandaloneOperationCall {
        params: Value::Object(params),
        json: matches.get_flag(JSON),
        choice: engine_flags.choice(),
        run,
    })
}

struct StandaloneOperationCall {
    params: Value,
    json: bool,
    choice: Choice,
    run: fn(&Engine, Dependencies, &EngineChoice<'_>, Value, bool, &Human) -> ExitCode,
}

impl StandaloneCall for StandaloneOperationCall {
    fn run(
        self: Box<Self>,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        let warn = |text: &str| human.warning(text);
        let reach = EngineChoice::passing(self.choice, machine, &warn);
        (self.run)(engine, dependencies, &reach, self.params, self.json, human)
    }
}
