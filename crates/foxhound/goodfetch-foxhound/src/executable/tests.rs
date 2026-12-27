//! Foxhound's own commands as its executable reads them (ADR 0099), and
//! Foxhound's help beside Collie's (ADRs 0090 and 0094).

use std::fmt::Write as _;

use clap::Command;
use clap::error::ErrorKind;
use goodfetch_collie::executable::catalog_commands::{Call, Generated};
use goodfetch_collie::executable::{OwnCommands, command};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound_names;
use goodfetch_test_support::{
    certificate_verification_switches, command_help, command_paths, long_flags, unknown_options,
};
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::crawl_start::Flags;
use super::{COMMANDS, SKILLS};

/// The commands `product`'s executable writes by hand.
fn own(product: Product) -> OwnCommands {
    match product {
        Product::Collie => OwnCommands::COLLIE,
        Product::Foxhound => COMMANDS,
    }
}

/// The command line of `product`'s executable, with no hand-written
/// command, and the generated commands it carries, its own among them.
fn command_line(product: Product) -> (Command, Generated) {
    let generated = Generated::beside(product, own(product), &Command::new("goodfetch"));
    (generated.add_to(Command::new("goodfetch")), generated)
}

/// The call `arguments` ask of `product`'s generated commands, or clap's
/// refusal.
fn asked(product: Product, arguments: &[&str]) -> Result<Call, clap::Error> {
    let (command, generated) = command_line(product);
    let matches = command
        .try_get_matches_from(std::iter::once("goodfetch").chain(arguments.iter().copied()))?;
    Ok(generated
        .call(&matches)
        .expect("a generated command parsed"))
}

/// The params `crawl start`'s own flags give and what they give beside
/// them, for `arguments`, a `crawl start` command line Foxhound's executable
/// reads.
fn crawl_start(arguments: &[&str]) -> (Map<String, Value>, Flags) {
    let (command, _) = command_line(Product::Foxhound);
    let matches = command
        .try_get_matches_from(std::iter::once("goodfetch").chain(arguments.iter().copied()))
        .unwrap();
    let (_, crawl) = matches.subcommand().unwrap();
    let (_, start) = crawl.subcommand().unwrap();
    let mut params = Map::new();
    let flags = Flags::read(start, &mut params);
    (params, flags)
}

/// Foxhound's executable carries `crawl start`, its own command; Collie's
/// has no such command, which its executable refuses with `not_in_product`
/// before clap reads it.
///
/// Covers: story:11-1130, story:11-1131
#[rstest]
#[case::crawl_start(
    &["crawl", "start", "https://example.test/", "--run-id", "r1"],
    ("crawl.start", json!({
        "run_id": "r1",
        "seeds": [{ "url": "https://example.test/", "label": "page" }],
        "extraction": { "formats": { "markdown": true } },
    }))
)]
#[case::crawl_start_with_checkpoint(
    &["crawl", "start", "https://example.test/", "--run-id", "r1", "--checkpoint", "/tmp/cp.sqlite"],
    ("crawl.start", json!({
        "run_id": "r1",
        "checkpoint": "/tmp/cp.sqlite",
        "seeds": [{ "url": "https://example.test/", "label": "page" }],
        "extraction": { "formats": { "markdown": true } },
    }))
)]
#[case::crawl_start_with_recording_path(
    &["crawl", "start", "https://example.test/", "--run-id", "r1", "--recording", "fixtures/site.warc"],
    ("crawl.start", json!({
        "run_id": "r1",
        "seeds": [{ "url": "https://example.test/", "label": "page" }],
        "extraction": { "formats": { "markdown": true } },
        "recording": { "mode": "replay", "path": "fixtures/site.warc" },
    }))
)]
#[case::crawl_start_with_recording_json(
    &["crawl", "start", "https://example.test/", "--run-id", "r1", "--recording", r#"{"mode":"record","path":"fixtures/site.warc"}"#],
    ("crawl.start", json!({
        "run_id": "r1",
        "seeds": [{ "url": "https://example.test/", "label": "page" }],
        "extraction": { "formats": { "markdown": true } },
        "recording": { "mode": "record", "path": "fixtures/site.warc" },
    }))
)]
fn foxhounds_executable_carries_the_crawl_commands_and_collies_does_not(
    #[case] arguments: &[&str],
    #[case] expected: (&str, Value),
) {
    let call = asked(Product::Foxhound, arguments).unwrap();
    let refused = asked(Product::Collie, arguments).err().unwrap();

    assert_eq!(
        ((call.operation().name, call.params_value()), refused.kind()),
        (expected, ErrorKind::InvalidSubcommand)
    );
}

