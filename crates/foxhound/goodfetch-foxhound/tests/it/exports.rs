//! The Export cases of the Response decoding, Dataset and Record, and File
//! saving conformance cases on Foxhound's executable over stdio (spec
//! #582's seam: the protocol; ADRs 0073, 0103, 0116, 0119 and 0122):
//! `run.export` writes a Dataset's Records committed when the call is made,
//! in number order, as JSON or JSONL in UTF-8 with no BOM, characters as
//! themselves and each value as committed, so the Unicode record
//! round-trips byte for byte; `export.save_as` writes at the program's path
//! and `export.stream` sends the committed file; and an XLSX Export past what
//! a sheet holds fails with `sheet_capacity_exceeded` and leaves no file.
//! The kill-during-next-call, full-tmpfs, critical-storage, and logged-in
//! browser export tests live in `foxhound_heavy`.
//! Exports and Records read under `TZ=Pacific/Chatham` and
//! `LANG=tr_TR.UTF-8` are byte-identical to those read under the host's.
#![expect(
    clippy::disallowed_methods,
    reason = "a test reads the files the engine wrote, outside any async worker"
)]

use std::path::{Path, PathBuf};

use goodfetch_test_client::Attached;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{DISPATCH_TARGET, TestEnv, unicode_record};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::site::Site;

/// The shared Unicode record as one Record's value: each field's text
/// under its name.
pub(crate) fn unicode_value() -> Value {
    Value::Object(
        unicode_record()
            .fields
            .into_iter()
            .map(|field| (field.name, Value::String(field.text)))
            .collect::<Map<_, _>>(),
    )
}

/// The Record of `books` that the crawl request of `page` commits.
pub(crate) fn book(page: u64) -> Value {
    json!({ "page": page, "title": format!("Café {page}") })
}

/// Starts a crawl `run_id` of `pages` seeds, one request at a time,
/// declaring `books`.
pub(crate) fn crawl((engine, site): (&mut Attached, &Site), run_id: &str, pages: u64) {
    crawl_with((engine, site), run_id, pages, json!({}));
}

/// [`crawl`] with `settings`, its handler's concurrency set to 1.
fn crawl_with(
    (engine, site): (&mut Attached, &Site),
    run_id: &str,
    pages: u64,
    mut settings: Value,
) {
    settings["crawl"]["handler"] = json!({ "concurrency": 1 });
    settings["politeness"] = json!({ "domain": { "delay": 0 } });
    let seeds: Vec<Value> = (1..=pages)
        .map(|page| json!({ "url": site.page(&format!("/{page}")), "label": "page" }))
        .collect();
    let started = engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "datasets": [{ "name": "books" }],
            "settings": settings,
            "labels": { "page": {} },
        }),
        &mut |_| None,
    );
    assert_eq!(started["result"]["run_id"], json!(run_id), "{started}");
}

/// The page number of the crawl request `params` hands the handler.
fn page_of(params: &Value) -> u64 {
    let url = params["crawl_request"]["url"].as_str().unwrap();
    url.rsplit('/').next().unwrap().parse().unwrap()
}

/// Finishes `run_id`, each request answered by pushing `record(page)`.
pub(crate) fn finish(engine: &mut Attached, run_id: &str, record: impl Fn(u64) -> Value) {
    finish_sending(engine, run_id, |page| record(page).to_string());
}

/// [`finish`], each request's handler pushing the Record whose JSON text is
/// `record(page)` via `crawl_request.push`, sent as written so its fields keep
/// their order.
fn finish_sending(engine: &mut Attached, run_id: &str, record: impl Fn(u64) -> String) {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "finish", "method": "run.finish", "params": { "run_id": run_id },
    }));
    // Each push sent, by its ID, and the ID of the request it answers for.
    let (mut pushes, mut sent) = (Map::new(), 0);
    loop {
        let message = engine.next().expect("the engine closed before replying");
        if message["method"] == "crawl_request.handle" {
            let (id, params) = (&message["id"], &message["params"]);
            let data = record(page_of(params));
            let push = format!("push-{sent}");
            sent += 1;
            engine.send_text(&format!(
                r#"{{"jsonrpc":"2.0","id":"{push}","method":"crawl_request.push","params":{{"run_id":{},"crawl_request_id":{},"lease_epoch":{},"dataset":"books","records":[{data}]}}}}"#,
                params["run_id"], params["crawl_request"]["id"], params["lease_epoch"]
            ));
            pushes.insert(push, id.clone());
        } else if let Some(handled) = message["id"].as_str().and_then(|id| pushes.remove(id)) {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({ "jsonrpc": "2.0", "id": handled, "result": {} }));
        } else if message["id"] == "finish" {
            assert_eq!(
                message["result"]["lifecycle"],
                json!("finished"),
                "{message}"
            );
            return;
        }
    }
}

/// `run.export`'s reply for `books` of `run_id` in `format`.
pub(crate) fn export(engine: &mut Attached, run_id: &str, format: &str) -> Value {
    engine.call(
        "export",
        "run.export",
        &json!({ "run_id": run_id, "dataset": "books", "format": format }),
        &mut |_| None,
    )
}

/// Saves the Export `export_id` at `path` and answers the reply.
pub(crate) fn save_as(engine: &mut Attached, export_id: &Value, path: &Path) -> Value {
    engine.call(
        "save",
        "export.save_as",
        &json!({ "export_id": export_id, "path": path }),
        &mut |_| None,
    )
}

/// The bytes of the Export `export_id` as `export.stream` sends them, and
/// its reply.
fn streamed(engine: &mut Attached, export_id: &Value) -> (Vec<u8>, Value) {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "stream", "method": "export.stream",
        "params": { "export_id": export_id },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "stream", "credits": 1000 },
    }));
    let mut bytes = Vec::new();
    loop {
        let message = engine.next().expect("the engine closed");
        if message["method"] == "$/chunk" {
            assert_eq!(
                message["params"]["offset"].as_u64().unwrap(),
                u64::try_from(bytes.len()).unwrap()
            );
            bytes.extend(
                data_encoding::BASE64
                    .decode(message["params"]["data"].as_str().unwrap().as_bytes())
                    .unwrap(),
            );
        } else if message["id"] == "stream" {
            return (bytes, message);
        }
    }
}

/// The Records of `books` of `run_id` as `run.records` reads them, each
/// committed time checked as UTC and left out.
fn records(engine: &mut Attached, run_id: &str) -> Vec<Value> {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "records", "method": "run.records",
        "params": { "run_id": run_id, "dataset": "books" },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "records", "credits": 1000 },
    }));
    let mut read = Vec::new();
    loop {
        let message = engine.next().expect("the engine closed");
        if message["method"] == "$/record" {
            let mut record = message["params"]["record"].clone();
            let committed_at = record
                .as_object_mut()
                .unwrap()
                .remove("committed_at")
                .unwrap();
            assert!(
                committed_at.as_str().is_some_and(|at| at.ends_with('Z')),
                "{committed_at}"
            );
            read.push(record);
        } else if message["id"] == "records" {
            return read;
        }
    }
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The Run folder of `run_id` in the test's home.
pub(crate) fn run_folder(env: &TestEnv, run_id: &str) -> PathBuf {
    HomeLayout::of(env.home()).run_folder(run_id)
}

