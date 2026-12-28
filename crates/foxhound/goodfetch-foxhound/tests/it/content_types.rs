//! Response decoding conformance cases (ADR 0119; pitfalls H16 and H17),
//! the content-type and Provenance lines, on Foxhound's executable against
//! the Proving ground: under the built-in `crawl.content_types` a PDF, a
//! ZIP, a JSON response, a PDF served with no `Content-Type` and a 404
//! `crawl.handle_statuses` hands over end `skipped` with `content_type`,
//! never retried and never handled, an endless PDF's body unread; a Label
//! listing `application/pdf` gets the PDF's bytes in its handler's
//! response and a page holding no document, whose document calls fail at
//! once with `response_not_document` and never escalate; and Provenance
//! names each encodings page's encoding and where it came from. On the
//! `browser` tier the check runs at the interception, before Chrome
//! renders the response, so no file starts a download; a handler's own
//! `goto` to a PDF is not checked and gives its `Response` with its body,
//! its page holding no document, on every tier; and a program's own page
//! is untouched by any of it.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

#[expect(
    clippy::disallowed_types,
    reason = "loopback PDF fixture listens and counts hits outside the engine (ADR 0060)"
)]
use std::net::{TcpListener, TcpStream};
#[expect(
    clippy::disallowed_types,
    reason = "loopback PDF fixture counts HTTP requests outside the engine (ADR 0060)"
)]
use std::sync::atomic::{AtomicBool, AtomicUsize};

use goodfetch_test_client::Attached;
use goodfetch_test_support::ToolStatus;
use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::fetch_tiers::{engine, provenance, settings};
use crate::frontier::{Inside, crawl_declaring, crawl_from};

/// The Proving ground's seed.
const SEED: u64 = 950;

/// The `files` family's host.
const FILES: &str = "files.test";

/// The settings of a crawl of the Proving ground on `tier`, with `more`.
fn on(proving_ground: &ProvingGround, tier: &str, more: &Value) -> Value {
    let mut more = more.clone();
    more["fetch"]["tier"] = json!(tier);
    more["politeness"] = json!({ "domain": { "delay": 0 } });
    more["site_preferences"] = json!({ "respect_robots_txt": false });
    settings(proving_ground, &more)
}

/// Each request's end by its URL's path: its kind, its skip reason, its
/// error's code and its attempts.
fn ended(engine: &mut Attached, run_id: &str) -> BTreeMap<String, Value> {
    let answer = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {answer}"))
        .iter()
        .map(|outcome| {
            let url = outcome["request"]["url"].as_str().unwrap_or_default();
            let path = url.splitn(4, '/').nth(3).unwrap_or_default();
            (
                format!("/{path}"),
                json!([
                    outcome["kind"],
                    outcome["reason"],
                    outcome["error"]["code"],
                    outcome["attempts"]
                ]),
            )
        })
        .collect()
}

/// The bytes of the response at `url`, as the Proving ground serves them.
#[expect(
    clippy::disallowed_types,
    reason = "the test reads the Proving ground's bytes from outside the engine (ADR 0060)"
)]
fn bytes(proving_ground: &ProvingGround, url: &str) -> Vec<u8> {
    let rest = url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_at(rest.find('/').unwrap());
    let mut stream = std::net::TcpStream::connect(proving_ground.address()).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let at = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    response.split_off(at + 4)
}

/// Lowercase hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// The bytes of the body `handle` names, read from its file.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Run's body file from outside the engine, on no async worker"
)]
fn body(handle: &Value) -> Vec<u8> {
    std::fs::read(handle["path"].as_str().unwrap()).unwrap()
}

/// Under the built-in `crawl.content_types`, every file the `files` family
/// links ends `skipped` with `content_type` on its first attempt and its
/// handler never runs, a 404 `crawl.handle_statuses` hands over included,
/// while its HTML index is handled. On a forced `http` tier, and on a
/// forced `browser` tier, whose interception judges the response's head
/// before Chrome renders it, an endless PDF is skipped too, its body
/// unread: reading it would never end, and the crawl would outlast the
/// engine's deadline.
///
/// Covers: `story:6-264`, `setting:crawl.content_types`, `setting:crawl.handle_statuses`
#[rstest::rstest]
#[case::http("http")]
#[case::browser_fetch("browser_fetch")]
#[case::auto("auto")]
/// Covers: `story:5-130`
#[case::browser("browser")]
fn the_built_in_content_types_skip_every_file_before_its_handler(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let run_id = format!("files-{tier}");
    let paths = [
        "/files",
        "/files/report.pdf",
        "/files/archive.zip",
        "/files/data.json",
        "/files/missing.csv",
        "/files/untyped-document",
        "/endless/pdf",
    ];
    let seeds: Vec<Value> = paths
        .iter()
        .map(|path| {
            let host = if *path == "/endless/pdf" {
                "fetch-edge.test"
            } else {
                FILES
            };
            json!({ "url": proving_ground.url(host, path), "label": "page" })
        })
        .collect();

    let mut handled = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        &run_id,
        &seeds,
        &json!({ "page": {} }),
        &on(
            &proving_ground,
            tier,
            &json!({ "crawl": { "handle_statuses": [404] } }),
        ),
        &mut |_: &mut Inside<'_>, handle: &Value| {
            handled.push(handle["crawl_request"]["url"].clone());
            json!({ "result": {} })
        },
    );
    let ended = ended(&mut engine, &run_id);
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    // Under `auto` the index is a sample, handled on each tier.
    handled.dedup();
    assert_eq!(handled, vec![json!(proving_ground.url(FILES, "/files"))]);
    let skipped = json!(["skipped", "content_type", null, 1]);
    let expected: BTreeMap<String, Value> = paths
        .iter()
        .map(|path| {
            let end = if *path == "/files" {
                json!(["succeeded", null, null, 1])
            } else {
                skipped.clone()
            };
            ((*path).to_owned(), end)
        })
        .collect();
    assert_eq!(ended, expected);
}