/// `crawl start`'s flags give the code-free crawl's seeds and its
/// `extraction`: each URL a seed of its Label, each `--format` a format,
/// each `--field` a named field by a CSS selector or, after `xpath:`, an
/// `XPath` expression, and `--links` its `follow`; with neither a format
/// nor a field, each page's Markdown.
///
/// Covers: story:11-1132
#[rstest]
#[case::urls_formats_fields_and_links(
    &[
        "crawl", "start", "https://a.test/", "https://b.test/",
        "--format", "markdown", "--format", "links",
        "--field", "title=h1", "--field", "price=xpath://span[@class='price']",
        "--field", "name=css:.name", "--links", "none",
    ],
    json!({
        "seeds": [
            { "url": "https://a.test/", "label": "page" },
            { "url": "https://b.test/", "label": "page" },
        ],
        "extraction": {
            "formats": { "markdown": true, "links": true },
            "follow": "none",
            "fields": {
                "title": { "locator": { "kind": "css", "selector": "h1" } },
                "price": { "locator": { "kind": "xpath", "selector": "//span[@class='price']" } },
                "name": { "locator": { "kind": "css", "selector": ".name" } },
            },
        },
    })
)]
#[case::a_url_alone(
    &["crawl", "start", "https://a.test/"],
    json!({
        "seeds": [{ "url": "https://a.test/", "label": "page" }],
        "extraction": { "formats": { "markdown": true } },
    })
)]
#[case::a_field_alone(
    &["crawl", "start", "https://a.test/", "--field", "title=h1", "--links", "sitemap"],
    json!({
        "seeds": [{ "url": "https://a.test/", "label": "page" }],
        "extraction": {
            "formats": {},
            "follow": "sitemap",
            "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } },
        },
    })
)]
fn crawl_starts_flags_give_its_seeds_and_extraction(
    #[case] arguments: &[&str],
    #[case] params: Value,
) {
    let call = asked(Product::Foxhound, arguments).unwrap();

    assert_eq!(call.params_value(), params);
}

const INPUT_LINES: &str =
    "https://b.test/\n\n{\"url\":\"https://c.test/\",\"label\":\"page\",\"priority\":2}\n";
const FILE_FIELDS: &str = r#"{"price":{"locator":{"kind":"css","selector":".price"},"fallbacks":[{"kind":"xpath","selector":"//b"}],"attribute":"data-price"},"title":{"locator":{"kind":"css","selector":"h2"}}}"#;

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the files the flags read"
)]
fn command_input(contents: &str) -> tempfile::TempPath {
    let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&path, contents).unwrap();
    path
}

fn fields_with_title_override() -> Value {
    json!({
        "price": {
            "locator": { "kind": "css", "selector": ".price" },
            "fallbacks": [{ "kind": "xpath", "selector": "//b" }],
            "attribute": "data-price",
        },
        "title": { "locator": { "kind": "css", "selector": "h1" } },
    })
}

