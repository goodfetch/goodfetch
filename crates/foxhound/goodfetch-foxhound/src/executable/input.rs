//! Command-line inputs shared by crawl, batch and direct reads. Parse files
//! and named fields here, leaving each command's defaults and wire shape to it.

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, ArgMatches, Command};
use goodfetch_collie::executable::catalog_commands::resolved;
use goodfetch_protocol::page::FormatsRequest;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

/// The param that names a Response recording (ADR 0105).
pub(super) const RECORDING: &str = "recording";
const FORMAT: &str = "format";
const FIELD: &str = "field";
pub(super) const FIELDS: &str = "fields";

/// Appends the shared code-free extraction (`--format`, `--field`, `--fields`)
/// and `--recording` flags used by `read` and `batch start`.
pub(super) fn add_extraction_and_recording_args(
    command: Command,
    format_help: &'static str,
    field_help: &'static str,
) -> Command {
    command
        .args(extraction_args(
            format_help,
            field_help,
            "Reads named fields as one JSON object by name from FILE or `-`; `--field` overrides matching keys",
        ))
        .arg(recording_arg())
}

pub(super) fn extraction_args(
    format_help: &'static str,
    field_help: &'static str,
    fields_file_help: &'static str,
) -> [Arg; 3] {
    [
        Arg::new(FORMAT)
            .long(FORMAT)
            .value_name("NAME")
            .action(ArgAction::Append)
            .value_parser(PossibleValuesParser::new(
                format_names().into_iter().map(PossibleValue::new),
            ))
            .help(format_help),
        Arg::new(FIELD)
            .long(FIELD)
            .value_name("NAME=LOCATOR")
            .action(ArgAction::Append)
            .value_parser(field)
            .help(field_help),
        Arg::new(FIELDS)
            .long(FIELDS)
            .value_name("FILE|-")
            .value_parser(fields)
            .help(fields_file_help),
    ]
}

pub(super) fn recording_arg() -> Arg {
    Arg::new(RECORDING)
        .long(RECORDING)
        .value_name("PATH")
        .value_parser(recording)
        .help("Replays a Response recording WARC file at PATH, or takes a Recording JSON object (ADR 0105)")
}

pub(super) fn add_recording(matches: &ArgMatches, params: &mut Map<String, Value>) {
    if let Some(recording) = matches.get_one::<Value>(RECORDING) {
        params.insert(RECORDING.to_owned(), recording.clone());
    }
}

pub(super) struct ExtractionFlags {
    pub(super) fields: Map<String, Value>,
    pub(super) formats: Map<String, Value>,
}

impl ExtractionFlags {
    pub(super) fn read(matches: &ArgMatches) -> Self {
        let mut fields = matches
            .get_one::<Map<String, Value>>(FIELDS)
            .cloned()
            .unwrap_or_default();
        for (name, spec) in matches
            .get_many::<(String, Value)>(FIELD)
            .into_iter()
            .flatten()
        {
            fields.insert(name.clone(), spec.clone());
        }
        let formats = matches
            .get_many::<String>(FORMAT)
            .into_iter()
            .flatten()
            .map(|name| (name.clone(), Value::Bool(true)))
            .collect();
        Self { fields, formats }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.formats.is_empty()
    }

    pub(super) fn into_crawl(self, follow: Option<&str>) -> Value {
        let mut extraction = Map::new();
        extraction.insert("formats".to_owned(), Value::Object(self.formats));
        if let Some(follow) = follow {
            extraction.insert("follow".to_owned(), Value::from(follow));
        }
        if !self.fields.is_empty() {
            extraction.insert("fields".to_owned(), Value::Object(self.fields));
        }
        Value::Object(extraction)
    }
}