/// The names in `folder`, sorted, none when it does not exist.
pub(crate) fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A JSON and a JSONL Export of a Dataset holding the Unicode record are
/// UTF-8 with no BOM, write `é` as itself rather than `é`, and hold
/// each Record's value as committed, in number order: the Unicode record's
/// every field round-trips byte for byte. Each Export answers its Record
/// count, its last number, its size and its SHA-256, which the file
/// `export.save_as` writes and the bytes `export.stream` sends match.
///
/// Covers: `story:6-277`, `operation:run.export`, `operation:export.save_as`, `operation:export.stream`, `format:export`
#[test]
fn json_and_jsonl_exports_are_utf_8_with_no_bom_and_hold_each_value_as_committed() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "unicode", 3);
    finish(&mut engine, "unicode", |page| {
        if page == 2 {
            unicode_value()
        } else {
            book(page)
        }
    });
    let json = export(&mut engine, "unicode", "json");
    let jsonl = export(&mut engine, "unicode", "jsonl");
    let saved_to = env.home().join("saved").join("books.json");
    let saved = save_as(&mut engine, &json["result"]["export_id"], &saved_to);
    let (sent, stream_reply) = streamed(&mut engine, &jsonl["result"]["export_id"]);
    assert!(engine.finished());

    let file = std::fs::read(&saved_to).unwrap();
    let text = String::from_utf8(file.clone()).unwrap();
    let lines = String::from_utf8(sent.clone()).unwrap();
    let parsed: Vec<Value> = serde_json::from_str(&text).unwrap();
    let parsed_lines: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let described = |reply: &Value, bytes: &[u8]| {
        (
            reply["result"]["records"].clone(),
            reply["result"]["last_number"].clone(),
            reply["result"]["size"].as_u64() == Some(u64::try_from(bytes.len()).unwrap()),
            reply["result"]["sha256"].as_str() == Some(sha256(bytes).as_str()),
        )
    };
    let expected = vec![book(1), unicode_value(), book(3)];
    assert_eq!(
        (
            (
                file.starts_with(b"\xEF\xBB\xBF"),
                sent.starts_with(b"\xEF\xBB\xBF")
            ),
            (text.contains("Café 1"), text.contains("\\u00e9")),
            text.starts_with(r#"[{"page":1,"title":"Café 1"},"#),
            lines.ends_with("{\"page\":3,\"title\":\"Café 3\"}\n"),
            (&parsed, &parsed_lines),
            (described(&json, &file), described(&jsonl, &sent)),
            (&saved["result"]["written"], &saved["result"]["sha256"]),
            &stream_reply["result"]["sha256"],
        ),
        (
            (false, false),
            (true, false),
            true,
            true,
            (&expected, &expected),
            (
                (json!(3), json!(3), true, true),
                (json!(3), json!(3), true, true)
            ),
            (&json!(true), &json["result"]["sha256"]),
            &jsonl["result"]["sha256"],
        )
    );
}

/// The next crawl request the engine hands the handler, other messages
/// dropped.
fn next_request(engine: &mut Attached) -> Value {
    loop {
        let message = engine.next().expect("the engine closed");
        if message["method"] == "crawl_request.handle" {
            return message;
        }
    }
}

/// Answers the crawl request `request` by pushing its page's book via
/// `crawl_request.push` and replying `{}`.
fn answer(engine: &mut Attached, request: &Value) {
    let params = &request["params"];
    let push_id = format!("push-book-{}", params["crawl_request"]["id"]);
    let mut ignored = Vec::new();
    crate::site::push_and_reply(
        engine,
        request,
        &push_id,
        "books",
        book(page_of(params)),
        &mut ignored,
    );
}

/// The values of a JSONL Export's `bytes`, in order.
fn lines_of(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// An Export holds the Records committed when the call is made, in number
/// order: one made while the Run is live, two Records committed and the
/// third request held by its handler, holds those two; the third,
/// committed after it, is in the Export made once the Run finished.
///
/// Covers: `story:6-277`, `operation:run.export`
#[test]
fn an_export_holds_the_records_committed_when_the_call_is_made_in_number_order() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    // At `full` each answered request's Record is committed as it ends: at
    // `batch` a reader sees it only once its batch is written (ADR 0142).
    crawl_with(
        (&mut engine, &site),
        "live",
        3,
        json!({ "run_state": { "durability": "full" } }),
    );
    for _ in 0..2 {
        let request = next_request(&mut engine);
        answer(&mut engine, &request);
    }
    let held = next_request(&mut engine);
    let while_live = export(&mut engine, "live", "jsonl");
    answer(&mut engine, &held);
    finish(&mut engine, "live", book);
    let after = export(&mut engine, "live", "jsonl");
    let live_bytes = streamed(&mut engine, &while_live["result"]["export_id"]).0;
    let after_bytes = streamed(&mut engine, &after["result"]["export_id"]).0;
    assert!(engine.finished());

    assert_eq!(
        (
            (
                &while_live["result"]["records"],
                &while_live["result"]["last_number"]
            ),
            lines_of(&live_bytes),
            (&after["result"]["records"], &after["result"]["last_number"]),
            lines_of(&after_bytes),
        ),
        (
            (&json!(2), &json!(2)),
            vec![book(1), book(2)],
            (&json!(3), &json!(3)),
            vec![book(1), book(2), book(3)],
        )
    );
}

/// An Export carries the run epoch of the Run's state it was written from:
/// a crawl resumed after its engine was killed writes under run epoch 2,
/// which its answer, its ID and its kept file's folder carry, and which
/// `export.save_as` and `export.stream` answer too, so a destination that
/// compares and sets can refuse a fenced copy's Export (ADR 0003).
///
/// Covers: `story:3-43`, `operation:run.export`, `operation:export.save_as`, `operation:export.stream`
#[test]
fn an_export_carries_the_run_epoch_of_the_state_it_was_written_from() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut killed = site.engine(&env);
    crawl((&mut killed, &site), "resumed", 2);
    killed.kill();
    let mut engine = site.engine(&env);
    let resumed = engine.call(
        "resume",
        "run.resume",
        &json!({ "run_id": "resumed" }),
        &mut |_| None,
    );
    finish(&mut engine, "resumed", book);
    let exported = export(&mut engine, "resumed", "jsonl");
    let saved = save_as(
        &mut engine,
        &exported["result"]["export_id"],
        &env.home().join("books.jsonl"),
    );
    let (_, sent) = streamed(&mut engine, &exported["result"]["export_id"]);
    assert!(engine.finished());

    let sha256 = exported["result"]["sha256"].as_str().unwrap().to_owned();
    let exports = run_folder(&env, "resumed").join("exports");
    assert_eq!(
        (
            &resumed["result"]["started_as"],
            &exported["result"]["records"],
            &exported["result"]["run_epoch"],
            &exported["result"]["export_id"],
            (&saved["result"]["run_epoch"], &sent["result"]["run_epoch"]),
            (names_in(&exports), names_in(&exports.join("2"))),
        ),
        (
            &json!("resumed"),
            &json!(2),
            &json!(2),
            &json!(format!("resumed.export-2-{sha256}")),
            (&json!(2), &json!(2)),
            (vec!["2".to_owned()], vec![sha256]),
        )
    );
}

/// An Export the engine answered stays in the test's exercise record when
/// the engine is killed next, whatever its log kept: this engine's log
/// keeps nothing (`log.output = "none"`), the worst a kill leaves of the
/// lines its log writer's thread had not written yet (ADR 0122, #1779). The
/// record holds each call the Client read answered, in its order.
///
/// Covers: `operation:run.export`
#[test]
fn an_export_answered_before_the_engine_is_killed_stays_in_the_tests_exercise_record() {
    let env = TestEnv::new();
    env.user_configuration("log.output = \"none\"");
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "killed", 1);
    finish(&mut engine, "killed", book);
    let exported = export(&mut engine, "killed", "jsonl");
    engine.kill();

    let dispatched: Vec<Value> = env
        .exercise_lines()
        .into_iter()
        .filter(|line| line["target"] == DISPATCH_TARGET)
        .map(|line| line["fields"]["method"].clone())
        .collect();
    assert_eq!(
        (&exported["result"]["records"], dispatched),
        (
            &json!(1),
            vec![
                json!("hello"),
                json!("crawl.start"),
                json!("crawl_request.push"),
                json!("run.finish"),
                json!("run.export")
            ]
        )
    );
}