/// `--seeds-file` adds a seed per line, a URL or a seed as JSON, after the
/// URLs; `--fields` reads named fields in the catalog's JSON form, a
/// locator ladder's `fallbacks` among it (issue 1972), which a
/// `--field` of the same name beats.
///
/// Covers: story:11-1132
#[test]
fn crawl_start_reads_seeds_and_fields_from_files() {
    let seeds = command_input(INPUT_LINES);
    let fields = command_input(FILE_FIELDS);

    let call = asked(
        Product::Foxhound,
        &[
            "crawl",
            "start",
            "https://a.test/",
            "--seeds-file",
            seeds.to_str().unwrap(),
            "--fields",
            fields.to_str().unwrap(),
            "--field",
            "title=h1",
        ],
    )
    .unwrap();

    let params = call.params_value();
    assert_eq!(
        (params["seeds"].clone(), params["extraction"].clone()),
        (
            json!([
                { "url": "https://a.test/", "label": "page" },
                { "url": "https://b.test/", "label": "page" },
                { "url": "https://c.test/", "label": "page", "priority": 2 },
            ]),
            json!({
                "formats": {},
                "fields": fields_with_title_override(),
            })
        )
    );
}

#[test]
fn batch_start_reads_inputs_and_field_overrides_with_replay_and_no_following() {
    let seeds = command_input(INPUT_LINES);
    let fields = command_input(FILE_FIELDS);

    let batch = asked(
        Product::Foxhound,
        &[
            "batch",
            "start",
            "--inputs-file",
            seeds.to_str().unwrap(),
            "--fields",
            fields.to_str().unwrap(),
            "--field",
            "title=h1",
            "--recording",
            "site.warc",
        ],
    )
    .unwrap()
    .params_value();

    assert_eq!(
        batch["inputs"],
        json!([
            { "url": "https://b.test/" },
            { "url": "https://c.test/", "label": "page", "priority": 2 },
        ])
    );
    assert_eq!(batch["extraction"]["formats"], json!({}));
    assert_eq!(batch["extraction"]["follow"], json!("none"));
    assert_eq!(batch["extraction"]["fields"], fields_with_title_override());
    assert_eq!(
        batch["recording"],
        json!({"mode": "replay", "path": "site.warc"})
    );
}

#[test]
fn crawl_read_keeps_field_overrides_and_replay_without_asking_for_formats() {
    let fields = command_input(FILE_FIELDS);

    let read = asked(
        Product::Foxhound,
        &[
            "crawl",
            "read",
            "https://a.test/",
            "--fields",
            fields.to_str().unwrap(),
            "--field",
            "title=h1",
            "--recording",
            "site.warc",
        ],
    )
    .unwrap()
    .params_value();

    assert_eq!(read["fields"], fields_with_title_override());
    assert!(read.get("formats").is_none());
    assert_eq!(
        read["recording"],
        json!({"mode": "replay", "path": "site.warc"})
    );
}

/// A seeds file whose seeds would pass the engine's message limit in
/// `crawl.start` leaves the seeds past half of it to `run.add_seeds`,
/// after the URLs given: no message carries every seed.
///
/// Covers: story:11-1132
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the seeds file the flag reads"
)]
fn a_seeds_file_past_half_the_message_limit_leaves_its_last_seeds_to_run_add_seeds() {
    let folder = tempfile::tempdir().unwrap();
    let seeds = folder.path().join("seeds.txt");
    let url = |n: usize| format!("https://a.test/{n}?{}", "q".repeat(1000));
    let lines: Vec<String> = (0..20_000).map(url).collect();
    std::fs::write(&seeds, lines.join("\n")).unwrap();

    let (params, flags) = crawl_start(&[
        "crawl",
        "start",
        "https://first.test/",
        "--seeds-file",
        seeds.to_str().unwrap(),
    ]);

    let started = params["seeds"].as_array().unwrap();
    let start_bytes = params["seeds"].to_string().len();
    let urls: Vec<&str> = started
        .iter()
        .chain(&flags.added)
        .map(|seed| seed["url"].as_str().unwrap())
        .collect();
    let mut expected = vec!["https://first.test/".to_owned()];
    expected.extend(lines);
    // Compared whole but shown short: the seeds hold 20 MB.
    assert_eq!(
        (
            start_bytes <= goodfetch_engine::framing::MAX_MESSAGE_BYTES / 2,
            !flags.added.is_empty(),
            urls == expected.iter().map(String::as_str).collect::<Vec<_>>(),
        ),
        (true, true, true),
        "{start_bytes} bytes in crawl.start, {} seeds left to run.add_seeds",
        flags.added.len()
    );
}

