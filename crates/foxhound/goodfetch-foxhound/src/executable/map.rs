//! `map <url>` and `crawl map <url>` (spec #4753, #4822; ADR 0069): maps
//! allowed sitemaps and seed HTTP HTML via `crawl.map` without visiting
//! discovered candidates.

use std::fmt::Write as _;
use std::process::ExitCode;

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgMatches, Command, value_parser};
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
use goodfetch_protocol::foxhound::map::CRAWL_MAP;
use serde_json::{Map, Value};

use super::standalone::{add_standalone_flags, fill_settings, make_standalone_call};

/// `crawl map <url>`, written by hand in place of `crawl.map`'s generated
/// command.
pub(super) const COMMAND: OwnCommand = OwnCommand {
    operation: CRAWL_MAP.name,
    replaces: REPLACES,
    about: Some(ABOUT),
    args,
    read: read_own,
};

/// `map <url>`, a top-level Foxhound command backed by `crawl.map`.
pub(super) const STANDALONE: StandaloneCommand = StandaloneCommand {
    name: NAME,
    command: standalone_command,
    read: read_standalone,
};

const NAME: &str = "map";
const ABOUT: &str = "Maps allowed sitemaps and seed HTML without visiting candidates, printing candidate URLs or structured JSON under `--json`";
const REPLACES: &[&str] = &[
    "url",
    "sources",
    "map_limits",
    "after",
    "limit",
    "max_bytes",
];

const URL: &str = "url";
const SOURCES: &str = "sources";
const MAX_SITEMAP_DEPTH: &str = "max-sitemap-depth";
const MAX_SITEMAP_REQUESTS: &str = "max-sitemap-requests";
const MAX_SITEMAP_BYTES: &str = "max-sitemap-bytes";
const MAX_CANDIDATES: &str = "max-candidates";
const AFTER: &str = "after";
const LIMIT: &str = "limit";
const MAX_BYTES: &str = "max-bytes";

fn common_args(command: Command) -> Command {
    command
        .arg(
            Arg::new(URL)
                .value_name("URL")
                .required(true)
                .help("The seed URL to map"),
        )
        .arg(
            Arg::new(SOURCES)
                .long(SOURCES)
                .value_name("MODE")
                .value_parser(PossibleValuesParser::new([
                    PossibleValue::new("sitemaps_and_seed"),
                    PossibleValue::new("sitemaps_only"),
                ]))
                .help("Discovery sources to read (`sitemaps_and_seed` or `sitemaps_only`)"),
        )
        .arg(
            Arg::new(MAX_SITEMAP_DEPTH)
                .long(MAX_SITEMAP_DEPTH)
                .value_name("N")
                .value_parser(value_parser!(u32))
                .help("Maximum sitemap nesting depth"),
        )
        .arg(
            Arg::new(MAX_SITEMAP_REQUESTS)
                .long(MAX_SITEMAP_REQUESTS)
                .value_name("N")
                .value_parser(value_parser!(u64))
                .help("Maximum sitemap HTTP requests"),
        )
        .arg(
            Arg::new(MAX_SITEMAP_BYTES)
                .long(MAX_SITEMAP_BYTES)
                .value_name("BYTES")
                .value_parser(value_parser!(u64))
                .help("Maximum cumulative uncompressed sitemap bytes"),
        )
        .arg(
            Arg::new(MAX_CANDIDATES)
                .long(MAX_CANDIDATES)
                .value_name("N")
                .value_parser(value_parser!(u64))
                .help("Maximum distinct candidates kept"),
        )
        .arg(
            Arg::new(AFTER)
                .long(AFTER)
                .value_name("CURSOR")
                .help("Pagination cursor from an earlier page's `next` field"),
        )
        .arg(
            Arg::new(LIMIT)
                .long(LIMIT)
                .value_name("N")
                .value_parser(value_parser!(u32))
                .help("Maximum candidates returned on this page"),
        )
        .arg(
            Arg::new(MAX_BYTES)
                .long(MAX_BYTES)
                .value_name("BYTES")
                .value_parser(value_parser!(u64))
                .help("Maximum serialized candidate bytes returned on this page"),
        )
}