/// A Label explicitly listing `application/pdf` gets the PDF: its handler's
/// response holds its status, its type and its bytes readable through
/// `response.body`, and `page.formats` extracts text, Markdown, opt-in
/// per-page Markdown and layout directly from the cached PDF while rejecting
/// incompatible `markdown` + `html` and `ocr`. DOM calls (`locator.wait_for`,
/// `page.content`) still fail at once with `response_not_document` naming the
/// type and the call, and under `auto` nothing escalates. On a forced
/// `browser` tier the PDF is read at the interception and its navigation
/// stopped, so the same holds and no download starts.
///
/// Covers: `story:6-264`, `setting:crawl.content_types`, `error:response_not_document`, `operation:response.body`
#[rstest::rstest]
#[case::http("http")]
#[case::auto("auto")]
/// Covers: `story:5-130`
#[case::browser("browser")]
fn an_accepted_pdf_reaches_its_handler_with_its_bytes_and_no_document(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let run_id = format!("pdf-{tier}");
    let url = proving_ground.url(FILES, "/files/report.pdf");
    let pdf = json!({ "settings": { "crawl": { "content_types": ["application/pdf"] } } });

    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        &run_id,
        &[json!({ "url": url, "label": "pdf" })],
        &json!({ "pdf": pdf }),
        &on(&proving_ground, tier, &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let response = handle["response"].clone();
            let read = inside.call(
                "response.body",
                &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
            );
            let formats = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {
                        "text": true,
                        "markdown": true,
                        "per_page_markdown": true,
                        "layout": true
                    }
                }),
            );
            let selected = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {
                        "passages": true
                    },
                    "selection": {
                        "query": "survey",
                        "rank": "keyword",
                        "max_tokens": 64,
                        "token_count": "exact",
                        "numbered_links": false
                    }
                }),
            );
            let citation = selected["result"]["passages"]["passages"][0]["citation"].clone();
            let resolved = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {},
                    "resolve": citation
                }),
            );
            let incompatible = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {
                        "markdown": true,
                        "html": true
                    }
                }),
            );
            let ocr = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {
                        "text": true,
                        "ocr": true
                    }
                }),
            );
            let content = inside.call("page.content", &json!({ "page_id": handle["page_id"] }));
            let waited = inside.call(
                "locator.wait_for",
                &json!({ "locator": { "page_id": handle["page_id"], "selector": "body" } }),
            );
            let closed = inside.call("page.close", &json!({ "page_id": handle["page_id"] }));
            let after_close = inside.call(
                "page.formats",
                &json!({
                    "page_id": handle["page_id"],
                    "formats": {},
                    "resolve": citation
                }),
            );
            seen.push((
                handle["tier"].clone(),
                response,
                read,
                formats,
                selected,
                resolved,
                incompatible,
                ocr,
                content,
                waited,
                closed,
                after_close,
            ));
            json!({ "result": {} })
        },
    );
    let ended = ended(&mut engine, &run_id);
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(
        ended["/files/report.pdf"],
        json!(["succeeded", null, null, 1])
    );
    let [
        (
            tier_seen,
            response,
            read,
            formats,
            selected,
            resolved,
            incompatible,
            ocr,
            content,
            waited,
            closed,
            after_close,
        ),
    ] = seen.as_slice()
    else {
        panic!("one handler run: {seen:?}");
    };
    let expected_tier = if tier == "browser" { "browser" } else { "http" };
    assert_eq!(tier_seen, expected_tier);
    assert_eq!(
        (&response["status"], &response["headers"]["content-type"]),
        (&json!(200), &json!("application/pdf")),
        "{response}"
    );
    let raw_bytes = body(&read["result"]);
    assert_eq!(raw_bytes, bytes(&proving_ground, &url), "{read}");
    let expected_sha = sha256_hex(&raw_bytes);
    let result = &formats["result"];
    assert_eq!(result["text_status"], "present", "{formats}");
    assert!(
        result.get("passages").is_none() && result.get("resolved").is_none(),
        "plain PDF output must add no passage fingerprint: {formats}"
    );
    assert!(
        result["text"]
            .as_str()
            .unwrap_or_default()
            .contains("survey found nothing amiss"),
        "{formats}"
    );
    assert!(
        result["markdown"]
            .as_str()
            .unwrap_or_default()
            .contains("survey found nothing amiss"),
        "{formats}"
    );
    let pages = result["pages"].as_array().expect("PDF pages present");
    assert_eq!(pages.len(), 1, "{formats}");
    assert_eq!(pages[0]["page"], 1);
    assert_eq!(pages[0]["status"], "text");
    assert!(
        pages[0]["markdown"]
            .as_str()
            .unwrap_or_default()
            .contains("survey found nothing amiss"),
        "{formats}"
    );
    assert!(
        !pages[0]["layout"].as_array().unwrap().is_empty(),
        "opt-in layout blocks present: {formats}"
    );
    let passages = &selected["result"]["passages"];
    assert_eq!(passages["source_sha256"], expected_sha, "{selected}");
    assert_eq!(
        passages["extraction"]["extractor"], "pdf_reader",
        "{selected}"
    );
    assert_eq!(passages["budget"]["max_tokens"], 64, "{selected}");
    assert_eq!(passages["budget"]["used"]["mode"], "exact", "{selected}");
    assert_ne!(
        passages["chunks"].as_array().unwrap().as_slice(),
        &[] as &[Value],
        "{selected}"
    );
    let first_passage = &passages["passages"][0];
    assert_eq!(first_passage["page"], 1, "{selected}");
    let resolved_passage = &resolved["result"]["resolved"];
    assert_eq!(resolved_passage["page"], 1, "{resolved}");
    assert_eq!(
        resolved_passage["source_sha256"], expected_sha,
        "{resolved}"
    );
    assert_eq!(
        resolved_passage["excerpt"], first_passage["excerpt"],
        "{resolved}"
    );
    assert_eq!(
        (
            &incompatible["error"]["data"]["code"],
            &incompatible["error"]["data"]["reason"],
        ),
        (
            &json!("convert_format_unsupported"),
            &json!("incompatible_formats"),
        ),
        "{incompatible}"
    );
    assert_eq!(
        (
            &ocr["error"]["data"]["code"],
            &ocr["error"]["data"]["reason"],
        ),
        (
            &json!("convert_format_unsupported"),
            &json!("ocr_assets_unavailable"),
        ),
        "{ocr}"
    );
    for (call, answered) in [("page.content", content), ("locator.wait_for", waited)] {
        let data = &answered["error"]["data"];
        assert_eq!(
            (&data["code"], &data["content_type"], &data["call"]),
            (
                &json!("response_not_document"),
                &json!("application/pdf"),
                &json!(call)
            ),
            "{answered}"
        );
    }
    assert!(closed.get("result").is_some(), "{closed}");
    assert_eq!(
        after_close["error"]["data"]["code"], "closed",
        "page.close must invalidate PDF page.formats on tier `{tier}`: {after_close}"
    );
    let escalated: Vec<Value> = provenance(&env, &run_id, "fetch_tier")
        .into_iter()
        .filter(|entry| entry["tier"] == "browser" && entry["chosen"] != "forced")
        .collect();
    assert_eq!(escalated, Vec::<Value>::new());
}

/// Wildcard `crawl.content_types` (`*/*` or `application/*`) accept a PDF's
/// bytes into the handler via `response.body`, but never select automatic PDF
/// document conversion: `page.formats` still refuses with
/// `response_not_document` (ADR 0119; spec #4755 / #4853).
///
/// Covers: `story:6-264`, `setting:crawl.content_types`, `error:response_not_document`
#[rstest::rstest]
#[case::any("any", "*/*")]
#[case::application_wildcard("application", "application/*")]
fn wildcard_content_types_keep_pdf_bytes_but_refuse_page_formats(
    #[case] slug: &str,
    #[case] pattern: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let run_id = format!("pdf-wildcard-{slug}");
    let url = proving_ground.url(FILES, "/files/report.pdf");
    let label = json!({ "settings": { "crawl": { "content_types": [pattern] } } });

    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        &run_id,
        &[json!({ "url": url, "label": "wild" })],
        &json!({ "wild": label }),
        &on(&proving_ground, "http", &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let response = handle["response"].clone();
            let read = inside.call(
                "response.body",
                &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
            );
            let formats = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            let passages = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "passages": true } }),
            );
            seen.push((read, formats, passages));
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let [(read, formats, passages)] = seen.as_slice() else {
        panic!("one handler run: {seen:?}");
    };
    assert_eq!(
        body(&read["result"]),
        bytes(&proving_ground, &url),
        "{read}"
    );
    let assert_refused = |refused: &Value| {
        let data = &refused["error"]["data"];
        assert_eq!(
            (&data["code"], &data["content_type"], &data["call"]),
            (
                &json!("response_not_document"),
                &json!("application/pdf"),
                &json!("page.formats"),
            ),
            "{refused}"
        );
    };
    assert_refused(formats);
    assert_refused(passages);
}