/// A seeds file within half the message limit goes whole into
/// `crawl.start`, which then leaves nothing to `run.add_seeds`.
///
/// Covers: story:11-1132
#[test]
fn a_small_seeds_list_goes_whole_into_crawl_start() {
    let (_, flags) = crawl_start(&["crawl", "start", "https://a.test/"]);

    assert_eq!(flags.added, Vec::<Value>::new());
}

/// What `crawl start` cannot read is a usage error before any engine call:
/// no seed, a format `page.formats` does not take, a `--links` value
/// `extraction.follow` does not take, a field with no name or locator, and
/// `--require-verified` without `--follow`.
///
/// Covers: story:11-1132
#[rstest]
#[case::no_seed(&["crawl", "start", "--format", "markdown"], ErrorKind::MissingRequiredArgument)]
#[case::unknown_format(&["crawl", "start", "https://a.test/", "--format", "pdf"], ErrorKind::InvalidValue)]
#[case::unknown_links(&["crawl", "start", "https://a.test/", "--links", "everywhere"], ErrorKind::InvalidValue)]
#[case::field_without_a_locator(&["crawl", "start", "https://a.test/", "--field", "title"], ErrorKind::ValueValidation)]
#[case::field_without_a_name(&["crawl", "start", "https://a.test/", "--field", "=h1"], ErrorKind::ValueValidation)]
#[case::require_verified_without_follow(&["crawl", "start", "https://a.test/", "--require-verified"], ErrorKind::MissingRequiredArgument)]
fn crawl_start_refuses_what_it_cannot_read(#[case] arguments: &[&str], #[case] kind: ErrorKind) {
    let refused = asked(Product::Foxhound, arguments).err().unwrap();

    assert_eq!(refused.kind(), kind, "{refused}");
}

/// `crawl start` takes `--follow`, and under it `--require-verified`.
///
/// Covers: story:11-1132
#[rstest]
#[case::not_followed(&["crawl", "start", "https://a.test/"], (false, false))]
#[case::followed(&["crawl", "start", "https://a.test/", "--follow"], (true, false))]
#[case::verified(
    &["crawl", "start", "https://a.test/", "--follow", "--require-verified"],
    (true, true)
)]
fn crawl_start_follows_its_run_under_follow(
    #[case] arguments: &[&str],
    #[case] expected: (bool, bool),
) {
    let (_, flags) = crawl_start(arguments);

    assert_eq!((flags.follow, flags.require_verified), expected);
}

fn listing_declaration() -> tempfile::TempPath {
    command_input(
        &json!({
            "seeds": [{ "url": "https://a.test/catalog", "label": "listing" }],
            "labels": [{ "name": "listing" }],
            "datasets": [{ "name": "products" }],
        })
        .to_string(),
    )
}

