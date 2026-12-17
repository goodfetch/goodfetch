//! `convert [FILE]` (spec #4755, #4852, #4853; ADR 0119): converts a local
//! file or stdin offline through `document.convert` on the selected engine,
//! explicitly naming the selected engine and any remote byte transfer on
//! stderr before sending bytes.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use data_encoding::BASE64;
use goodfetch_engine::settings::deployment_variable;
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::convert::{ConvertFormats, ConvertParams, DOCUMENT_CONVERT};
use goodfetch_protocol::page::HtmlKind;
use goodfetch_protocol::settings::URL_VARIABLE;
use serde_json::Value;

use super::daemon::Machine;
use super::engine_choice::{Choice, EngineChoice, EngineFlags};
use super::exit_codes;
use super::operation::run_operation;
use super::output::{self, ColourFlag, Human};

/// Arguments for `convert [FILE]`.
#[derive(Args)]
pub(super) struct Arguments {
    /// Local file to convert, or `-` / omitted to read raw bytes from stdin.
    #[arg(value_name = "FILE")]
    pub(super) file: Option<PathBuf>,
    /// Output format to produce; repeatable (`markdown`, `text`, `html`,
    /// `html:main`, `html:cleaned`, `html:raw`, `links`, `images`, `tables`,
    /// `metadata`, `contacts`, `per-page-markdown`, `layout`, `ocr`).
    #[arg(long = "format", value_name = "FORMAT")]
    pub(super) formats: Vec<String>,
    /// Named HTML field (`name=CSS selector`); repeatable.
    #[arg(long = "field", value_name = "NAME=SELECTOR")]
    pub(super) fields: Vec<String>,
    /// Optional declared `Content-Type` header (for example `text/html; charset=shift_jis` or `application/pdf`).
    #[arg(long = "content-type", value_name = "MIME")]
    pub(super) content_type: Option<String>,
    /// Optional forced WHATWG encoding label applied after BOM.
    #[arg(long = "encoding", value_name = "ENCODING")]
    pub(super) encoding: Option<String>,
    /// Optional base URL used only to resolve relative references offline; never fetched or invented.
    #[arg(long = "base-url", value_name = "URL")]
    pub(super) base_url: Option<String>,
    /// Optional maximum input byte limit (capped by `network.max_body_size`).
    #[arg(long = "max-bytes", value_name = "BYTES")]
    pub(super) max_bytes: Option<u64>,
    /// Prints the structured `ConvertResult` as one line of JSON on stdout.
    #[arg(long)]
    pub(super) json: bool,
    #[command(flatten)]
    pub(super) engine: EngineFlags,
    #[command(flatten)]
    pub(super) _colour: ColourFlag,
}

pub(super) fn run(
    args: Arguments,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    human: &Human,
) -> ExitCode {
    let formats = match parse_formats(&args.formats) {
        Ok(formats) => formats,
        Err(message) => {
            output::note(&format!("error: {message}"));
            return ExitCode::from(goodfetch_protocol::cli::USAGE.code);
        }
    };
    let fields = match parse_fields(&args.fields) {
        Ok(fields) => fields,
        Err(message) => {
            output::note(&format!("error: {message}"));
            return ExitCode::from(goodfetch_protocol::cli::USAGE.code);
        }
    };

    let (raw_bytes, filename) = match read_input(args.file.as_ref(), args.max_bytes) {
        Ok(read) => read,
        Err(message) => {
            output::note(&format!("error: {message}"));
            return ExitCode::from(goodfetch_protocol::cli::USAGE.code);
        }
    };

    let choice = args.engine.choice();
    announce_engine_and_transfer(choice, machine, raw_bytes.len());

    let params = ConvertParams {
        bytes: BASE64.encode(&raw_bytes),
        content_type: args.content_type,
        filename,
        encoding: args.encoding,
        base_url: args.base_url,
        formats,
        fields,
        max_bytes: args.max_bytes,
    };
    let params_value =
        serde_json::to_value(&params).expect("invariant: ConvertParams serializes to JSON");

    let warn = |text: &str| human.warning(text);
    let reach = EngineChoice::passing(choice, machine, &warn);
    let answer = match run_operation(
        engine,
        dependencies,
        &reach,
        &DOCUMENT_CONVERT,
        params_value,
        args.json,
        human,
    ) {
        Ok(answer) => answer,
        Err(exit) => return exit,
    };

    if args.json {
        output::json(&answer);
    } else if let Some(rendered) = ["markdown", "text", "html"]
        .into_iter()
        .find_map(|key| answer.get(key).and_then(Value::as_str))
    {
        output::raw(rendered.as_bytes());
    } else if let Some(fields) = answer.get("fields").and_then(Value::as_object)
        && !fields.is_empty()
    {
        output::fields(&Value::Object(fields.clone()), human);
    } else {
        output::json(&answer);
    }
    ExitCode::from(exit_codes::SUCCESS)
}