/// An Export of a Dataset the crawl does not declare fails with
/// `dataset_unknown`, and a save of an Export ID no engine answered with
/// `invalid_params`.
///
/// Covers: `operation:run.export`, `operation:export.save_as`, `error:dataset_unknown`
#[test]
fn an_export_of_a_dataset_the_crawl_does_not_declare_fails_with_dataset_unknown() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "declared", 1);
    finish(&mut engine, "declared", book);
    let unknown = engine.call(
        "unknown",
        "run.export",
        &json!({ "run_id": "declared", "dataset": "pages", "format": "json" }),
        &mut |_| None,
    );
    let named = format!("declared.export-1-{}", "0".repeat(64));
    let no_export = save_as(&mut engine, &json!(named), &env.home().join("x.json"));
    assert!(engine.finished());

    assert_eq!(
        (
            &unknown["error"]["data"]["code"],
            &unknown["error"]["data"]["declared"],
            &no_export["error"]["code"],
        ),
        (&json!("dataset_unknown"), &json!(["books"]), &json!(-32602))
    );
}

/// What one host's crawl gives: its JSON and JSONL Exports' bytes and its
/// Records as `run.records` reads them.
fn crawled_on(env: &TestEnv, site: &Site) -> (Vec<u8>, Vec<u8>, Vec<Value>) {
    let mut engine = site.engine(env);
    crawl((&mut engine, site), "hosted", 3);
    finish(&mut engine, "hosted", |page| {
        if page == 2 {
            unicode_value()
        } else {
            book(page)
        }
    });
    let json = export(&mut engine, "hosted", "json");
    let jsonl = export(&mut engine, "hosted", "jsonl");
    assert_eq!(
        (&json["result"]["records"], &jsonl["result"]["records"]),
        (&json!(3), &json!(3)),
        "{json} {jsonl}"
    );
    let json = streamed(&mut engine, &json["result"]["export_id"]).0;
    let jsonl = streamed(&mut engine, &jsonl["result"]["export_id"]).0;
    let read = records(&mut engine, "hosted");
    assert!(engine.finished());
    (json, jsonl, read)
}

/// Exports and Records never depend on the host's time zone or locale
/// (ADR 0073): a crawl run under `TZ=Pacific/Chatham` and
/// `LANG=tr_TR.UTF-8` gives the same Export bytes and the same Records,
/// each committed time in UTC, as the same crawl under the host's own.
///
/// Covers: `story:6-277`, `operation:run.export`, `operation:run.records`
#[test]
fn exports_and_records_under_another_time_zone_and_locale_are_byte_identical() {
    let host = TestEnv::new();
    let elsewhere = TestEnv::new()
        .with_time_zone("Pacific/Chatham")
        .unwrap()
        .with_locale("tr-TR")
        .unwrap();

    let site = Site::start(&host);

    let on_host = crawled_on(&host, &site);
    let on_elsewhere = crawled_on(&elsewhere, &site);

    assert_eq!(on_elsewhere, on_host);
}

/// `run.export`'s reply for `books` of `run_id` in `format`, under the
/// run layer `settings`.
pub(crate) fn export_under(
    engine: &mut Attached,
    run_id: &str,
    format: &str,
    settings: &Value,
) -> Value {
    engine.call(
        "export",
        "run.export",
        &json!({ "run_id": run_id, "dataset": "books", "format": format, "settings": settings }),
        &mut |_| None,
    )
}

/// The bytes of the Export `reply` answered, saved by `export.save_as` in
/// the test's home as `name`.
pub(crate) fn saved(engine: &mut Attached, env: &TestEnv, reply: &Value, name: &str) -> Vec<u8> {
    let path = env.home().join("saved").join(name);
    let saved = save_as(engine, &reply["result"]["export_id"], &path);
    assert_eq!(saved["result"]["written"], json!(true), "{reply} {saved}");
    std::fs::read(path).unwrap()
}

/// The rows a CSV reader reads from `bytes`, its header row first.
pub(crate) fn csv_rows(bytes: &[u8], delimiter: u8) -> Vec<Vec<String>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delimiter)
        .from_reader(bytes)
        .records()
        .map(|record| record.unwrap().iter().map(str::to_owned).collect())
        .collect()
}

/// The text of the ZIP entry `name` in `archive`.
pub(crate) fn entry(archive: &mut zip::ZipArchive<std::io::Cursor<Vec<u8>>>, name: &str) -> String {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut archive.by_name(name).unwrap(), &mut text).unwrap();
    text
}

/// The value of `element`'s attribute `name`, unescaped.
pub(crate) fn attribute(
    element: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
) -> Option<String> {
    element
        .attributes()
        .map(Result::unwrap)
        .find(|attribute| attribute.key.as_ref() == name)
        .map(|attribute| {
            attribute
                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                .unwrap()
                .into_owned()
        })
}

/// The column index of a cell reference such as `AB12`, from 0.
pub(crate) fn column_of(reference: &str) -> usize {
    reference
        .bytes()
        .take_while(u8::is_ascii_uppercase)
        .fold(0, |index, letter| {
            index * 26 + usize::from(letter - b'A' + 1)
        })
        - 1
}