/// `--declaration <file>` reads a `CrawlDeclaration` JSON object from a file
/// without emitting an `extraction` param; when no CLI URL or `--seeds-file`
/// is given, the declaration's own `seeds` populate `crawl.start`'s `seeds`
/// without duplicating them in `declaration`.
///
/// Covers: story:11-1069
#[test]
fn crawl_start_reads_a_declaration_from_a_file() {
    let declaration_file = listing_declaration();
    let seeds_file = command_input("{\"url\":\"https://a.test/extra\",\"label\":\"listing\"}\n");

    let from_declaration = asked(
        Product::Foxhound,
        &[
            "crawl",
            "start",
            "--declaration",
            declaration_file.to_str().unwrap(),
        ],
    )
    .unwrap();
    let with_seeds_file = asked(
        Product::Foxhound,
        &[
            "crawl",
            "start",
            "--declaration",
            declaration_file.to_str().unwrap(),
            "--seeds-file",
            seeds_file.to_str().unwrap(),
        ],
    )
    .unwrap();

    let from_declaration = from_declaration.params_value();
    let with_seeds_file = with_seeds_file.params_value();
    assert_eq!(
        (
            from_declaration.get("extraction").cloned(),
            from_declaration["seeds"].clone(),
            from_declaration["declaration"].clone(),
            with_seeds_file.get("extraction").cloned(),
            with_seeds_file["seeds"].clone(),
            with_seeds_file["declaration"]["seeds"].clone(),
        ),
        (
            None,
            json!([{ "url": "https://a.test/catalog", "label": "listing" }]),
            json!({
                "labels": [{ "name": "listing" }],
                "datasets": [{ "name": "products" }],
            }),
            None,
            json!([{ "url": "https://a.test/extra", "label": "listing" }]),
            json!([{ "url": "https://a.test/catalog", "label": "listing" }]),
        )
    );
}

#[test]
fn crawl_start_sends_markdown_extraction_beside_a_declaration_for_an_empty_fields_file() {
    let declaration_file = listing_declaration();
    let fields = command_input("{}");

    let both = asked(
        Product::Foxhound,
        &[
            "crawl",
            "start",
            "--declaration",
            declaration_file.to_str().unwrap(),
            "--fields",
            fields.to_str().unwrap(),
        ],
    )
    .unwrap()
    .params_value();

    assert_eq!(
        both["declaration"],
        json!({
            "labels": [{ "name": "listing" }],
            "datasets": [{ "name": "products" }],
        })
    );
    assert_eq!(both["extraction"], json!({"formats": {"markdown": true}}));
}

/// Naming `--declaration` alongside `--format`, `--field`, `--fields` or
/// `--links` sends both `declaration` and `extraction` to `crawl.start`, so
/// the engine refuses the start with `setting_invalid`.
///
/// Covers: story:11-1069
#[rstest]
#[case::with_format(&["--format", "markdown"])]
#[case::with_field(&["--field", "title=h1"])]
#[case::with_links(&["--links", "none"])]
fn crawl_start_sends_both_declaration_and_extraction_when_extraction_flags_are_given(
    #[case] extra: &[&str],
) {
    let folder = tempfile::tempdir().unwrap();
    let declaration_file = folder.path().join("declaration.json");
    #[expect(
        clippy::disallowed_methods,
        reason = "the test writes the declaration file the flag reads"
    )]
    std::fs::write(
        &declaration_file,
        json!({
            "seeds": [{ "url": "https://a.test/catalog", "label": "listing" }],
            "labels": [{ "name": "listing" }],
        })
        .to_string(),
    )
    .unwrap();
    let mut arguments = vec![
        "crawl",
        "start",
        "--declaration",
        declaration_file.to_str().unwrap(),
    ];
    arguments.extend_from_slice(extra);

    let call = asked(Product::Foxhound, &arguments).unwrap();

    let params = call.params_value();
    assert!(
        params.get("declaration").is_some() && params.get("extraction").is_some(),
        "{params:?}",
    );
}

/// A `--declaration` file that cannot be read or is not a JSON object fails
/// command-line validation before any engine starts.
///
/// Covers: story:11-1069
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test writes an invalid declaration file for the flag to refuse"
)]
fn crawl_start_refuses_a_declaration_that_is_not_a_json_object() {
    let folder = tempfile::tempdir().unwrap();
    let bad = folder.path().join("bad.json");
    std::fs::write(&bad, "[1, 2, 3]").unwrap();

    let refused = asked(
        Product::Foxhound,
        &["crawl", "start", "--declaration", bad.to_str().unwrap()],
    )
    .err()
    .unwrap();

    assert_eq!(refused.kind(), ErrorKind::ValueValidation, "{refused}");
}