/// A handler's own `goto` to a PDF is not judged by `crawl.content_types`:
/// it answers the PDF's `Response`, its status, its type and its bytes
/// readable through `response.body`, and no download starts; its page then
/// holds no document, so `page.formats` fails with `response_not_document`;
/// a `goto` back to an HTML page reads its document again.
///
/// Covers: `story:5-130`, `error:response_not_document`, `operation:page.goto`, `operation:response.body`
#[rstest::rstest]
#[case::http("http", false)]
#[case::browser("browser", false)]
#[case::http_label_selects_pdf("http", true)]
#[case::browser_label_selects_pdf("browser", true)]
fn a_handlers_own_goto_to_a_pdf_answers_its_response_and_body_and_no_document(
    #[case] tier: &str,
    #[case] select_pdf: bool,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let run_id = format!("goto-pdf-{tier}-{select_pdf}");
    let index = proving_ground.url(FILES, "/files");
    let pdf = proving_ground.url(FILES, "/files/report.pdf");
    let labels = if select_pdf {
        json!({ "page": { "settings": { "crawl": { "content_types": ["text/html", "application/pdf"] } } } })
    } else {
        json!({ "page": {} })
    };

    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        &run_id,
        &[json!({ "url": index, "label": "page" })],
        &labels,
        &on(&proving_ground, tier, &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let page_id = &handle["page_id"];
            let went = inside.call("page.goto", &json!({ "page_id": page_id, "url": pdf }));
            let response = went["result"]["response"].clone();
            let read = inside.call(
                "response.body",
                &json!({ "page_id": page_id, "request_id": response["request_id"] }),
            );
            let formats = inside.call(
                "page.formats",
                &json!({ "page_id": page_id, "formats": { "markdown": true } }),
            );
            let back = inside.call("page.goto", &json!({ "page_id": page_id, "url": index }));
            let again = inside.call(
                "page.formats",
                &json!({ "page_id": page_id, "formats": { "markdown": true } }),
            );
            seen.push((went, read, formats, back, again));
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let [(went, read, formats, back, again)] = seen.as_slice() else {
        panic!("one handler run: {seen:?}");
    };
    let response = &went["result"]["response"];
    assert_eq!(
        (&response["status"], &response["headers"]["content-type"]),
        (&json!(200), &json!("application/pdf")),
        "{went}"
    );
    assert_eq!(
        body(&read["result"]),
        bytes(&proving_ground, &pdf),
        "{read}"
    );
    let data = &formats["error"]["data"];
    assert_eq!(
        (&data["code"], &data["content_type"], &data["call"]),
        (
            &json!("response_not_document"),
            &json!("application/pdf"),
            &json!("page.formats")
        ),
        "{formats}"
    );
    assert_eq!(back["result"]["response"]["status"], 200, "{back}");
    assert!(again["result"]["markdown"].is_string(), "{again}");
}

/// A program's own page, outside any crawl handler, is Collie's as it is:
/// its `goto` to a PDF downloads the file and answers no response, and an
/// unlabelled UTF-8 page is read in Chrome's own default, the engine
/// setting no charset at its interception.
///
/// Covers: `story:5-130`
#[test]
fn a_programs_own_page_downloads_a_pdf_and_reads_an_unlabelled_page_as_chrome_does() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let settings = settings(&proving_ground, &json!({}));
    let mut none = |_: &Value| None;
    let started = engine.call(
        "start",
        "run.start",
        &json!({ "run_id": "program", "settings": settings }),
        &mut none,
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened = engine.call(
        "page",
        "run.new_page",
        &json!({ "run_id": "program" }),
        &mut none,
    );
    let page_id = opened["result"]["page_id"].clone();
    let pdf = engine.call(
        "pdf",
        "page.goto",
        &json!({ "page_id": page_id, "url": proving_ground.url(FILES, "/files/report.pdf") }),
        &mut none,
    );
    let unlabelled = engine.call(
        "unlabelled",
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": proving_ground.url("encodings.test", "/pages/undeclared-utf-8"),
        }),
        &mut none,
    );
    assert!(engine.finished());

    assert_eq!(pdf["result"], json!({ "response": null }), "{pdf}");
    let encoding = &unlabelled["result"]["response"]["encoding"];
    assert!(encoding.is_string() && encoding != "UTF-8", "{unlabelled}");
}