/// The sheets' names and the rows of the first in the XLSX `bytes`, read as
/// ECMA-376 lays a workbook out: the ZIP (the `zip` crate), the workbook's
/// `sheet` elements, and the sheet's cells placed by their references
/// (`quick-xml`), each an inline string, a boolean or a number, as a
/// spreadsheet reads them; the header row first. No spreadsheet library
/// fits the build: calamine turns on `flate2`'s zlib-rs backend for the
/// whole workspace, which changes the Proving ground's compressed bodies.
pub(crate) fn xlsx_rows(bytes: Vec<u8>) -> (Vec<String>, Vec<Vec<String>>) {
    use quick_xml::Reader;
    use quick_xml::escape::resolve_predefined_entity;
    use quick_xml::events::Event;

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let workbook = entry(&mut archive, "xl/workbook.xml");
    let mut reader = Reader::from_str(&workbook);
    let mut names = Vec::new();
    loop {
        match reader.read_event().unwrap() {
            Event::Start(element) | Event::Empty(element)
                if element.local_name().as_ref() == b"sheet" =>
            {
                names.push(attribute(&element, b"name").unwrap());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let sheet = entry(&mut archive, "xl/worksheets/sheet1.xml");
    let mut reader = Reader::from_str(&sheet);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let (mut column, mut kind, mut text, mut inside) = (0, String::new(), String::new(), false);
    loop {
        match reader.read_event().unwrap() {
            Event::Start(element) | Event::Empty(element) => match element.local_name().as_ref() {
                b"row" => rows.push(Vec::new()),
                b"c" => {
                    column = column_of(&attribute(&element, b"r").unwrap());
                    kind = attribute(&element, b"t").unwrap_or_default();
                    text.clear();
                }
                b"t" | b"v" => inside = true,
                _ => {}
            },
            Event::Text(part) if inside => text.push_str(&part.decode().unwrap()),
            Event::GeneralRef(reference) if inside => match reference.resolve_char_ref().unwrap() {
                Some(character) => text.push(character),
                None => {
                    text.push_str(resolve_predefined_entity(&reference.decode().unwrap()).unwrap());
                }
            },
            Event::End(element) => match element.local_name().as_ref() {
                b"t" | b"v" => inside = false,
                b"c" => {
                    let value = match kind.as_str() {
                        "b" => (text == "1").to_string(),
                        "inlineStr" | "str" => text.clone(),
                        _ => {
                            let number: f64 = text.parse().unwrap();
                            if number.fract() == 0.0 {
                                format!("{number:.0}")
                            } else {
                                number.to_string()
                            }
                        }
                    };
                    let row = rows.last_mut().unwrap();
                    row.resize(column, String::new());
                    row.push(value);
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    for row in &mut rows {
        row.resize(width, String::new());
    }
    (names, rows)
}

/// The title and the rows an HTML parser reads in `text`, its header row
/// first.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a test's own parse, on no Shared path"
)]
pub(crate) fn html_rows(text: &str) -> (String, Vec<Vec<String>>) {
    let document = scraper::Html::parse_document(text);
    let title = scraper::Selector::parse("title").unwrap();
    let rows = scraper::Selector::parse("tr").unwrap();
    let cells = scraper::Selector::parse("th, td").unwrap();
    (
        document
            .select(&title)
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        document
            .select(&rows)
            .map(|row| {
                row.select(&cells)
                    .map(|cell| cell.text().collect::<String>())
                    .collect()
            })
            .collect(),
    )
}

/// The rows of the table a Markdown parser reads in `text`, its header row
/// first, an inline HTML line break kept as its text.
pub(crate) fn markdown_rows(text: &str) -> Vec<Vec<String>> {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    for event in Parser::new_ext(text, Options::ENABLE_TABLES) {
        match event {
            Event::Start(Tag::TableCell) => cell.clear(),
            Event::Text(text) | Event::InlineHtml(text) | Event::Code(text) => {
                cell.push_str(&text);
            }
            Event::End(TagEnd::TableCell) => row.push(std::mem::take(&mut cell)),
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                rows.push(std::mem::take(&mut row));
            }
            _ => {}
        }
    }
    rows
}

/// The text a table Export's cell holds for `value`: nothing for none or
/// `null`, a string's text, and JSON's text of anything else.
pub(crate) fn cell_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// The rows a table of `records` under `columns` holds, its header row
/// first.
pub(crate) fn table_of(columns: &[&str], records: &[Value]) -> Vec<Vec<String>> {
    let header = columns.iter().map(|&name| name.to_owned()).collect();
    std::iter::once(header)
        .chain(records.iter().map(|record| {
            columns
                .iter()
                .map(|&name| cell_text(record.get(name)))
                .collect()
        }))
        .collect()
}

/// CSV, XLSX, HTML table and Markdown Exports of a Record pushed with its
/// fields `title` then `price` by `crawl_request.push` carry its columns in
/// that order, not sorted by name (issue 2394).
///
/// Covers: `story:6-278`, `operation:run.export`, `operation:crawl_request.push`, `format:export`
#[test]
fn table_exports_carry_a_records_columns_in_the_order_it_was_pushed() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "ordered", 1);
    finish_sending(&mut engine, "ordered", |_| {
        r#"{"title":"Dune","price":9}"#.to_owned()
    });
    let none = json!({});
    let csv = export_under(&mut engine, "ordered", "csv", &none);
    let xlsx = export_under(&mut engine, "ordered", "xlsx", &none);
    let html = export_under(&mut engine, "ordered", "html_table", &none);
    let markdown = export_under(&mut engine, "ordered", "markdown", &none);
    let csv_bytes = saved(&mut engine, &env, &csv, "books.csv");
    let xlsx_bytes = saved(&mut engine, &env, &xlsx, "books.xlsx");
    let html_bytes = saved(&mut engine, &env, &html, "books.html");
    let markdown_bytes = saved(&mut engine, &env, &markdown, "books.md");
    assert!(engine.finished());

    let expected = vec![
        vec!["title".to_owned(), "price".to_owned()],
        vec!["Dune".to_owned(), "9".to_owned()],
    ];
    assert_eq!(
        (
            csv_rows(&csv_bytes, b','),
            xlsx_rows(xlsx_bytes).1,
            html_rows(&String::from_utf8(html_bytes).unwrap()).1,
            markdown_rows(&String::from_utf8(markdown_bytes).unwrap()),
        ),
        (
            expected.clone(),
            expected.clone(),
            expected.clone(),
            expected
        )
    );
}

/// The third book, which adds fields the first two lack: a nested object,
/// a boolean, a `null`, a number and an array.
pub(crate) fn third_book() -> Value {
    json!({
        "author": { "name": "Zoé" },
        "in_stock": true,
        "note": null,
        "page": 3,
        "price": 12.5,
        "tags": ["roman", "poche"],
        "title": "Café 3",
    })
}

/// Pitfall D07's acceptance test: CSV, XLSX, HTML table and Markdown
/// Exports of Records whose later ones add fields carry every field, in
/// first-seen order, a field a Record lacks as an empty cell: the first
/// Record's fields in the order it was pushed, not alphabetical, then each
/// field a later one adds (issue 2394); each opens in
/// a reference reader (a CSV reader, a spreadsheet library, an HTML parser,
/// a Markdown parser) and gives the Records back, the Unicode record among
/// them. CSV carries no BOM by default, and the XLSX sheet is named after
/// the Dataset. The workbook is also kept as a binary snapshot, which
/// `test_export_xlsx.py` of Foxhound's Python package opens with openpyxl,
/// a spreadsheet library no Rust build here can take (issue 1679).
///
/// Covers: `story:6-278`, `story:6-277`, `operation:run.export`, `operation:export.save_as`, `format:export`
#[test]
fn csv_xlsx_html_and_markdown_exports_carry_every_field_seen_in_first_seen_order() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "tables", 3);
    finish_sending(&mut engine, "tables", |page| match page {
        1 => r#"{"title":"Café 1","page":1}"#.to_owned(),
        2 => unicode_value().to_string(),
        _ => third_book().to_string(),
    });
    let none = json!({});
    let csv = export_under(&mut engine, "tables", "csv", &none);
    let xlsx = export_under(&mut engine, "tables", "xlsx", &none);
    let html = export_under(&mut engine, "tables", "html_table", &none);
    let markdown = export_under(&mut engine, "tables", "markdown", &none);
    let csv_bytes = saved(&mut engine, &env, &csv, "books.csv");
    let xlsx_bytes = saved(&mut engine, &env, &xlsx, "books.xlsx");
    let html_bytes = saved(&mut engine, &env, &html, "books.html");
    let markdown_bytes = saved(&mut engine, &env, &markdown, "books.md");
    assert!(engine.finished());
    insta::assert_binary_snapshot!("d07_books.xlsx", xlsx_bytes.clone());

    let columns = [
        "title",
        "page",
        "astral",
        "bidi",
        "bom",
        "nfc",
        "nfd",
        "tab_and_newline",
        "zero_width_joiner",
        "zwj_emoji",
        "author",
        "in_stock",
        "note",
        "price",
        "tags",
    ];
    let expected = table_of(&columns, &[book(1), unicode_value(), third_book()]);
    let in_markdown: Vec<Vec<String>> = expected
        .iter()
        .map(|row| row.iter().map(|cell| cell.replace('\n', "<br>")).collect())
        .collect();
    assert_eq!(
        (
            csv_bytes.starts_with(b"\xEF\xBB\xBF"),
            csv_rows(&csv_bytes, b','),
            xlsx_rows(xlsx_bytes),
            html_rows(&String::from_utf8(html_bytes).unwrap()),
            markdown_rows(&String::from_utf8(markdown_bytes).unwrap()),
            [&csv, &xlsx, &html, &markdown].map(|reply| reply["result"]["records"].clone()),
        ),
        (
            false,
            expected.clone(),
            (vec!["books".to_owned()], expected.clone()),
            ("books".to_owned(), expected),
            in_markdown,
            [json!(3), json!(3), json!(3), json!(3)],
        )
    );
}