/// `run export` takes the Dataset as its second positional argument, after
/// the Run ID, and needs `--out`.
///
/// Covers: story:11-1132
#[rstest]
#[case::to_standard_output(
    &["run", "export", "r1", "pages", "--format", "jsonl", "--out", "-"],
    Ok(json!({ "run_id": "r1", "dataset": "pages", "format": "jsonl" }))
)]
#[case::compressed(
    &["run", "export", "r1", "pages", "--format", "csv", "--compression", "zstd", "--out", "pages.csv.zst"],
    Ok(json!({ "run_id": "r1", "dataset": "pages", "format": "csv", "compression": "zstd" }))
)]
#[case::without_out(
    &["run", "export", "r1", "pages", "--format", "jsonl"],
    Err(ErrorKind::MissingRequiredArgument)
)]
#[case::without_a_dataset(
    &["run", "export", "r1", "--format", "jsonl", "--out", "-"],
    Err(ErrorKind::MissingRequiredArgument)
)]
fn run_export_takes_its_dataset_second_and_out(
    #[case] arguments: &[&str],
    #[case] expected: Result<Value, ErrorKind>,
) {
    let asked = asked(Product::Foxhound, arguments);

    assert_eq!(
        asked
            .map(|call| call.params_value())
            .map_err(|refused| refused.kind()),
        expected
    );
}

/// A start builds no group's commands, Foxhound's own among them: clap
/// builds them only for the group it parses or shows help for, so
/// `--version` and every command skip building the rest of the tree (ADR
/// 0071's startup figure).
#[test]
fn a_start_builds_no_command_of_any_group() {
    let (command_line, _) = command_line(Product::Foxhound);

    let built: Vec<(&str, Vec<&str>)> = command_line
        .get_subcommands()
        .map(|group| {
            let commands: Vec<&str> = group.get_subcommands().map(Command::get_name).collect();
            (group.get_name(), commands)
        })
        .filter(|(_, commands)| !commands.is_empty())
        .collect();

    assert_eq!(built, Vec::<(&str, Vec<&str>)>::new());
}