fn announce_engine_and_transfer(choice: Choice, machine: &Machine<'_>, byte_len: usize) {
    let remote_url = if choice == Choice::Attached {
        None
    } else {
        deployment_variable(machine.environment, URL_VARIABLE)
            .map(|value| value.to_string_lossy().into_owned())
    };
    match (choice, remote_url) {
        (_, Some(url)) => {
            output::note(&format!(
                "engine: remote ({url}) — transferring {byte_len} bytes to remote engine"
            ));
        }
        (Choice::Attached, None) => {
            output::note("engine: attached (local)");
        }
        (Choice::Daemon, None) => {
            output::note("engine: daemon (local)");
        }
        (Choice::Auto, None) => {
            output::note("engine: local (auto)");
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the CLI reads the caller's input file or stdin before starting the engine call (ADR 0060)"
)]
fn read_input(
    file: Option<&PathBuf>,
    max_bytes: Option<u64>,
) -> Result<(Vec<u8>, Option<String>), String> {
    let read_bounded = |reader: &mut dyn std::io::Read, label: &str| -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        match max_bytes {
            // Read at most `max_bytes + 1` locally so oversized inputs avoid
            // unbounded RAM/Base64 allocation while still letting the engine
            // emit the canonical `response_limit_exceeded` error.
            Some(limit) => reader
                .take(limit.saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(|err| format!("failed to read {label}: {err}"))?,
            None => reader
                .read_to_end(&mut buf)
                .map_err(|err| format!("failed to read {label}: {err}"))?,
        };
        Ok(buf)
    };

    let Some(path) = file.filter(|path| path.as_os_str() != "-") else {
        let mut stdin = std::io::stdin();
        let buf = read_bounded(&mut stdin, "stdin")?;
        return Ok((buf, None));
    };
    let mut handle = std::fs::File::open(path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    let bytes = read_bounded(&mut handle, &format!("`{}`", path.display()))?;
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    Ok((bytes, filename))
}

fn parse_formats(values: &[String]) -> Result<Option<ConvertFormats>, String> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut out = ConvertFormats::default();
    for raw in values {
        match raw.trim().to_ascii_lowercase().as_str() {
            "markdown" => out.markdown = Some(true),
            "text" => out.text = Some(true),
            "html" | "html:main" => out.html = Some(HtmlKind::Main),
            "html:cleaned" => out.html = Some(HtmlKind::Cleaned),
            "html:raw" => out.html = Some(HtmlKind::Raw),
            "links" => out.links = Some(true),
            "images" => out.images = Some(true),
            "tables" => out.tables = Some(true),
            "metadata" => out.metadata = Some(true),
            "contacts" => out.contacts = Some(true),
            "per-page-markdown" | "per_page_markdown" => out.per_page_markdown = Some(true),
            "layout" => out.layout = Some(true),
            "ocr" => out.ocr = Some(true),
            other => {
                return Err(format!(
                    "unknown `--format` value `{other}`; expected one of markdown, text, html, html:main, html:cleaned, html:raw, links, images, tables, metadata, contacts, per-page-markdown, layout, ocr"
                ));
            }
        }
    }
    Ok(Some(out))
}

fn parse_fields(values: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for entry in values {
        let Some((name, selector)) = entry.split_once('=') else {
            return Err(format!(
                "`--field {entry}` must be formatted as `NAME=SELECTOR`"
            ));
        };
        let name = name.trim();
        let selector = selector.trim();
        if name.is_empty() || selector.is_empty() {
            return Err(format!(
                "`--field {entry}` must have a non-empty name and selector"
            ));
        }
        out.insert(name.to_owned(), selector.to_owned());
    }
    Ok(out)
}