/// `export.csv.bom` puts a BOM first, `export.csv.delimiter` sets the
/// character between fields, `export.csv.nested: flatten` writes an
/// object's fields in dotted columns, and `export.xlsx.sheet` names the
/// sheet; a delimiter of two characters and a sheet name holding `/` fail
/// with `setting_invalid` naming the key.
///
/// Covers: `story:6-278`, `story:6-277`, `operation:run.export`, `setting:export.csv.bom`, `setting:export.csv.delimiter`, `setting:export.csv.nested`, `setting:export.xlsx.sheet`, `error:setting_invalid`
#[test]
fn the_export_settings_shape_csv_and_name_the_xlsx_sheet() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "shaped", 3);
    finish(&mut engine, "shaped", |page| {
        if page == 3 { third_book() } else { book(page) }
    });
    let csv = export_under(
        &mut engine,
        "shaped",
        "csv",
        &json!({ "export": { "csv": { "bom": true, "delimiter": ";", "nested": "flatten" } } }),
    );
    let xlsx = export_under(
        &mut engine,
        "shaped",
        "xlsx",
        &json!({ "export": { "xlsx": { "sheet": "Livres 2026" } } }),
    );
    let two = export_under(
        &mut engine,
        "shaped",
        "csv",
        &json!({ "export": { "csv": { "delimiter": ";;" } } }),
    );
    let slashed = export_under(
        &mut engine,
        "shaped",
        "xlsx",
        &json!({ "export": { "xlsx": { "sheet": "a/b" } } }),
    );
    let csv_bytes = saved(&mut engine, &env, &csv, "books.csv");
    let xlsx_bytes = saved(&mut engine, &env, &xlsx, "books.xlsx");
    assert!(engine.finished());

    let flattened = json!({
        "author.name": "Zoé",
        "in_stock": true,
        "page": 3,
        "price": 12.5,
        "tags": ["roman", "poche"],
        "title": "Café 3",
    });
    let refused = |reply: &Value| {
        (
            reply["error"]["data"]["code"].clone(),
            reply["error"]["data"]["key"].clone(),
        )
    };
    assert_eq!(
        (
            csv_bytes.starts_with(b"\xEF\xBB\xBF"),
            csv_rows(&csv_bytes[3..], b';'),
            xlsx_rows(xlsx_bytes).0,
            refused(&two),
            refused(&slashed),
        ),
        (
            true,
            table_of(
                &[
                    "page",
                    "title",
                    "author.name",
                    "in_stock",
                    "note",
                    "price",
                    "tags"
                ],
                &[book(1), book(2), flattened],
            ),
            vec!["Livres 2026".to_owned()],
            (json!("setting_invalid"), json!("export.csv.delimiter")),
            (json!("setting_invalid"), json!("export.xlsx.sheet")),
        )
    );
}

/// An XLSX Export of a Dataset whose Record has more fields than a sheet
/// has columns fails with `sheet_capacity_exceeded`, and leaves the Run's
/// folder without an Exports folder; the same Dataset exports as CSV. Each
/// capacity's figures are `goodfetch-dataset`'s tests.
///
/// Covers: `operation:run.export`, `error:sheet_capacity_exceeded`
#[test]
fn an_xlsx_export_past_what_a_sheet_holds_fails_and_leaves_no_file() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    let wide = Value::Object(
        (0..16_385)
            .map(|field| (format!("f{field}"), json!(field)))
            .collect(),
    );
    crawl((&mut engine, &site), "wide", 1);
    finish(&mut engine, "wide", |_| wide.clone());

    let refused = export(&mut engine, "wide", "xlsx");
    let left = run_folder(&env, "wide").join("exports").exists();
    let as_csv = export(&mut engine, "wide", "csv");

    assert!(engine.finished());
    assert_eq!(
        (
            refused["error"]["data"]["code"].clone(),
            refused["error"]["data"]["capacity"].clone(),
            left,
            as_csv["result"]["records"].clone(),
        ),
        (
            json!("sheet_capacity_exceeded"),
            json!("columns"),
            false,
            json!(1)
        )
    );
}

/// Every hostile Export file name in the committed path table (ADR 0067) is
/// refused with `path_not_writable` (ADR 0116) on Linux, macOS and Windows
/// alike: `..`, absolute paths, Windows reserved names, trailing dots or
/// spaces, `\\?\`, `\\.\`, UNC paths, alternate data streams, forbidden and
/// control characters, overlong names and decomposed Unicode, leaving no file
/// written; an ordinary name inside the folder succeeds (positive control).
///
/// Covers: `story:4-114`, `operation:export.save_as`, `error:path_not_writable`
#[test]
fn export_save_as_refuses_hostile_names_from_the_path_table_with_path_not_writable() {
    use goodfetch_engine::hostile_input::{PathShape, check_path};
    use goodfetch_test_support::{HostileTables, PathTarget};

    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "hostile-export", 1);
    finish(&mut engine, "hostile-export", book);
    let exported = export(&mut engine, "hostile-export", "json");
    let export_id = exported["result"]["export_id"].as_str().unwrap().to_owned();

    let tables = HostileTables::committed().unwrap();
    let cases: Vec<_> = tables
        .paths
        .cases
        .iter()
        .filter(|case| case.input.targets.contains(&PathTarget::ExportName))
        .collect();
    assert_ne!(cases.len(), 0);

    let folder = env.folder().join("export-folder");
    std::fs::create_dir_all(&folder).unwrap();
    let mut misses = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let name = &case.input.name;
        if check_path(name, PathShape::Name).is_ok() {
            misses.push(format!(
                "{}: hostile_input::check_path accepted {name:?}",
                case.name
            ));
        }
        let native_absolute = if cfg!(windows) {
            std::path::Path::new(name).has_root()
        } else {
            case.name == "absolute_path"
        };
        if !native_absolute {
            let joined = folder.join(name);
            let reply = engine.call(
                &format!("hostile-{index}"),
                "export.save_as",
                &json!({ "export_id": export_id, "path": joined }),
                &mut |_| None,
            );
            if reply["error"]["data"]["code"] != json!("path_not_writable") {
                misses.push(format!("{}: export.save_as returned {reply}", case.name));
            }
        }
    }
    assert_eq!(misses, Vec::<String>::new());
    let entries: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, Vec::<std::ffi::OsString>::new());

    // Positive control: an ordinary name inside the folder works.
    let ok_path = folder.join("books.json");
    let saved = engine.call(
        "save-ok",
        "export.save_as",
        &json!({ "export_id": export_id, "path": ok_path }),
        &mut |_| None,
    );
    assert!(saved.get("result").is_some(), "{saved}");
    assert!(engine.finished());
    let records: Value = serde_json::from_slice(&std::fs::read(&ok_path).unwrap()).unwrap();
    assert_eq!(records, json!([book(1)]));
}