fn args(command: Command, _operation: &Operation) -> Command {
    common_args(command)
}

fn standalone_command() -> Command {
    add_standalone_flags(
        common_args(Command::new(NAME).about(ABOUT)),
        "Prints the structured `CrawlMapResult` as one line of JSON on stdout",
    )
}

fn fill_common_params(matches: &ArgMatches, params: &mut Map<String, Value>) {
    if let Some(url) = matches.get_one::<String>(URL) {
        params.insert(URL.to_owned(), Value::String(url.clone()));
    }
    if let Some(sources) = matches.get_one::<String>(SOURCES) {
        params.insert(SOURCES.to_owned(), Value::String(sources.clone()));
    }
    let mut map_limits = Map::new();
    if let Some(&depth) = matches.get_one::<u32>(MAX_SITEMAP_DEPTH) {
        map_limits.insert("max_sitemap_depth".to_owned(), Value::from(depth));
    }
    if let Some(&requests) = matches.get_one::<u64>(MAX_SITEMAP_REQUESTS) {
        map_limits.insert("max_sitemap_requests".to_owned(), Value::from(requests));
    }
    if let Some(&bytes) = matches.get_one::<u64>(MAX_SITEMAP_BYTES) {
        map_limits.insert("max_sitemap_bytes".to_owned(), Value::from(bytes));
    }
    if let Some(&candidates) = matches.get_one::<u64>(MAX_CANDIDATES) {
        map_limits.insert("max_candidates".to_owned(), Value::from(candidates));
    }
    if !map_limits.is_empty() {
        params.insert("map_limits".to_owned(), Value::Object(map_limits));
    }
    if let Some(after) = matches.get_one::<String>(AFTER) {
        params.insert(AFTER.to_owned(), Value::String(after.clone()));
    }
    if let Some(&limit) = matches.get_one::<u32>(LIMIT) {
        params.insert(LIMIT.to_owned(), Value::from(limit));
    }
    if let Some(&max_bytes) = matches.get_one::<u64>(MAX_BYTES) {
        params.insert("max_bytes".to_owned(), Value::from(max_bytes));
    }
}

fn read_own(matches: &ArgMatches, params: &mut Map<String, Value>) -> Box<dyn OwnCall> {
    fill_common_params(matches, params);
    Box::new(OwnMapCall)
}

struct OwnMapCall;

impl OwnCall for OwnMapCall {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        let params = call.params_value();
        let warn = |text: &str| human.warning(text);
        let reach = call.reach(machine, &warn);
        execute(engine, dependencies, &reach, params, call.json(), human)
    }
}

pub(super) fn standalone_params(matches: &ArgMatches) -> Map<String, Value> {
    let mut params = Map::new();
    fill_common_params(matches, &mut params);
    fill_settings(matches, &mut params);
    params
}

fn read_standalone(matches: &ArgMatches) -> Box<dyn StandaloneCall> {
    make_standalone_call(matches, standalone_params(matches), execute)
}

fn execute(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    params: Value,
    json: bool,
    human: &Human,
) -> ExitCode {
    let answer = match run_operation(engine, dependencies, reach, &CRAWL_MAP, params, json, human) {
        Ok(answer) => answer,
        Err(exit) => return exit,
    };
    if json {
        output::json(&answer);
        return ExitCode::from(exit_codes::SUCCESS);
    }
    let mut lines = String::new();
    if let Some(candidates) = answer.get("candidates").and_then(Value::as_array) {
        for candidate in candidates {
            if let Some(url) = candidate.get("url").and_then(Value::as_str) {
                let decision = candidate
                    .get("decision")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let _ = writeln!(lines, "{decision}\t{url}");
            }
        }
    }
    if !lines.is_empty() {
        output::raw(lines.as_bytes());
    }
    ExitCode::from(exit_codes::SUCCESS)
}