/// Every option a skill Foxhound's executable carries names, in an example
/// or in its prose, is an option of the command it names.
/// Covers: story:11-237
#[test]
fn every_option_a_skill_names_is_one_of_its_command() {
    let command = command(Product::Foxhound, COMMANDS);

    let unknown: Vec<(&str, Vec<String>)> = SKILLS
        .files()
        .iter()
        .filter(|file| {
            std::path::Path::new(file.path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        })
        .map(|file| {
            let text = std::str::from_utf8(file.contents).expect("a skill's text is UTF-8");
            (file.path, unknown_options(&command, text))
        })
        .collect();

    assert!(
        unknown
            .iter()
            .any(|(path, _)| *path == "goodfetch-foxhound-cli/SKILL.md"),
        "the skills reach the command-line skill: {unknown:?}"
    );
    assert_eq!(
        unknown
            .into_iter()
            .filter(|(_, options)| !options.is_empty())
            .collect::<Vec<_>>(),
        Vec::new()
    );
}

/// Story 4-31: no flag of Foxhound's executable turns certificate
/// verification off, those of `crawl start` and `run export`, the commands
/// it writes by hand, among them. No flag reads a variable either: clap's
/// `env` feature is off.
/// Covers: story:4-31
#[test]
fn no_flag_switches_certificate_verification_off() {
    let flags = long_flags(&command(Product::Foxhound, COMMANDS));

    assert_eq!(
        (
            flags.iter().any(|flag| flag == "links"),
            flags.iter().any(|flag| flag == "out"),
        ),
        (true, true),
        "the enumeration reaches `crawl start`'s and `run export`'s flags"
    );
    assert_eq!(
        certificate_verification_switches(&flags),
        Vec::<String>::new()
    );
}

/// Whether Foxhound's help `foxhounds` of the command path `path` shows
/// Collie's help `collies` unchanged: each line of Collie's, in its order,
/// its executable's name aside, and between them only the lines of a
/// group's listing that name one of Foxhound's own commands of the group
/// (`foxhound_names::COMMANDS`).
fn shows_unchanged(collies: &str, foxhounds: &str, path: &[String]) -> bool {
    // A group's list aligns its commands' help to its longest name, so a
    // line is compared with its runs of spaces as one.
    let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let foxhounds_own = |line: &String| {
        line.split(' ').next().is_some_and(|name| {
            let command = path
                .iter()
                .map(String::as_str)
                .chain([name])
                .collect::<Vec<_>>()
                .join(".");
            foxhound_names::COMMANDS.contains(&command.as_str())
        })
    };
    let theirs: Vec<String> = foxhounds
        .replace("goodfetch-foxhound", "goodfetch-collie")
        .lines()
        .map(words)
        .filter(|line| !foxhounds_own(line))
        .collect();
    let ours: Vec<String> = collies.lines().map(words).collect();
    theirs == ours
}

/// The containment check refuses a line Foxhound's help adds to a command
/// Collie carries, such as an option of `run start` only Foxhound's
/// executable has.
#[test]
fn the_containment_check_refuses_an_option_line_foxhound_adds_to_a_command_collie_carries() {
    let (collie, foxhound) = (
        command(Product::Collie, OwnCommands::COLLIE),
        command(Product::Foxhound, COMMANDS),
    );
    let path = ["run".to_owned(), "start".to_owned()];
    let foxhounds = command_help(&foxhound, &path);
    let planted = foxhounds.replacen(
        "Options:\n",
        "Options:\n      --extra  An option only Foxhound's executable has\n",
        1,
    );
    assert_ne!(planted, foxhounds, "the plant is in Foxhound's help");

    assert!(!shows_unchanged(
        &command_help(&collie, &path),
        &planted,
        &path
    ));
}

/// The containment check (ADRs 0090 and 0094): Foxhound's executable
/// carries every command of Collie's unchanged, so each command path of
/// Collie's renders the same help in Foxhound's, its executable's name
/// aside, a group's listing Foxhound's own commands beside Collie's (`run
/// outcomes` in `run`); the snapshot is Foxhound's whole help tree.
///
/// Covers: story:11-1130
#[test]
fn foxhounds_help_shows_each_command_collies_carries_unchanged() {
    let (collie, foxhound) = (
        command(Product::Collie, OwnCommands::COLLIE),
        command(Product::Foxhound, COMMANDS),
    );

    let changed: Vec<String> = command_paths(&collie)
        .into_iter()
        .filter(|path| {
            !shows_unchanged(
                &command_help(&collie, path),
                &command_help(&foxhound, path),
                path,
            )
        })
        .map(|path| path.join(" "))
        .collect();

    assert_eq!(changed, Vec::<String>::new());
    let tree = std::iter::once(Vec::new())
        .chain(command_paths(&foxhound))
        .fold(String::new(), |mut tree, path| {
            let words: Vec<&str> = std::iter::once("goodfetch-foxhound")
                .chain(path.iter().map(String::as_str))
                .chain(std::iter::once("--help"))
                .collect();
            let _ = writeln!(
                tree,
                "$ {}\n{}",
                words.join(" "),
                command_help(&foxhound, &path)
            );
            tree
        });
    insta::assert_snapshot!("help_tree_foxhound", tree);
}

/// `--recording` refuses empty text and malformed JSON objects at the CLI
/// boundary rather than silently coercing them into replay WARC paths
/// (ADR 0105, #1024).
#[rstest]
#[case::empty("")]
#[case::whitespace("   ")]
#[case::malformed_json(r#"{"mode":"record","path":"out.warc""#)]
fn crawl_start_recording_rejects_empty_and_malformed_json(#[case] raw: &str) {
    let refused = asked(
        Product::Foxhound,
        &[
            "crawl",
            "start",
            "https://example.test/",
            "--recording",
            raw,
        ],
    )
    .err()
    .unwrap();

    assert_eq!(refused.kind(), ErrorKind::ValueValidation);
}

/// `resolve_recording_path` resolves relative `recording.path` values against
/// the caller's working directory for Daemon compatibility, while leaving an
/// empty path untouched for engine validation to reject and an absolute path
/// unchanged (ADR 0105, #1024).
#[test]
fn resolve_recording_path_resolves_relative_and_leaves_empty_and_absolute_untouched() {
    let cwd = std::env::current_dir().unwrap();

    let mut relative = serde_json::Map::from_iter([(
        "recording".to_owned(),
        json!({ "mode": "replay", "path": "fixtures/site.warc" }),
    )]);
    super::input::resolve_recording_path(&mut relative);
    assert_eq!(
        relative["recording"]["path"],
        json!(cwd.join("fixtures/site.warc").to_string_lossy().as_ref())
    );

    let mut empty = serde_json::Map::from_iter([(
        "recording".to_owned(),
        json!({ "mode": "replay", "path": "" }),
    )]);
    super::input::resolve_recording_path(&mut empty);
    assert_eq!(empty["recording"]["path"], json!(""));

    let absolute_path = cwd.join("absolute.warc");
    let mut absolute = serde_json::Map::from_iter([(
        "recording".to_owned(),
        json!({ "mode": "replay", "path": absolute_path.to_string_lossy() }),
    )]);
    super::input::resolve_recording_path(&mut absolute);
    assert_eq!(
        absolute["recording"]["path"],
        json!(absolute_path.to_string_lossy().as_ref())
    );
}

#[test]
fn standalone_read_and_map_settings_match_crawl_commands() {
    let cli = command(Product::Foxhound, COMMANDS);
    let read_matches = cli
        .clone()
        .try_get_matches_from([
            "goodfetch-foxhound",
            "read",
            "https://example.test/",
            "--set",
            "timeout.run=45s",
            "--set",
            "plugins.alpha.settings.mode=fast",
        ])
        .unwrap();
    let (_, read_sub) = read_matches.subcommand().unwrap();
    let standalone_read = Value::Object(super::read::standalone_params(read_sub));
    let crawl_read = asked(
        Product::Foxhound,
        &[
            "crawl",
            "read",
            "https://example.test/",
            "--set",
            "timeout.run=45s",
            "--set",
            "plugins.alpha.settings.mode=fast",
        ],
    )
    .unwrap()
    .params_value();
    assert_eq!(standalone_read, crawl_read);
    assert_eq!(standalone_read["settings"]["timeout.run"], json!(45_000));

    let nested_file = command_input(
        &json!({
            "timeout": { "run": "45s" },
            "run_state": { "durability": "off", "memory": { "budget": 0 } },
        })
        .to_string(),
    );
    let map_matches = cli
        .try_get_matches_from([
            "goodfetch-foxhound",
            "map",
            "https://example.test/",
            "--settings",
            nested_file.to_str().unwrap(),
        ])
        .unwrap();
    let (_, map_sub) = map_matches.subcommand().unwrap();
    let standalone_map = Value::Object(super::map::standalone_params(map_sub));
    let crawl_map = asked(
        Product::Foxhound,
        &[
            "crawl",
            "map",
            "https://example.test/",
            "--settings",
            nested_file.to_str().unwrap(),
        ],
    )
    .unwrap()
    .params_value();
    assert_eq!(standalone_map, crawl_map);
    assert_eq!(
        standalone_map["settings"],
        json!({
            "timeout.run": 45_000,
            "run_state.durability": "off",
            "run_state.memory.budget": 0,
        })
    );
}