/// Selecting only Record 3 of 5 by Wall reports count 1 and `last_number` 3,
/// carries Run ID, epoch, SHA-256, size, format, compression, personal columns
/// and Wall marker, matches independently enumerated Records via both
/// `export.save_as` and `export.stream`, includes a late column in first-seen
/// order, reports 0/0 on an empty selection, and keeps Export files outside
/// Checkpoints (ADR 0103, #4895).
///
/// Covers: `operation:run.export`, `operation:export.save_as`, `operation:export.stream`, `operation:run.checkpoint`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end integration scenario exercising wall selection, save_as, stream, late column, empty selection and checkpoint exclusion on one crawl"
)]
fn wall_selection_counts_independently_includes_late_column_and_keeps_export_outside_checkpoint() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);

    let seeds: Vec<Value> = (1..=5)
        .map(|page| json!({ "url": site.page(&format!("/{page}")), "label": "page" }))
        .collect();
    let started = engine.call(
        "start-wall-sel",
        "crawl.start",
        &json!({
            "run_id": "wall-sel",
            "seeds": seeds,
            "datasets": [{
                "name": "books",
                "schema": {
                    "type": "object",
                    "properties": {
                        "page": { "type": "integer" },
                        "title": { "type": "string" },
                        "email": { "type": "string", "x-goodfetch-personal": true },
                        "late_note": { "type": "string" }
                    }
                }
            }],
            "settings": {
                "crawl": { "handler": { "concurrency": 1 } },
                "politeness": { "domain": { "delay": 0 } }
            },
            "labels": { "page": {} },
        }),
        &mut |_| None,
    );
    assert_eq!(started["result"]["run_id"], json!("wall-sel"), "{started}");
    finish(&mut engine, "wall-sel", |page| {
        if page == 5 {
            json!({ "page": page, "title": format!("Café {page}"), "email": "u5@shop.test", "late_note": "on-five" })
        } else {
            json!({ "page": page, "title": format!("Café {page}"), "email": format!("u{page}@shop.test") })
        }
    });

    // Mark only Record 3 as read past a Wall.
    {
        let conn =
            rusqlite::Connection::open(HomeLayout::of(env.home()).run_file("wall-sel")).unwrap();
        let updated = conn
            .execute(
                "UPDATE records SET provenance = json_set(provenance, '$.wall', json(?1))
                 WHERE dataset = 'books' AND number = 3",
                [r#"{"kind":"paywall","vendor":"v"}"#],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }

    // Independently enumerate `wall: true` via `run.records`.
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "enum-wall", "method": "run.records",
        "params": { "run_id": "wall-sel", "dataset": "books", "wall": true },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit",
        "params": { "id": "enum-wall", "credits": 100 },
    }));
    let mut enumerated = Vec::new();
    loop {
        let msg = engine.next().expect("engine closed");
        if msg["method"] == "$/record" {
            enumerated.push(msg["params"]["record"].clone());
        } else if msg["id"] == "enum-wall" {
            break;
        }
    }
    assert_eq!(enumerated.len(), 1);
    assert_eq!(enumerated[0]["number"], json!(3));

    // Export only Record 3 of 5 as gzipped JSONL and verify both save_as and stream.
    let wall_jsonl = engine.call(
        "exp-wall-jsonl",
        "run.export",
        &json!({
            "run_id": "wall-sel",
            "dataset": "books",
            "format": "jsonl",
            "compression": "gzip",
            "wall": true,
        }),
        &mut |_| None,
    );
    let res = &wall_jsonl["result"];
    assert_eq!(res["records"], json!(1), "{wall_jsonl}");
    assert_eq!(res["last_number"], json!(3), "{wall_jsonl}");
    assert_eq!(res["run_epoch"], json!(1), "{wall_jsonl}");
    assert_eq!(res["format"], json!("jsonl"), "{wall_jsonl}");
    assert_eq!(res["compression"], json!("gzip"), "{wall_jsonl}");
    assert_eq!(res["personal_columns"], json!(["email"]), "{wall_jsonl}");

    let saved_path = env.home().join("saved").join("wall-3.jsonl.gz");
    let save_reply = save_as(&mut engine, &res["export_id"], &saved_path);
    assert_eq!(save_reply["result"]["written"], json!(true), "{save_reply}");
    let saved_bytes = std::fs::read(&saved_path).unwrap();
    let (stream_bytes, stream_reply) = streamed(&mut engine, &res["export_id"]);
    assert_eq!(saved_bytes, stream_bytes);
    let digest = sha256(&saved_bytes);
    assert_eq!(res["sha256"], json!(digest));
    assert_eq!(
        res["size"],
        json!(u64::try_from(saved_bytes.len()).unwrap())
    );
    assert_eq!(
        res["export_id"],
        json!(format!("wall-sel.export-1-{digest}"))
    );
    assert_eq!(save_reply["result"]["sha256"], json!(digest));
    assert_eq!(stream_reply["result"]["sha256"], json!(digest));

    let mut plain = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(&saved_bytes[..]),
        &mut plain,
    )
    .unwrap();
    let decoded_rows = lines_of(&plain);
    assert_eq!(decoded_rows.len(), 1);
    assert_eq!(decoded_rows[0]["page"], enumerated[0]["value"]["page"]);
    assert_eq!(decoded_rows[0]["title"], enumerated[0]["value"]["title"]);
    assert_eq!(decoded_rows[0]["email"], enumerated[0]["value"]["email"]);
    assert_eq!(
        decoded_rows[0]["#wall"],
        enumerated[0]["provenance"]["wall"]
    );

    // Late column on Record 5 is included in first-seen order in full CSV export.
    let full_csv = export(&mut engine, "wall-sel", "csv");
    assert_eq!(full_csv["result"]["records"], json!(5));
    assert_eq!(full_csv["result"]["last_number"], json!(5));
    let csv_bytes = saved(&mut engine, &env, &full_csv, "wall-sel-all.csv");
    let rows = csv_rows(&csv_bytes, b',');
    assert_eq!(rows.len(), 6);
    assert_eq!(
        rows[0],
        vec!["email", "page", "title", "#wall", "late_note"]
    );
    assert_eq!(rows[5][4], "on-five");

    // Empty selection (no walled records in a fresh crawl) gives 0 records and 0 last_number.
    crawl((&mut engine, &site), "wall-empty", 3);
    finish(&mut engine, "wall-empty", book);
    let empty_wall = engine.call(
        "exp-empty",
        "run.export",
        &json!({
            "run_id": "wall-empty",
            "dataset": "books",
            "format": "jsonl",
            "wall": true,
        }),
        &mut |_| None,
    );
    assert_eq!(empty_wall["result"]["records"], json!(0), "{empty_wall}");
    assert_eq!(
        empty_wall["result"]["last_number"],
        json!(0),
        "{empty_wall}"
    );
    let (empty_bytes, _) = streamed(&mut engine, &empty_wall["result"]["export_id"]);
    assert_eq!(empty_bytes, [] as [u8; 0]);

    // Checkpoint does not absorb Export files: Export remains in `exports/1/<sha256>` outside Checkpoint.
    let ckpt = engine.call(
        "ckpt-wall-sel",
        "run.checkpoint",
        &json!({ "run_id": "wall-sel" }),
        &mut |_| None,
    );
    assert!(ckpt.get("result").is_some(), "{ckpt}");
    let ckpt_path = PathBuf::from(ckpt["result"]["location"].as_str().unwrap());
    assert!(ckpt_path.exists());
    let ckpt_conn = rusqlite::Connection::open(&ckpt_path).unwrap();
    let has_exports_table: bool = ckpt_conn
        .query_row(
            "SELECT exists(SELECT 1 FROM sqlite_master WHERE name LIKE '%export%')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !has_exports_table,
        "Checkpoint must not contain Export tables"
    );
    assert!(
        run_folder(&env, "wall-sel")
            .join("exports")
            .join("1")
            .join(&digest)
            .exists(),
        "Export file must stay outside the Checkpoint in the Run's exports folder"
    );

    assert!(engine.finished());
}