/// Provenance's `fetch_tier` entry of each encodings page names the
/// encoding its document was read with and where that came from, as the
/// oracle's `encodings/2` expects: `bom`, `header`, `meta` and `utf8` from
/// the run on browser-fetch, and `detected` from the browser's run of the
/// page only a guess reads; and `setting` for that page under
/// `fetch.encoding` on its Label.
///
/// Covers: `story:6-265`, `setting:fetch.encoding`
#[test]
fn provenance_names_each_documents_encoding_and_where_it_came_from() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let host = "2.encodings.test";
    let index = bytes(&proving_ground, &proving_ground.url(host, "/pages"));
    let index = String::from_utf8_lossy(&index);
    let pages: Vec<&str> = index
        .split("href=\"/pages/")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert_eq!(pages.len(), 18, "{index}");
    let labels: serde_json::Map<String, Value> = pages
        .iter()
        .map(|id| ((*id).to_owned(), json!({})))
        .collect();
    let seeds: Vec<Value> = pages
        .iter()
        .map(|id| json!({ "url": proving_ground.url(host, &format!("/pages/{id}")), "label": id }))
        .collect();

    let finished = crawl_declaring(
        &mut engine,
        "provenance-auto",
        &seeds,
        &Value::Object(labels),
        &on(&proving_ground, "auto", &json!({})),
        &mut |_: &mut Inside<'_>, _: &Value| json!({ "result": {} }),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let forced = json!({ "settings": { "fetch": { "encoding": "shift_jis" } } });
    let finished = crawl_declaring(
        &mut engine,
        "provenance-setting",
        &[
            json!({ "url": proving_ground.url(host, "/pages/undeclared-legacy"), "label": "forced" }),
        ],
        &json!({ "forced": forced }),
        &on(&proving_ground, "http", &json!({})),
        &mut |_: &mut Inside<'_>, _: &Value| json!({ "result": {} }),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert!(engine.finished());

    // Each page's encoding: where a document tier read it, else the
    // browser's guess.
    let entries = provenance(&env, "provenance-auto", "fetch_tier");
    let records: Vec<Value> = pages
        .iter()
        .map(|id| {
            let of_page = |tier: &str| {
                entries.iter().find(|entry| {
                    entry["label"] == *id
                        && entry["tier"] == tier
                        && entry["encoding_source"].is_string()
                })
            };
            let entry = of_page("http").or_else(|| of_page("browser"));
            json!({
                "id": id,
                "encoding": entry.map(|entry| entry["encoding"].clone()),
                "encoding_source": entry.map(|entry| entry["encoding_source"].clone()),
            })
        })
        .collect();
    let verdict = proving_ground
        .judge_records("encodings/2", ToolStatus::Success, &records)
        .unwrap();
    let wrong: Vec<&Value> = verdict["wrong"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|wrong| wrong["field"] == "encoding" || wrong["field"] == "encoding_source")
        .collect();
    assert_eq!(wrong, Vec::<&Value>::new(), "{records:?}");
    let sources: Vec<&Value> = records
        .iter()
        .map(|record| &record["encoding_source"])
        .collect();
    for source in ["bom", "header", "meta", "utf8", "detected"] {
        assert!(sources.contains(&&json!(source)), "{source}: {sources:?}");
    }

    let set: Vec<Value> = provenance(&env, "provenance-setting", "fetch_tier")
        .into_iter()
        .map(|entry| json!([entry["tier"], entry["encoding"], entry["encoding_source"]]))
        .collect();
    assert_eq!(set, vec![json!(["http", "Shift_JIS", "setting"])]);
}

#[derive(Clone, Copy)]
enum PdfPageSpec<'a> {
    Text(&'a str),
    Scanned,
    Blank,
}

struct PdfPageEntry {
    page_id: usize,
    stream: Option<(usize, Vec<u8>)>,
}

/// Builds a minimal valid PDF 1.4 document with exact `xref` offsets.
fn build_synthetic_pdf(pages: &[PdfPageSpec<'_>], title: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    let push_obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, id: usize, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    out.extend_from_slice(b"%PDF-1.4\n");

    let mut next_id = 7usize;
    let mut page_entries = Vec::with_capacity(pages.len());
    for spec in pages {
        let stream = match *spec {
            PdfPageSpec::Text(ops) => {
                let sid = next_id;
                next_id += 1;
                Some((sid, ops.as_bytes().to_vec()))
            }
            PdfPageSpec::Scanned => {
                let sid = next_id;
                next_id += 1;
                Some((sid, b"q 200 0 0 200 72 500 cm /Im1 Do Q".to_vec()))
            }
            PdfPageSpec::Blank => None,
        };
        let page_id = next_id;
        next_id += 1;
        page_entries.push(PdfPageEntry { page_id, stream });
    }

    let kids = page_entries
        .iter()
        .map(|entry| format!("{} 0 R", entry.page_id))
        .collect::<Vec<_>>()
        .join(" ");

    push_obj(
        &mut out,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        2,
        format!("<< /Type /Pages /Kids [ {kids} ] /Count {} >>", pages.len()).as_bytes(),
    );
    push_obj(
        &mut out,
        &mut offsets,
        3,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    let mut img = b"<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 4 >>\nstream\n".to_vec();
    img.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]);
    img.extend_from_slice(b"\nendstream");
    push_obj(&mut out, &mut offsets, 4, &img);
    push_obj(
        &mut out,
        &mut offsets,
        5,
        b"<< /Font << /F1 3 0 R >> /XObject << /Im1 4 0 R >> >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        6,
        format!("<< /Title ({title}) /Author (Audit Team) >>").as_bytes(),
    );

    for entry in &page_entries {
        if let Some((sid, data)) = &entry.stream {
            let mut s = format!("<< /Length {} >>\nstream\n", data.len()).into_bytes();
            s.extend_from_slice(data);
            s.extend_from_slice(b"\nendstream");
            push_obj(&mut out, &mut offsets, *sid, &s);
            let page_dict = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 5 0 R /Contents {sid} 0 R >>"
            );
            push_obj(&mut out, &mut offsets, entry.page_id, page_dict.as_bytes());
        } else {
            let page_dict =
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 5 0 R >>";
            push_obj(&mut out, &mut offsets, entry.page_id, page_dict);
        }
    }

    let xref_offset = out.len();
    let total_objs = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {total_objs}\n0000000000 65535 f \n").as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {total_objs} /Root 1 0 R /Info 6 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

/// Seven-page PDF with identical accented (`résumé`, `WinAnsi` `\351`) passages
/// on pages 2 and 7 around a scanned page 3 and blank pages 4..=6.
fn seven_page_pdf_fixture(title: &str) -> Vec<u8> {
    let page1 = concat!(
        "BT /F1 20 Tf 72 720 Td (Quarterly Report) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (See [Docs]\\(https://example.test/a\\) for notes.) Tj ET\n",
    );
    let repeated = concat!(
        "BT /F1 16 Tf 72 720 Td (Findings) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Repeated r\\351sum\\351 observation holds steady.) Tj ET\n",
    );
    build_synthetic_pdf(
        &[
            PdfPageSpec::Text(page1),
            PdfPageSpec::Text(repeated),
            PdfPageSpec::Scanned,
            PdfPageSpec::Blank,
            PdfPageSpec::Blank,
            PdfPageSpec::Blank,
            PdfPageSpec::Text(repeated),
        ],
        title,
    )
}

/// Minimal loopback HTTP/1.1 fixture serving versioned PDFs and a 403 endpoint
/// while counting every HTTP request per path to prove zero hidden fetches.
#[expect(
    clippy::disallowed_types,
    reason = "loopback PDF fixture listens outside the engine (ADR 0060)"
)]
struct PdfFixtureSite {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    v1_hits: Arc<AtomicUsize>,
    v2_hits: Arc<AtomicUsize>,
    protected_hits: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

#[expect(
    clippy::disallowed_types,
    reason = "loopback PDF fixture reads/writes raw TcpStream outside the engine (ADR 0060)"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "loopback PDF fixture runs on its own OS thread outside the engine (ADR 0060)"
)]
impl PdfFixtureSite {
    fn start(v1: Vec<u8>, v2: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback PDF fixture");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let v1_hits = Arc::new(AtomicUsize::new(0));
        let v2_hits = Arc::new(AtomicUsize::new(0));
        let protected_hits = Arc::new(AtomicUsize::new(0));

        let stop_loop = Arc::clone(&stop);
        let v1_count = Arc::clone(&v1_hits);
        let v2_count = Arc::clone(&v2_hits);
        let prot_count = Arc::clone(&protected_hits);

        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let mut buf = [0_u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                match path {
                    "/v1.pdf" => {
                        v1_count.fetch_add(1, Ordering::AcqRel);
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            v1.len()
                        );
                        let _ = stream.write_all(&v1);
                    }
                    "/v2.pdf" => {
                        v2_count.fetch_add(1, Ordering::AcqRel);
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            v2.len()
                        );
                        let _ = stream.write_all(&v2);
                    }
                    "/protected.pdf" => {
                        prot_count.fetch_add(1, Ordering::AcqRel);
                        let body = b"forbidden";
                        let _ = write!(
                            stream,
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(body);
                    }
                    _ => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    }
                }
            }
        });

        Self {
            addr,
            stop,
            v1_hits,
            v2_hits,
            protected_hits,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://pdf-passages.test:{}{path}", self.addr.port())
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "loopback PDF fixture wakes its accept loop on drop (ADR 0060)"
)]
impl Drop for PdfFixtureSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// End-to-end Foxhound PDF passage provenance (`#4865` / spec `#4757`):
/// distinguishes identical accented (`résumé`) passages on pages 2 and 7 across
/// an unavailable scanned page 3 without shifting page numbers, verifies plain
/// output emits no fingerprint, rejects swapped page / unavailable-crossing /
/// bisected-`é` / changed-extractor / mismatched-excerpt / changed-source with
/// `passage_invalid`, enforces selection budgeting & link numbering, handles
/// `$/cancel` cleanly, respects `403` authorization and `page.close`, and never
/// triggers a hidden HTTP fetch.
#[test]
fn pdf_passages_distinguish_repeated_pages_reject_mutations_and_never_fetch() {
    let env = TestEnv::new();
    let v1_bytes = seven_page_pdf_fixture("Audit v1");
    let v2_bytes = seven_page_pdf_fixture("Audit v2");
    let v1_sha = sha256_hex(&v1_bytes);
    assert_ne!(v1_sha, sha256_hex(&v2_bytes));

    let site = PdfFixtureSite::start(v1_bytes, v2_bytes);
    let mut engine = crate::attached(&env);
    let run_id = "pdf-passages-4865";
    let settings = json!({
        "fetch": { "tier": "http" },
        "network": { "resolve": { "pdf-passages.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["pdf-passages.test"] },
        "politeness": { "domain": { "delay": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let labels = json!({
        "pdf": { "settings": { "crawl": { "content_types": ["application/pdf"] } } }
    });
    let seeds = vec![
        json!({ "url": site.url("/v1.pdf"), "label": "pdf" }),
        json!({ "url": site.url("/v2.pdf"), "label": "pdf" }),
        json!({ "url": site.url("/protected.pdf"), "label": "pdf" }),
    ];

    let mut handled_paths = Vec::new();
    let mut v1_cite_p7: Option<Value> = None;
    let mut v2_changed_err: Option<Value> = None;

    let finished = crawl_declaring(
        &mut engine,
        run_id,
        &seeds,
        &labels,
        &settings,
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let url = handle["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let page_id = handle["page_id"].clone();

            if url.ends_with("/v1.pdf") {
                handled_paths.push("/v1.pdf");

                // 1. Plain output has no passage fingerprint.
                let plain = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "markdown": true, "text": true } }),
                );
                assert!(plain.get("result").is_some(), "{plain}");
                assert!(
                    plain["result"].get("passages").is_none()
                        && plain["result"].get("resolved").is_none(),
                    "plain PDF formats must not emit passages or resolved: {plain}"
                );
                assert_eq!(site.v1_hits.load(Ordering::Acquire), 1);

                // 2. Repeated passages on pages 2 and 7 across unavailable page 3.
                let extracted = inside.call(
                    "page.formats",
                    &json!({
                        "page_id": page_id,
                        "formats": { "markdown": true, "passages": true }
                    }),
                );
                let res = &extracted["result"];
                let md = res["markdown"].as_str().expect("markdown present");
                let passages = &res["passages"];
                assert_eq!(passages["source_sha256"], v1_sha, "{extracted}");
                assert_eq!(
                    passages["extraction"]["extractor"], "pdf_reader",
                    "{extracted}"
                );
                let unavail = passages["unavailable_ranges"]
                    .as_array()
                    .expect("unavailable_ranges array");
                assert_eq!(unavail.len(), 1, "{extracted}");
                assert_eq!(unavail[0]["page"], 3, "{extracted}");
                assert_eq!(unavail[0]["reason"], "scanned_no_selectable_text");

                let repeated: Vec<&Value> = passages["passages"]
                    .as_array()
                    .expect("passages array")
                    .iter()
                    .filter(|p| p["excerpt"] == "Repeated résumé observation holds steady.")
                    .collect();
                assert_eq!(repeated.len(), 2, "{extracted}");
                assert_eq!(repeated[0]["page"], 2, "{extracted}");
                assert_eq!(repeated[1]["page"], 7, "{extracted}");
                let cite_p2 = repeated[0]["citation"].clone();
                let cite_p7 = repeated[1]["citation"].clone();
                assert_ne!(cite_p2["start"], cite_p7["start"]);

                let p2_start = usize::try_from(cite_p2["start"].as_u64().unwrap()).unwrap();
                let p2_end = usize::try_from(cite_p2["end"].as_u64().unwrap()).unwrap();
                let p7_start = usize::try_from(cite_p7["start"].as_u64().unwrap()).unwrap();
                let p7_end = usize::try_from(cite_p7["end"].as_u64().unwrap()).unwrap();
                assert_eq!(
                    &md[p2_start..p2_end],
                    "Repeated résumé observation holds steady."
                );
                assert_eq!(
                    &md[p7_start..p7_end],
                    "Repeated résumé observation holds steady."
                );

                // 3. Resolve page 2 and page 7 independently.
                let res_p2 = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": cite_p2 }),
                );
                assert_eq!(res_p2["result"]["resolved"]["page"], 2, "{res_p2}");
                assert_eq!(
                    res_p2["result"]["resolved"]["start"], cite_p2["start"],
                    "{res_p2}"
                );
                let res_p7 = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": cite_p7 }),
                );
                assert_eq!(res_p7["result"]["resolved"]["page"], 7, "{res_p7}");
                assert_eq!(
                    res_p7["result"]["resolved"]["start"], cite_p7["start"],
                    "{res_p7}"
                );

                // 4. Typed PASSAGE_INVALID rejections.
                let mut wrong_page = cite_p7.clone();
                wrong_page["page"] = json!(2);
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": wrong_page }),
                );
                assert_eq!(
                    (
                        &err["error"]["data"]["code"],
                        &err["error"]["data"]["reason"]
                    ),
                    (&json!("passage_invalid"), &json!("invalid_range")),
                    "{err}"
                );

                let crossing = json!({
                    "source_sha256": v1_sha,
                    "extraction": passages["extraction"]["id"],
                    "start": cite_p2["start"],
                    "end": cite_p7["end"],
                    "unit": "utf8_bytes",
                });
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": crossing }),
                );
                assert_eq!(
                    (
                        &err["error"]["data"]["code"],
                        &err["error"]["data"]["reason"]
                    ),
                    (&json!("passage_invalid"), &json!("unavailable_content")),
                    "{err}"
                );

                let accent_offset = "Repeated résumé observation holds steady."
                    .find('é')
                    .expect("accented é present");
                let mut bisected = cite_p7.clone();
                bisected["start"] =
                    json!(cite_p7["start"].as_u64().unwrap() + accent_offset as u64 + 1);
                bisected["excerpt"] = Value::Null;
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": bisected }),
                );
                assert_eq!(
                    (
                        &err["error"]["data"]["code"],
                        &err["error"]["data"]["reason"]
                    ),
                    (&json!("passage_invalid"), &json!("invalid_range")),
                    "{err}"
                );

                let mut wrong_extractor = cite_p7.clone();
                wrong_extractor["extraction"] =
                    json!("dom_smoothie@1|main|retry|rules:1|clean:none");
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": wrong_extractor }),
                );
                assert_eq!(
                    (
                        &err["error"]["data"]["code"],
                        &err["error"]["data"]["reason"]
                    ),
                    (&json!("passage_invalid"), &json!("extraction_mismatch")),
                    "{err}"
                );

                let mut wrong_excerpt = cite_p7.clone();
                wrong_excerpt["excerpt"] = json!("Different text");
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": wrong_excerpt }),
                );
                assert_eq!(
                    (
                        &err["error"]["data"]["code"],
                        &err["error"]["data"]["reason"]
                    ),
                    (&json!("passage_invalid"), &json!("excerpt_mismatch")),
                    "{err}"
                );

                // 5. Selection budgeting + numbered_links preserves canonical citations.
                let budgeted = inside.call(
                    "page.formats",
                    &json!({
                        "page_id": page_id,
                        "formats": {
                            "markdown": { "content": "full", "numbered_links": true },
                            "passages": true
                        },
                        "selection": {
                            "query": "résumé",
                            "rank": "keyword",
                            "max_tokens": 40,
                            "token_count": "estimate",
                            "numbered_links": true
                        }
                    }),
                );
                assert!(
                    budgeted["result"]["markdown"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("[1]: https://example.test/a"),
                    "{budgeted}"
                );
                let budget = &budgeted["result"]["passages"]["budget"];
                assert_eq!(budget["used"]["mode"], "estimate", "{budgeted}");
                assert!(
                    budget["used"]["tokens"].as_u64().unwrap() <= 40,
                    "{budgeted}"
                );
                let chunk_cite =
                    budgeted["result"]["passages"]["chunks"][0]["citations"][0].clone();
                let chunk_resolved = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": chunk_cite }),
                );
                assert!(chunk_resolved.get("result").is_some(), "{chunk_resolved}");

                // 6. $/cancel on page.formats settles cleanly without breaking the page.
                inside.engine().send(&json!({
                    "jsonrpc": "2.0",
                    "id": "cancel-pdf-formats",
                    "method": "page.formats",
                    "params": { "page_id": page_id, "formats": {}, "resolve": cite_p7 },
                }));
                inside.engine().send(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": "cancel-pdf-formats" },
                }));
                let cancelled_reply = inside.engine().next().expect("reply to cancelled formats");
                assert_eq!(
                    cancelled_reply["id"], "cancel-pdf-formats",
                    "{cancelled_reply}"
                );
                assert!(
                    cancelled_reply.get("result").is_some()
                        || cancelled_reply["error"]["data"]["code"] == "call_cancelled",
                    "unexpected $/cancel outcome: {cancelled_reply}"
                );

                // 7. page.close invalidates access without a hidden HTTP fetch.
                let closed = inside.call("page.close", &json!({ "page_id": page_id }));
                assert!(closed.get("result").is_some(), "{closed}");
                let after_close = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": cite_p7 }),
                );
                assert!(after_close.get("error").is_some(), "{after_close}");
                assert_eq!(site.v1_hits.load(Ordering::Acquire), 1);

                v1_cite_p7 = Some(cite_p7);
            } else if url.ends_with("/v2.pdf") {
                handled_paths.push("/v2.pdf");
                let cite_from_v1 = v1_cite_p7
                    .as_ref()
                    .expect("v1 handled before v2 with concurrency=1");
                let err = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": {}, "resolve": cite_from_v1 }),
                );
                v2_changed_err = Some(err);
            } else {
                handled_paths.push("/unexpected");
            }

            json!({ "result": {} })
        },
    );
    let ended = ended(&mut engine, run_id);
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(handled_paths, vec!["/v1.pdf", "/v2.pdf"]);
    assert_eq!(ended["/v1.pdf"], json!(["succeeded", null, null, 1]));
    assert_eq!(ended["/v2.pdf"], json!(["succeeded", null, null, 1]));
    assert_ne!(ended["/protected.pdf"][0], json!("succeeded"), "{ended:?}");

    let changed = v2_changed_err.expect("v2 source_changed error captured");
    assert_eq!(
        (
            &changed["error"]["data"]["code"],
            &changed["error"]["data"]["reason"],
        ),
        (&json!("passage_invalid"), &json!("source_changed")),
        "{changed}"
    );

    // Every endpoint fetched exactly once: zero hidden fetches on resolve, rejections, close, or 403.
    assert_eq!(site.v1_hits.load(Ordering::Acquire), 1);
    assert_eq!(site.v2_hits.load(Ordering::Acquire), 1);
    assert_eq!(site.protected_hits.load(Ordering::Acquire), 1);
}