/// The formats `page.formats` takes, by name: the fields of its request.
fn format_names() -> Vec<String> {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let schema = Value::from(generator.subschema_for::<FormatsRequest>());
    let definitions = Value::Object(generator.take_definitions(true));
    resolved(&schema, &definitions)["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name.clone())
        .collect()
}

/// Reads `--field`'s `name=locator`: a CSS selector, or one after `css:`,
/// or an `XPath` expression after `xpath:`, as one named field of the
/// catalog's JSON form, given by the `text` Value transform.
fn field(text: &str) -> Result<(String, Value), String> {
    let (name, locator) = text
        .split_once('=')
        .ok_or_else(|| "expected `name=locator`, such as `title=h1`".to_owned())?;
    if name.is_empty() {
        return Err("a field needs a name before `=`".to_owned());
    }
    let (kind, selector) = if let Some(expression) = locator.strip_prefix("xpath:") {
        ("xpath", expression)
    } else {
        ("css", locator.strip_prefix("css:").unwrap_or(locator))
    };
    if selector.is_empty() {
        return Err(format!("the field `{name}` needs a selector after `=`"));
    }
    Ok((
        name.to_owned(),
        json!({ "locator": { "kind": kind, "selector": selector } }),
    ))
}

/// Reads one JSON object from the file `source` names, or from standard
/// input for `-`.
pub(super) fn json_object(source: &str, expected: &str) -> Result<Map<String, Value>, String> {
    match serde_json::from_str(&read(source)?) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(expected.to_owned()),
    }
}

/// Reads `--fields`' JSON object of named fields from the file `source`
/// names, or from standard input for `-`.
fn fields(source: &str) -> Result<Map<String, Value>, String> {
    json_object(
        source,
        "expected a JSON object of named fields, each with its `locator`",
    )
}

/// Read seeds and batch inputs one per nonblank line. JSON objects keep all
/// their options. A plain URL gets the defaults of the command that read it.
pub(super) fn input_lines(source: &str, from_url: fn(&str) -> Value) -> Result<Vec<Value>, String> {
    Ok(read(source)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match serde_json::from_str(line) {
            Ok(Value::Object(input)) => Value::Object(input),
            _ => from_url(line),
        })
        .collect())
}

/// The text of the file `source` names, or of standard input for `-`,
/// read while clap reads the command line, before any engine starts.
fn read(source: &str) -> Result<String, String> {
    if source == "-" {
        let mut text = String::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "a flag reads standard input while clap reads the command line, before any engine or transport starts"
        )]
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .map_err(|error| format!("standard input does not read: {error}"))?;
        return Ok(text);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the file is read while clap reads the command line, before any runtime starts"
    )]
    std::fs::read_to_string(source).map_err(|error| format!("`{source}` does not read: {error}"))
}

/// Reads `--recording`: a JSON object as the catalog's `Recording` value, or
/// any other non-empty text as the path of a Response recording WARC file to
/// replay (ADR 0105).
fn recording(source: &str) -> Result<Value, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("`--recording` needs a WARC path or a Recording JSON object".to_owned());
    }
    if trimmed.starts_with('{') {
        return match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(object)) => Ok(Value::Object(object)),
            Ok(_) => Err("`--recording` JSON must be an object".to_owned()),
            Err(error) => Err(format!("`--recording` is not valid JSON: {error}")),
        };
    }
    Ok(json!({ "mode": "replay", "path": source }))
}

/// Resolves a relative `recording.path` against the caller's working directory
/// so a Daemon (whose working directory is the Goodfetch home) opens the file
/// the command line named (ADR 0105).
pub(super) fn resolve_recording_path(params: &mut Map<String, Value>) {
    let Some(path) = params
        .get_mut(RECORDING)
        .and_then(Value::as_object_mut)
        .and_then(|recording| recording.get_mut("path"))
    else {
        return;
    };
    let Some(raw) = path.as_str() else {
        return;
    };
    if !raw.is_empty()
        && std::path::Path::new(raw).is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        *path = Value::from(cwd.join(raw).to_string_lossy().into_owned());
    }
}