/// Authority is rechecked on `run.export`, `export.save_as`, and mid-stream
/// `export.stream`; cancellation stops `export.stream` with `call_cancelled`;
/// pre-publication failures leave any prior destination file untouched; and a
/// fresh Export succeeds after Record erasure with only the retained Records
/// (#4895).
///
/// Covers: `operation:run.export`, `operation:export.save_as`, `operation:export.stream`, `error:token_not_authorized`, `error:call_cancelled`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end daemon integration test covering revocation, cancellation, chunked save_as, prior-file preservation and fresh export after erasure"
)]
fn export_rechecks_authority_handles_cancel_preserves_prior_file_and_allows_fresh_export_after_erasure()
 {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::accounts::{AccountsStore, TokenScope};
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, Succession};
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::ops::Ops;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{
        self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
    };
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_test_client::Hello;
    use jiff::Timestamp;
    use rusqlite::Connection;
    use secrecy::SecretString;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    const DAEMON_TOKEN: &str = "export-auth-daemon-token";
    const ACTIVE_TOKEN: &str = "export-auth-active-token";
    const REVOKED_TOKEN: &str = "export-auth-revoked-token";
    const PRODUCT_VERSION: &str = env!("CARGO_PKG_VERSION");

    struct AlwaysPick;
    impl Succession for AlwaysPick {
        fn is_pick(&self) -> bool {
            true
        }

        fn begin_handover(&self) -> Box<dyn Send> {
            Box::new(())
        }
    }

    struct LineClient {
        lines: tokio::io::Lines<BufReader<ConnectionReader>>,
        writer: ConnectionWriter,
    }
    impl LineClient {
        async fn connect(dialer: &InMemoryDialer, token: &str) -> Self {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Self {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            let hello = Hello::needing(Product::Foxhound)
                .surface(Surface::Rust)
                .with(|params| {
                    params.product_version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
                    params.token = Some(token.to_owned());
                })
                .params();
            let greeted = client.call("hello", HELLO, hello).await;
            assert!(greeted.get("result").is_some(), "hello failed: {greeted}");
            client
        }
        async fn send_raw(&mut self, value: Value) {
            let line = format!("{value}\n");
            self.writer.write_all(line.as_bytes()).await.unwrap();
            self.writer.flush().await.unwrap();
        }
        async fn next_json(&mut self) -> Value {
            let line = self
                .lines
                .next_line()
                .await
                .unwrap()
                .expect("daemon connection remained open");
            serde_json::from_str(&line).unwrap()
        }
        async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
            self.send_raw(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await;
            self.next_json().await
        }
    }

    let env = TestEnv::new();
    let site = Site::start(&env);
    let big_body = "x".repeat(48 * 1024);
    {
        let mut engine = site.engine(&env);
        crawl((&mut engine, &site), "export-auth", 3);
        finish(
            &mut engine,
            "export-auth",
            |page| json!({ "page": page, "body": big_body }),
        );
        // Verify pre-publication refusal leaves a pre-existing destination file untouched.
        let prior_path = env.home().join("saved").join("prior.jsonl");
        std::fs::create_dir_all(prior_path.parent().unwrap()).unwrap();
        std::fs::write(&prior_path, b"PRIOR-BYTES").unwrap();
        let bad_id = format!("export-auth.export-1-{}", "a".repeat(64));
        let failed_save = save_as(&mut engine, &json!(bad_id), &prior_path);
        assert!(failed_save.get("error").is_some(), "{failed_save}");
        assert_eq!(std::fs::read(&prior_path).unwrap(), b"PRIOR-BYTES");
        assert!(engine.finished());
    }
    let run_file = HomeLayout::of(env.home()).run_file("export-auth");

    let accounts_path = env.home().join("0.0").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "active-exporter",
            &SecretString::from(ACTIVE_TOKEN),
            TokenScope::Full,
            now,
        )
        .unwrap();
    accounts
        .add_scoped_named_token(
            "revoked-exporter",
            &SecretString::from(REVOKED_TOKEN),
            TokenScope::Full,
            now,
        )
        .unwrap();
    let revocations = accounts.revocations();

    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    let engine = Engine::new(identity, &composition).unwrap();

    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("export-auth-daemon.sock"))
            .unwrap();
        let dependencies = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::system(),
            entropy: Entropy::from_os().unwrap(),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let daemon_options = DaemonOptions {
            token: DAEMON_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("export-auth-daemon.sock".into()),
            pid: 4247,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(AlwaysPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            live_view: None,
            accounts: Some(accounts),
            http_listener: None,
        };

        let scenario = async {
            let mut active = LineClient::connect(&dialer, ACTIVE_TOKEN).await;
            let mut revoked = LineClient::connect(&dialer, REVOKED_TOKEN).await;

            // Both create an Export (> 128 KiB => >= 3 chunks of 64 KiB).
            let exp = revoked
                .call(
                    "rev-exp-1",
                    "run.export",
                    json!({ "run_id": "export-auth", "dataset": "books", "format": "jsonl" }),
                )
                .await;
            let export_id = exp["result"]["export_id"].clone();
            assert_eq!(exp["result"]["records"], json!(3), "{exp}");

            // Start streaming with 1 credit so it pauses after Chunk 1.
            revoked
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "id": "rev-stream",
                    "method": "export.stream",
                    "params": { "export_id": export_id },
                }))
                .await;
            revoked
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "rev-stream", "credits": 1 },
                }))
                .await;
            let chunk1 = revoked.next_json().await;
            assert_eq!(chunk1["method"], json!("$/chunk"), "{chunk1}");
            assert_eq!(chunk1["params"]["offset"], json!(0));

            // Revoke `revoked-exporter` while paused mid-stream.
            revocations.mark_revoked("revoked-exporter");

            // Granting more credits must fail with `token_not_authorized` (`revoked`).
            revoked
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "rev-stream", "credits": 10 },
                }))
                .await;
            let stream_refused = revoked.next_json().await;
            assert_eq!(
                stream_refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "{stream_refused}"
            );
            assert_eq!(stream_refused["error"]["data"]["reason"], json!("revoked"));

            // `export.save_as` on the existing export_id must also fail `token_not_authorized`.
            let save_refused = revoked
                .call(
                    "rev-save",
                    "export.save_as",
                    json!({ "export_id": export_id }),
                )
                .await;
            assert_eq!(
                save_refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "{save_refused}"
            );
            assert_eq!(save_refused["error"]["data"]["reason"], json!("revoked"));

            // `run.export` must fail `token_not_authorized` even before invalid setting checks.
            let exp_refused = revoked
                .call(
                    "rev-exp-2",
                    "run.export",
                    json!({
                        "run_id": "export-auth",
                        "dataset": "books",
                        "format": "csv",
                        "settings": { "export": { "csv": { "delimiter": ";;" } } },
                    }),
                )
                .await;
            assert_eq!(
                exp_refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "{exp_refused}"
            );
            assert_eq!(exp_refused["error"]["data"]["reason"], json!("revoked"));

            // Active client pauses mid-stream and cancels with `$/cancel` -> `call_cancelled`.
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "id": "act-stream",
                    "method": "export.stream",
                    "params": { "export_id": export_id },
                }))
                .await;
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "act-stream", "credits": 1 },
                }))
                .await;
            let act_chunk = active.next_json().await;
            assert_eq!(act_chunk["method"], json!("$/chunk"), "{act_chunk}");
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": "act-stream" },
                }))
                .await;
            let cancelled = active.next_json().await;
            assert_eq!(
                cancelled["error"]["data"]["code"],
                json!("call_cancelled"),
                "{cancelled}"
            );

            // Daemon `export.save_as` streams chunks (`written: false`) for active caller.
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "id": "act-save",
                    "method": "export.save_as",
                    "params": { "export_id": export_id },
                }))
                .await;
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "act-save", "credits": 100 },
                }))
                .await;
            let mut daemon_bytes = Vec::new();
            let save_done = loop {
                let msg = active.next_json().await;
                if msg["method"] == "$/chunk" {
                    daemon_bytes.extend(
                        data_encoding::BASE64
                            .decode(msg["params"]["data"].as_str().unwrap().as_bytes())
                            .unwrap(),
                    );
                } else if msg["id"] == "act-save" {
                    break msg;
                }
            };
            assert_eq!(save_done["result"]["written"], json!(false), "{save_done}");
            assert_eq!(save_done["result"]["sha256"], json!(sha256(&daemon_bytes)));

            // Erase Record 2 and request a fresh Export: succeeds with only retained Records 1 and 3.
            {
                let conn = Connection::open(&run_file).unwrap();
                let removed = conn
                    .execute(
                        "DELETE FROM records WHERE dataset = 'books' AND number = 2",
                        [],
                    )
                    .unwrap();
                assert_eq!(removed, 1);
            }
            let fresh = active
                .call(
                    "fresh-exp",
                    "run.export",
                    json!({ "run_id": "export-auth", "dataset": "books", "format": "jsonl" }),
                )
                .await;
            assert_eq!(fresh["result"]["records"], json!(2), "{fresh}");
            assert_eq!(fresh["result"]["last_number"], json!(3), "{fresh}");
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "id": "fresh-stream",
                    "method": "export.stream",
                    "params": { "export_id": fresh["result"]["export_id"] },
                }))
                .await;
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "fresh-stream", "credits": 100 },
                }))
                .await;
            let mut fresh_bytes = Vec::new();
            loop {
                let msg = active.next_json().await;
                if msg["method"] == "$/chunk" {
                    fresh_bytes.extend(
                        data_encoding::BASE64
                            .decode(msg["params"]["data"].as_str().unwrap().as_bytes())
                            .unwrap(),
                    );
                } else if msg["id"] == "fresh-stream" {
                    assert_eq!(msg["result"]["sha256"], json!(sha256(&fresh_bytes)));
                    break;
                }
            }
            let pages: Vec<u64> = lines_of(&fresh_bytes)
                .iter()
                .map(|r| r["page"].as_u64().unwrap())
                .collect();
            assert_eq!(pages, vec![1, 3]);

            drop(active);
            drop(revoked);
            let mut admin = LineClient::connect(&dialer, DAEMON_TOKEN).await;
            let stopped = admin.call("stop-daemon", "daemon.stop", json!({})).await;
            assert!(stopped.get("error").is_none(), "{stopped}");
        };

        let (served, ()) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            scenario
        );
        assert!(
            matches!(served, DaemonEnd::Stopped),
            "daemon did not stop cleanly: {served:?}"
        );
    });
}