/// Code-free `crawl.read` with `formats: { passages: true }` against an
/// explicitly selected `application/pdf` passes `pages` Dataset schema
/// validation without fabricating `main_content` (`#4865`).
#[test]
fn code_free_crawl_read_extracts_pdf_passages_against_pages_schema() {
    let env = TestEnv::new();
    let v1_bytes = seven_page_pdf_fixture("Code-free passages");
    let v1_sha = sha256_hex(&v1_bytes);
    let site = PdfFixtureSite::start(v1_bytes.clone(), v1_bytes);
    let mut engine = crate::attached(&env);

    let reply = engine.call(
        "read-pdf-passages",
        "crawl.read",
        &json!({
            "run_id": "pdf-read-passages-4865",
            "url": site.url("/v1.pdf"),
            "formats": { "passages": true },
            "settings": {
                "fetch": { "tier": "http" },
                "crawl": { "content_types": ["application/pdf"] },
                "network": { "resolve": { "pdf-passages.test": ["127.0.0.1"] } },
                "egress": { "private_ranges": ["pdf-passages.test"] },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }
        }),
        &mut |handle| panic!("crawl.read must not dispatch handler calls: {handle}"),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let passages = &reply["result"]["passages"];
    assert_eq!(passages["source_sha256"], v1_sha, "{reply}");
    assert_eq!(passages["extraction"]["extractor"], "pdf_reader", "{reply}");
    let items = passages["passages"].as_array().expect("passages array");
    assert!(
        items
            .iter()
            .any(|p| p["page"] == 2 && p["excerpt"] == "Repeated résumé observation holds steady."),
        "{reply}"
    );
    assert!(
        items
            .iter()
            .any(|p| p["page"] == 7 && p["excerpt"] == "Repeated résumé observation holds steady."),
        "{reply}"
    );
    assert_eq!(site.v1_hits.load(Ordering::Acquire), 1);
}

/// A mixed crawl invokes a content-type Extractor Plugin ONLY for authorized,
/// exact-selected matching content types (`selects_exact`), leaves HTML and
/// unmatched types intact, caches the single Plugin invocation across repeated
/// `page.formats` calls on the same page, and refuses DOM calls with
/// `response_not_document` (ADRs 0033 and 0119; spec #4755, #4860).
///
/// Covers: `story:6-264`, `setting:crawl.content_types`, `operation:page.formats`, `error:response_not_document`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "loopback fixture server listens on raw TcpListener/AtomicBool outside the engine (ADR 0060)"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test runs loopback fixture thread, installs scripted Plugin bundle, and reads trace/plugin-calls.jsonl after engine exit"
)]
fn mixed_crawl_invokes_content_type_extractor_plugin_only_once_for_authorized_matching_type() {
    use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
    use goodfetch_test_client::HomeLayout;
    use goodfetch_test_support::{Tool, tools};

    let env = TestEnv::new();
    let policy = HomeLayout::of(env.home()).operator_policy();
    std::fs::create_dir_all(policy.parent().unwrap()).unwrap();
    std::fs::write(
        &policy,
        "version = \"0.1\"\n\n[settings.plugins.json-ext]\nallow = true\n",
    )
    .unwrap();
    let bundle = env.home().join("plugins").join("json-ext").join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    std::fs::copy(scripted, bundle.join("plugin")).unwrap();
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "json-ext",
            "version": "1.0.0",
            "kinds": [{ "kind": "extract", "capabilities": [] }],
            "content_types": ["application/vnd.acme.report+bin"],
            "network_level": "none",
        },
        "answers": {
            "extract.content": {
                "result": {
                    "title": "JSON Payload",
                    "text": "Structured JSON text",
                    "markdown": "# JSON Payload\n\nStructured JSON text",
                    "metadata": { "reader": "json_ext" }
                }
            }
        }
    });
    std::fs::write(bundle.join("script.json"), script.to_string()).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": "json-ext",
        "version": "1.0.0",
        "kinds": ["extract"],
        "content_types": ["application/vnd.acme.report+bin"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();

    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let raw_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let raw_addr = raw_listener.local_addr().unwrap();
    let raw_stop = Arc::new(AtomicBool::new(false));
    let raw_stop_loop = Arc::clone(&raw_stop);
    let raw_thread = thread::spawn(move || {
        for incoming in raw_listener.incoming() {
            if raw_stop_loop.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else {
                break;
            };
            let mut buf = [0_u8; 1024];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..n]);
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (ct, payload): (&str, &[u8]) = if path == "/custom.acme" {
                ("application/vnd.acme.report+bin", b"ACME-REPORT-v1")
            } else {
                (
                    "image/png",
                    &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00],
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(payload);
        }
    });
    let mut engine = engine(&env);
    let run_id = "mixed-plugin-crawl";
    let html_url = proving_ground.url(FILES, "/files");
    let custom_url = format!("http://raw-image.test:{}/custom.acme", raw_addr.port());
    let zip_url = proving_ground.url(FILES, "/files/archive.zip");
    let png_url = format!("http://raw-image.test:{}/logo.png", raw_addr.port());
    let pdf_url = proving_ground.url(FILES, "/files/report.pdf");
    let label = json!({
        "settings": {
            "crawl": {
                "content_types": ["text/html", "application/vnd.acme.report+bin", "application/zip", "image/png"]
            }
        }
    });
    let mut crawl_settings = on(&proving_ground, "http", &json!({}));
    crawl_settings["network"]["resolve"]["raw-image.test"] = json!(["127.0.0.1"]);
    crawl_settings["egress"]["private_ranges"]
        .as_array_mut()
        .unwrap()
        .push(json!("raw-image.test"));

    let mut seen: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        run_id,
        &[
            json!({ "url": html_url, "label": "mixed" }),
            json!({ "url": custom_url, "label": "mixed" }),
            json!({ "url": zip_url, "label": "mixed" }),
            json!({ "url": png_url, "label": "mixed" }),
            json!({ "url": pdf_url, "label": "mixed" }),
        ],
        &json!({ "mixed": label }),
        &crawl_settings,
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let url = handle["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let page_id = handle["page_id"].clone();
            if url.ends_with("/custom.acme") {
                // Call `page.formats` twice on the same page to verify single cached Plugin call.
                let first = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "markdown": true } }),
                );
                let second = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "text": true, "metadata": true } }),
                );
                let dom_call = inside.call("page.content", &json!({ "page_id": page_id }));
                seen.insert(url, vec![first, second, dom_call]);
            } else if url.ends_with("/files/archive.zip") || url.ends_with("/logo.png") {
                let formats = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "markdown": true } }),
                );
                let dom_call = inside.call("page.content", &json!({ "page_id": page_id }));
                seen.insert(url, vec![formats, dom_call]);
            } else {
                let formats = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "markdown": true } }),
                );
                seen.insert(url, vec![formats]);
            }
            json!({ "result": {} })
        },
    );
    raw_stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(raw_addr);
    let _ = raw_thread.join();
    let outcomes = ended(&mut engine, run_id);
    assert!(engine.finished());
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    assert_eq!(outcomes["/files"], json!(["succeeded", null, null, 1]));
    assert_eq!(
        outcomes["/custom.acme"],
        json!(["succeeded", null, null, 1])
    );
    assert_eq!(
        outcomes["/files/archive.zip"],
        json!(["succeeded", null, null, 1])
    );
    assert_eq!(outcomes["/logo.png"], json!(["succeeded", null, null, 1]));
    assert_eq!(
        outcomes["/files/report.pdf"],
        json!(["skipped", "content_type", null, 1])
    );

    // HTML read by built-in reader.
    let html_formats = &seen[&html_url][0];
    assert!(
        html_formats["result"]["markdown"].is_string(),
        "{html_formats}"
    );

    // Custom MIME type read by `json-ext` Plugin across two `page.formats` calls, DOM call refused.
    let json_first = &seen[&custom_url][0];
    let json_second = &seen[&custom_url][1];
    let json_dom = &seen[&custom_url][2];
    assert_eq!(
        json_first["result"]["markdown"], "# JSON Payload\n\nStructured JSON text",
        "{json_first}"
    );
    assert_eq!(
        json_first["result"]["text_status"], "present",
        "{json_first}"
    );
    assert_eq!(
        json_second["result"]["text"], "Structured JSON text",
        "{json_second}"
    );
    assert_eq!(
        json_second["result"]["metadata"]["title"], "JSON Payload",
        "{json_second}"
    );
    assert_eq!(
        json_second["result"]["metadata"]["meta"]["reader"], "json_ext",
        "{json_second}"
    );
    assert_eq!(
        json_dom["error"]["data"]["code"], "response_not_document",
        "{json_dom}"
    );

    // ZIP read by built-in archive reader (#4858), while DOM calls stay refused.
    let zip_formats = &seen[&zip_url][0];
    let zip_dom = &seen[&zip_url][1];
    assert!(
        zip_formats["result"]["markdown"].is_string(),
        "built-in archive reader serves page.formats for selected ZIP: {zip_formats}"
    );
    assert_eq!(
        zip_dom["error"]["data"]["code"], "response_not_document",
        "{zip_dom}"
    );

    // PNG has neither a built-in reader nor a matching Extractor Plugin -> `response_not_document`.
    let png_formats = &seen[&png_url][0];
    let png_dom = &seen[&png_url][1];
    assert_eq!(
        png_formats["error"]["data"]["code"], "response_not_document",
        "{png_formats}"
    );
    assert_eq!(
        png_dom["error"]["data"]["code"], "response_not_document",
        "{png_dom}"
    );

    // Plugin trace proves `json-ext` was invoked EXACTLY ONCE across the whole mixed crawl.
    let trace_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
    let calls: Vec<Value> = std::fs::read_to_string(&trace_path)
        .unwrap_or_else(|err| panic!("missing {}: {err}", trace_path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "Plugin must be invoked exactly once across mixed crawl & repeated page.formats: {calls:?}"
    );
    assert_eq!(calls[0]["plugin"], "json-ext");
    assert_eq!(calls[0]["method"], "extract.content");
}