/// Finishes `run_id` by pushing every Record JSON string in `records` from the
/// single crawl request's handler, preserving each Record's exact field order.
pub(crate) fn finish_batch_sending(engine: &mut Attached, run_id: &str, records: &[String]) {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "finish", "method": "run.finish", "params": { "run_id": run_id },
    }));
    let joined = records.join(",");
    let mut pushed_id: Option<Value> = None;
    loop {
        let message = engine.next().expect("the engine closed before replying");
        if message["method"] == "crawl_request.handle" {
            let (id, params) = (&message["id"], &message["params"]);
            engine.send_text(&format!(
                r#"{{"jsonrpc":"2.0","id":"push-batch","method":"crawl_request.push","params":{{"run_id":{},"crawl_request_id":{},"lease_epoch":{},"dataset":"books","records":[{joined}]}}}}"#,
                params["run_id"], params["crawl_request"]["id"], params["lease_epoch"]
            ));
            pushed_id = Some(id.clone());
        } else if message["id"] == "push-batch" {
            assert!(message.get("result").is_some(), "{message}");
            let handled = pushed_id.take().unwrap();
            engine.send(&json!({ "jsonrpc": "2.0", "id": handled, "result": {} }));
        } else if message["id"] == "finish" {
            assert_eq!(
                message["result"]["lifecycle"],
                json!("finished"),
                "{message}"
            );
            return;
        }
    }
}

/// Flattened CSV refuses colliding source paths in one Record, across page
/// boundaries (>256 Records) and in reverse order with `csv_header_collision`,
/// distinguishable paths, guidance to use default `json`, zero cell values, no
/// new handle or kept export file, and intact prior destination; default JSON
/// nesting decodes both values independently; unambiguous dotted names, repeats,
/// late columns and JSON arrays succeed under `flatten`; unrelated formats stay
/// unaffected.
///
/// Covers: `operation:run.export`, `operation:export.save_as`, `error:csv_header_collision`, `setting:export.csv.nested`
#[test]
fn flattened_csv_refuses_header_collisions_and_preserves_prior_destination() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);

    // Pre-existing destination file that must stay intact on refused Exports.
    let dest = env.folder().join("existing.csv");
    let prior = b"prior-complete-export\r\n";
    std::fs::write(&dest, prior).unwrap();

    let flatten = json!({ "export": { "csv": { "nested": "flatten" } } });

    // 1. Same Record, cross-page (>256 Records), and reverse-order cross-page collisions.
    let mut cross_page = vec![r#"{"a.b":"SECRET_VAL_1"}"#.to_owned()];
    for i in 2..=258 {
        cross_page.push(format!(r#"{{"filler":{i}}}"#));
    }
    cross_page.push(r#"{"a":{"b":"SECRET_VAL_2"}}"#.to_owned());

    let mut reverse_page = vec![r#"{"a":{"b":"SECRET_VAL_2"}}"#.to_owned()];
    for i in 2..=258 {
        reverse_page.push(format!(r#"{{"filler":{i}}}"#));
    }
    reverse_page.push(r#"{"a.b":"SECRET_VAL_1"}"#.to_owned());

    let cases: [(&str, Vec<String>, Value); 3] = [
        (
            "csv-collide-same",
            vec![r#"{"a.b":"SECRET_VAL_1","a":{"b":"SECRET_VAL_2"}}"#.to_owned()],
            json!([["a.b"], ["a", "b"]]),
        ),
        (
            "csv-collide-pages",
            cross_page,
            json!([["a.b"], ["a", "b"]]),
        ),
        (
            "csv-collide-reverse",
            reverse_page,
            json!([["a", "b"], ["a.b"]]),
        ),
    ];

    for (run_id, records, expected_paths) in &cases {
        crawl((&mut engine, &site), run_id, 1);
        finish_batch_sending(&mut engine, run_id, records);

        let reply = export_under(&mut engine, run_id, "csv", &flatten);
        assert!(
            reply.get("result").is_none(),
            "must issue no handle: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("csv_header_collision"),
            "{reply}"
        );
        assert_eq!(reply["error"]["data"]["dataset"], json!("books"), "{reply}");
        assert_eq!(reply["error"]["data"]["header"], json!("a.b"), "{reply}");
        assert_eq!(reply["error"]["data"]["paths"], *expected_paths, "{reply}");
        let fix = reply["error"]["data"]["fix"].as_str().unwrap();
        assert!(fix.contains("export.csv.nested: json"), "{fix}");
        let text = reply.to_string();
        assert!(!text.contains("SECRET_VAL_1"), "leaked cell value: {text}");
        assert!(!text.contains("SECRET_VAL_2"), "leaked cell value: {text}");

        // No export file kept in Run's exports folder and prior destination unchanged.
        let exports_dir = run_folder(&env, run_id).join("exports");
        assert!(
            !exports_dir.exists() || std::fs::read_dir(&exports_dir).unwrap().count() == 0,
            "refused export left a file in {exports_dir:?}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), prior);
    }

    // 2. Default `export.csv.nested: json` succeeds on the colliding Run and
    //    independently decodes both distinct values; unrelated format ignores flatten.
    let default_csv = export(&mut engine, "csv-collide-same", "csv");
    assert!(default_csv.get("result").is_some(), "{default_csv}");
    let saved_default = save_as(&mut engine, &default_csv["result"]["export_id"], &dest);
    assert!(saved_default.get("result").is_some(), "{saved_default}");
    let rows = csv_rows(&std::fs::read(&dest).unwrap(), b',');
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], vec!["a.b", "a"]);
    assert_eq!(rows[1][0], "SECRET_VAL_1");
    let nested_obj: Value = serde_json::from_str(&rows[1][1]).unwrap();
    assert_eq!(nested_obj, json!({ "b": "SECRET_VAL_2" }));

    let jsonl_with_flatten = export_under(&mut engine, "csv-collide-same", "jsonl", &flatten);
    assert!(
        jsonl_with_flatten.get("result").is_some(),
        "{jsonl_with_flatten}"
    );

    // 3. Unambiguous dotted field + repeats + late column + JSON array under `flatten`.
    crawl((&mut engine, &site), "csv-flat-ok", 1);
    finish_batch_sending(
        &mut engine,
        "csv-flat-ok",
        &[
            r#"{"a.b":"one","tags":["r","p"]}"#.to_owned(),
            r#"{"a.b":"two","author":{"name":"Zoé"},"late":9}"#.to_owned(),
        ],
    );
    let ok_flat = export_under(&mut engine, "csv-flat-ok", "csv", &flatten);
    let ok_bytes = saved(&mut engine, &env, &ok_flat, "flat-ok.csv");
    assert_eq!(
        csv_rows(&ok_bytes, b','),
        vec![
            vec!["a.b", "tags", "author.name", "late"],
            vec!["one", r#"["r","p"]"#, "", ""],
            vec!["two", "", "Zoé", "9"],
        ]
    );
    assert!(engine.finished());
}