/// Real HTTP crawl of a CSV feed and an XML catalog with `crawl.feed_dataset`
/// and `crawl.feed_node_selector` stages 1 Record per row/node into the
/// declared feed Dataset while keeping `pages` intact and serving cached
/// `page.formats` (`#4857`).
///
/// Covers: `setting:crawl.feed_dataset`, `setting:crawl.feed_node_selector`, `setting:crawl.content_types`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "loopback HTTP feed fixture listens on raw TcpListener/AtomicBool outside the engine (ADR 0060)"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "loopback HTTP feed fixture runs on its own OS thread outside the engine (ADR 0060)"
)]
fn http_crawl_stages_csv_and_xml_feeds_into_declared_dataset_keeping_pages_intact() {
    let env = TestEnv::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let server = thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_loop.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else {
                break;
            };
            let mut buf = [0_u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..n]);
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (ct, body): (&str, &[u8]) = match path {
                "/items.csv" => (
                    "text/csv; charset=utf-8",
                    b"sku,qty\nA1,2\nA1,2\nB2,5\n",
                ),
                "/catalog.xml" => (
                    "application/xml; charset=utf-8",
                    br#"<?xml version="1.0" encoding="utf-8"?><catalog><products><product><sku>X9</sku><title>Desk</title></product><product><sku>Y4</sku><title>Lamp</title></product></products></catalog>"#,
                ),
                _ => ("text/plain", b"not found"),
            };
            let status = if matches!(path, "/items.csv" | "/catalog.xml") {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    });

    let mut engine = crate::attached(&env);
    let run_id = "http-feed-staging-4857";
    let csv_url = format!("http://feeds-it.test:{}/items.csv", addr.port());
    let xml_url = format!("http://feeds-it.test:{}/catalog.xml", addr.port());
    let params = json!({
        "run_id": run_id,
        "seeds": [
            { "url": csv_url, "label": "csv_label" },
            { "url": xml_url, "label": "xml_label" }
        ],
        "labels": {
            "csv_label": {
                "settings": {
                    "crawl": {
                        "content_types": ["text/csv"],
                        "feed_dataset": "feed_items"
                    }
                }
            },
            "xml_label": {
                "settings": {
                    "crawl": {
                        "content_types": ["application/xml"],
                        "feed_dataset": "feed_items",
                        "feed_node_selector": "/catalog/products/product"
                    }
                }
            }
        },
        "datasets": [
            { "name": "pages" },
            { "name": "feed_items" }
        ],
        "settings": {
            "fetch": { "tier": "http" },
            "network": { "resolve": { "feeds-it.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["feeds-it.test"] },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false }
        }
    });

    let mut page_formats_seen = BTreeMap::new();
    let finished = crawl_from(
        &mut engine,
        &params,
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let url = handle["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let formats = inside.call(
            "page.formats",
            &json!({ "page_id": handle["page_id"], "formats": { "markdown": true, "text": true } }),
        );
            page_formats_seen.insert(url.clone(), formats);
            let pushed = inside.call(
                "crawl_request.push",
                &json!({
                    "run_id": run_id,
                    "crawl_request_id": handle["crawl_request"]["id"],
                    "lease_epoch": handle["lease_epoch"],
                    "dataset": "pages",
                    "records": [{ "url": url }]
                }),
            );
            assert!(
                pushed["result"].is_object(),
                "crawl_request.push into pages failed: {pushed}"
            );
            json!({ "result": {} })
        },
    );
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    let _ = server.join();
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    let pages_res = engine.call(
        "pages",
        "dataset.page",
        &json!({ "run_id": run_id, "dataset": "pages" }),
        &mut |_| None,
    );
    let feed_res = engine.call(
        "feed_items",
        "dataset.page",
        &json!({ "run_id": run_id, "dataset": "feed_items" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let pages_rows = pages_res["result"]["records"].as_array().unwrap();
    let feed_rows = feed_res["result"]["records"].as_array().unwrap();
    assert_eq!(pages_rows.len(), 2, "{pages_res}");
    assert_eq!(
        feed_rows.len(),
        5,
        "3 CSV rows + 2 XML product nodes: {feed_res}"
    );
    assert!(
        page_formats_seen[&csv_url]["result"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("A1"),
        "{:?}",
        page_formats_seen[&csv_url]
    );
    assert!(
        page_formats_seen[&xml_url]["result"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Desk"),
        "{:?}",
        page_formats_seen[&xml_url]
    );
}

/// Real HTTP crawl of explicitly selected non-PDF documents (`text/markdown`
/// and `text/csv`) proves `page.formats` honors `markdown: { numbered_links: true }`
/// across non-PDF families while leaving default `markdown: true` unnumbered
/// (`#5152`, `#5160`).
///
/// Covers: `setting:crawl.content_types`, `operation:page.formats`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "loopback HTTP fixture listens on raw TcpListener/AtomicBool outside the engine (ADR 0060)"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "loopback HTTP fixture runs on its own OS thread outside the engine (ADR 0060)"
)]
fn http_crawl_selected_non_pdf_documents_honor_numbered_links_on_page_formats() {
    let env = TestEnv::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let server = thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_loop.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else {
                break;
            };
            let mut buf = [0_u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..n]);
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (ct, body): (&str, &[u8]) = match path {
                "/guide.md" => (
                    "text/markdown; charset=utf-8",
                    b"# Guide\n\nSee [Alpha](https://example.test/alpha) and [Beta](https://example.test/beta).\n",
                ),
                "/links.csv" => (
                    "text/csv; charset=utf-8",
                    b"name,doc\nOne,[Spec](https://example.test/spec)\n",
                ),
                _ => ("text/plain", b"not found"),
            };
            let status = if matches!(path, "/guide.md" | "/links.csv") {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    });

    let mut engine = crate::attached(&env);
    let run_id = "http-non-pdf-numbered-links-5160";
    let md_url = format!("http://docs-it.test:{}/guide.md", addr.port());
    let csv_url = format!("http://docs-it.test:{}/links.csv", addr.port());
    let params = json!({
        "run_id": run_id,
        "seeds": [
            { "url": md_url, "label": "docs" },
            { "url": csv_url, "label": "docs" }
        ],
        "labels": {
            "docs": {
                "settings": {
                    "crawl": {
                        "content_types": ["text/markdown", "text/csv"]
                    }
                }
            }
        },
        "datasets": [{ "name": "pages" }],
        "settings": {
            "fetch": { "tier": "http" },
            "network": { "resolve": { "docs-it.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["docs-it.test"] },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false }
        }
    });

    let mut seen = BTreeMap::new();
    let finished = crawl_from(
        &mut engine,
        &params,
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let url = handle["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let page_id = &handle["page_id"];
            let plain = inside.call(
                "page.formats",
                &json!({ "page_id": page_id, "formats": { "markdown": true } }),
            );
            let numbered = inside.call(
                "page.formats",
                &json!({
                    "page_id": page_id,
                    "formats": { "markdown": { "content": "full", "numbered_links": true } }
                }),
            );
            let passages_err = inside.call(
                "page.formats",
                &json!({ "page_id": page_id, "formats": { "passages": true } }),
            );
            seen.insert(url, (plain, numbered, passages_err));
            json!({ "result": {} })
        },
    );
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    let _ = server.join();
    assert!(engine.finished());
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");

    let (md_plain, md_numbered, md_passages_err) = &seen[&md_url];
    let md_plain_str = md_plain["result"]["markdown"].as_str().unwrap_or_default();
    let md_numbered_str = md_numbered["result"]["markdown"]
        .as_str()
        .unwrap_or_default();
    assert!(
        md_plain_str.contains("[Alpha](https://example.test/alpha)"),
        "plain markdown keeps inline links: {md_plain}"
    );
    assert!(
        !md_plain_str.contains("[1]: https://example.test/alpha"),
        "plain markdown must not number links: {md_plain}"
    );
    assert!(
        md_numbered_str.contains("[1]: https://example.test/alpha")
            && md_numbered_str.contains("[2]: https://example.test/beta"),
        "numbered_links: true must rewrite inline links for text/markdown: {md_numbered}"
    );
    assert_eq!(
        md_passages_err["error"]["data"]["code"], "convert_format_unsupported",
        "{md_passages_err}"
    );
    assert_eq!(
        md_passages_err["error"]["data"]["reason"], "incompatible_formats",
        "{md_passages_err}"
    );

    let (csv_plain, csv_numbered, _) = &seen[&csv_url];
    let csv_plain_str = csv_plain["result"]["markdown"].as_str().unwrap_or_default();
    let csv_numbered_str = csv_numbered["result"]["markdown"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !csv_plain_str.contains("[1]: https://example.test/spec"),
        "plain CSV markdown must not number links: {csv_plain}"
    );
    assert!(
        csv_numbered_str.contains("[1]: https://example.test/spec"),
        "numbered_links: true must rewrite inline links for text/csv: {csv_numbered}"
    );
}
