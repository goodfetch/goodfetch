//! Page API conformance cases for `#3287`: program file uploads (`run.upload_file`,
//! `locator.set_input_files`) and file choosers (`page.on` `"file_chooser"` ->
//! `page.file_chooser` -> `file_chooser.set_files`) through `DOM.setFileInputFiles`
//! (ADRs 0056 and 0085; SA-13; pitfall B23; `story:5-36`).

use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::connection::{CALL_CANCELLED, CANCEL};
use goodfetch_protocol::events::{CREDIT, EVENTS};
use goodfetch_protocol::journey::TaskId;
use goodfetch_protocol::page::actions::LOCATOR_SET_INPUT_FILES;
use goodfetch_protocol::page::events::PAGE_ON;
use goodfetch_protocol::page::files::{
    FILE_CHOOSER_SET_FILES, PAGE_FILE_CHOOSER, RUN_UPLOAD_FILE, UPLOAD_CHUNK,
};
use goodfetch_protocol::page::functions::PAGE_EVALUATE;
use goodfetch_protocol::page::{LOCATOR_CLICK, PAGE_GOTO, TARGET_UNSUPPORTED};
use goodfetch_protocol::result_document::OracleOutcome;
use serde_json::{Value, json};

use super::super::{Checks, Site, finish_run, new_page, poll, start_run};
use crate::EngineTarget;
use crate::protocol::connection::{Connection, Gone, code_of};
use crate::protocol::target::BROWSER_DEADLINE;
use crate::proving_ground::Submission;

const EFFECT_WAIT: Duration = Duration::from_secs(10);
const UPLOAD_PAYLOAD: &[u8] = b"goodfetch-upload\n";
const UPLOAD_SHA256: &str = "32bb1ba754815048e0daa2bb6e18edaf7b309f46d765e484264ca608356c54cb";

fn eval_value(connection: &mut Connection, page_id: &Value, function: &str) -> Result<Value, Gone> {
    let answer = connection.call(
        PAGE_EVALUATE.name,
        &json!({ "page_id": page_id, "function": function, "world": "isolated" }),
    )?;
    Ok(answer["result"]["value"].clone())
}

fn verify_oracle(site: &Site, task: &str, checks: &mut Checks) {
    let task_id = TaskId::try_from(task.to_owned()).expect("invariant: valid Proving ground task");
    let verdict = poll::try_until(
        EFFECT_WAIT,
        Duration::from_millis(100),
        || {
            site.proving_ground
                .judge::<Value>(&Submission {
                    task: &task_id,
                    status: "success",
                    records: &[],
                })
                .map(|answer| answer.outcome)
        },
        |outcome| *outcome == OracleOutcome::Verified,
    );
    checks.check(
        format!("Proving ground oracle verifies `{task}`"),
        verdict.ok() == Some(OracleOutcome::Verified),
    );
}

/// Streams `bytes` into `run_id` through `run.upload_file` + `$/upload_chunk`
/// under `$/credit` flow control, returning the `run.upload_file` answer.
fn stream_upload(
    connection: &mut Connection,
    run_id: &str,
    name: &str,
    mime_type: Option<&str>,
    bytes: &[u8],
    chunk_size: usize,
) -> Result<Value, Gone> {
    let mut params = json!({ "run_id": run_id, "name": name });
    if let Some(mime) = mime_type {
        params["mime_type"] = json!(mime);
    }
    let id = connection.request(RUN_UPLOAD_FILE.name, &params)?;

    let mut chunks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(chunk_size.max(1)).collect()
    };
    let total_chunks = chunks.len();
    let mut sent = 0usize;
    let mut credits = 0u64;

    loop {
        let message = connection.next_within(BROWSER_DEADLINE)?;
        if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
            return Ok(message);
        }
        if message["method"] == CREDIT && message["params"]["id"] == json!(id) {
            credits = credits.saturating_add(message["params"]["credits"].as_u64().unwrap_or(0));
            while credits > 0 && sent < total_chunks {
                let chunk = chunks[sent];
                let end = sent + 1 == total_chunks;
                credits -= 1;
                sent += 1;
                connection.notify(
                    UPLOAD_CHUNK,
                    &json!({
                        "id": id,
                        "data_base64": BASE64.encode(chunk),
                        "end": end,
                    }),
                )?;
            }
            // Keep `chunks` alive only while chunks remain.
            if sent == total_chunks {
                chunks.clear();
            }
        }
    }
}

/// Covers: `story:5-36`, `operation:run.upload_file`, `operation:locator.set_input_files`.
#[expect(
    clippy::disallowed_methods,
    reason = "conformance case stages a local upload file in the test folder on its own thread"
)]
pub(super) fn set_input_files_uploads(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("navigation/6", "conformance-uploads-set-input-files");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;

    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        let went = connection.call(PAGE_GOTO.name, &json!({ "page_id": page_id, "url": url }))?;
        let loaded = went["result"]["response"]["status"] == 200;
        checks.check("`page.goto` loads `navigation/6`", loaded);
        if loaded {
            // 1. Streamed upload via `run.upload_file` (multi-chunk) -> `locator.set_input_files`
            let uploaded = stream_upload(
                connection,
                run_id,
                "upload.txt",
                Some("text/plain"),
                UPLOAD_PAYLOAD,
                7,
            )?;
            let upload_id = uploaded["result"]["upload_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            checks.check(
                "`run.upload_file` streams bytes under `$/credit` and returns matching size and SHA-256",
                !upload_id.is_empty()
                    && uploaded["result"]["name"] == json!("upload.txt")
                    && uploaded["result"]["size"] == json!(UPLOAD_PAYLOAD.len())
                    && uploaded["result"]["sha256"] == json!(UPLOAD_SHA256),
            );

            let set_streamed = connection.call(
                LOCATOR_SET_INPUT_FILES.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#file" },
                    "files": [{ "upload_id": upload_id }],
                }),
            )?;
            checks.check(
                "`locator.set_input_files` attaches streamed `upload_id`",
                set_streamed.get("result").is_some(),
            );
            verify_oracle(site, task, checks);

            // 2. In-memory and local-path uploads on a separate input so the
            //    `navigation/6` oracle keeps its single verified upload effect.
            let _ = eval_value(
                connection,
                &page_id,
                "() => { const el = document.createElement('input'); el.id = 'extra-file'; el.type = 'file'; document.body.appendChild(el); return true; }",
            )?;
            let set_mem = connection.call(
                LOCATOR_SET_INPUT_FILES.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#extra-file" },
                    "files": [{
                        "name": "memory.txt",
                        "mime_type": "text/plain",
                        "content_base64": BASE64.encode(b"in-memory-bytes\n"),
                    }],
                }),
            )?;
            let mem_read = eval_value(
                connection,
                &page_id,
                "async () => { const f = document.querySelector('#extra-file').files[0]; return f ? { name: f.name, text: await f.text() } : null; }",
            )?;
            checks.check(
                "`locator.set_input_files` attaches in-memory bytes with exact name and content",
                set_mem.get("result").is_some()
                    && mem_read == json!({ "name": "memory.txt", "text": "in-memory-bytes\n" }),
            );

            // 3. Local path upload (staged into the Run's directory for `DOM.setFileInputFiles`)
            let local_file = target.folder.join("conformance-upload.txt");
            let wrote = std::fs::write(&local_file, b"local-path-bytes\n").is_ok();
            let set_path = connection.call(
                LOCATOR_SET_INPUT_FILES.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#extra-file" },
                    "files": [{
                        "path": local_file.to_string_lossy(),
                        "name": "upload.txt",
                    }],
                }),
            )?;
            let path_read = eval_value(
                connection,
                &page_id,
                "async () => { const f = document.querySelector('#extra-file').files[0]; return f ? { name: f.name, text: await f.text() } : null; }",
            )?;
            let _ = std::fs::remove_file(&local_file);
            checks.check(
                "`locator.set_input_files` attaches a local `path` with exact name and content",
                wrote
                    && set_path.get("result").is_some()
                    && path_read == json!({ "name": "upload.txt", "text": "local-path-bytes\n" }),
            );
        }
    }

    finish_run(connection, run_id)
}

/// Reads messages on `connection` until a `page.file_chooser` event arrives on
/// `listen_id` (and optionally also collects the response to `click_id`).
fn wait_for_file_chooser(
    connection: &mut Connection,
    listen_id: i64,
    click_id: i64,
) -> Result<(Value, Value), Gone> {
    let mut click_answer: Option<Value> = None;
    let mut chooser_event: Option<Value> = None;
    while click_answer.is_none() || chooser_event.is_none() {
        let message = connection.next_within(BROWSER_DEADLINE)?;
        if message.get("method").is_none() && message.get("id") == Some(&json!(click_id)) {
            click_answer = Some(message);
            continue;
        }
        if message["method"] == EVENTS && message["params"]["id"] == json!(listen_id) {
            if let Some(events) = message["params"]["events"].as_array() {
                for event in events {
                    if event["event"] == PAGE_FILE_CHOOSER.name && chooser_event.is_none() {
                        chooser_event = Some(event["data"].clone());
                    }
                }
            }
        }
    }
    Ok((
        click_answer.expect("invariant: loop waits for click answer"),
        chooser_event.expect("invariant: loop waits for page.file_chooser event"),
    ))
}

/// Covers: `story:5-36`, `operation:page.on`, `event:page.file_chooser`,
/// `operation:file_chooser.set_files`, `operation:run.upload_file`,
/// `error:target_unsupported`.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous conformance harness measures wall-clock latency to assert immediate refusal"
)]
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case exercising single-file, wrong-multiplicity, and multi-file chooser flows"
)]
pub(super) fn file_chooser_event_and_set_files(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/35", "conformance-uploads-file-chooser");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;

    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        let went = connection.call(PAGE_GOTO.name, &json!({ "page_id": page_id, "url": url }))?;
        let loaded = went["result"]["response"]["status"] == 200;
        checks.check("`page.goto` loads `actionability/35`", loaded);
        if loaded {
            let listen_id = connection.request(
                PAGE_ON.name,
                &json!({ "page_id": page_id, "event": "file_chooser" }),
            )?;
            connection.notify(CREDIT, &json!({ "id": listen_id, "credits": 16 }))?;

            // 1. Clicking `#upload-file` intercepts the dialog and emits `page.file_chooser`.
            let click_id = connection.request(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#upload-file" } }),
            )?;
            let (clicked, chooser) = wait_for_file_chooser(connection, listen_id, click_id)?;
            let chooser_id = chooser["file_chooser_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            checks.check(
                "clicking `<input type=file>` emits `page.file_chooser` with `is_multiple: false`",
                clicked.get("result").is_some()
                    && !chooser_id.is_empty()
                    && chooser["page_id"] == page_id
                    && chooser["is_multiple"] == json!(false),
            );

            // 2. Passing 2 files to a single-file chooser fails immediately with `target_unsupported`.
            let before = Instant::now();
            let too_many = connection.call(
                FILE_CHOOSER_SET_FILES.name,
                &json!({
                    "file_chooser_id": chooser_id,
                    "files": [
                        { "name": "a.txt", "content_base64": BASE64.encode(b"a") },
                        { "name": "b.txt", "content_base64": BASE64.encode(b"b") },
                    ],
                }),
            )?;
            checks.check(
                "`file_chooser.set_files` with multiple files on a single-file chooser raises `target_unsupported` at once",
                code_of(&too_many) == &json!(TARGET_UNSUPPORTED.name)
                    && before.elapsed() < Duration::from_secs(3),
            );

            // 3. Streamed `run.upload_file` -> `file_chooser.set_files` attaches exact bytes.
            let uploaded = stream_upload(
                connection,
                run_id,
                "upload.txt",
                Some("text/plain"),
                UPLOAD_PAYLOAD,
                8,
            )?;
            let upload_id = uploaded["result"]["upload_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let set_single = connection.call(
                FILE_CHOOSER_SET_FILES.name,
                &json!({
                    "file_chooser_id": chooser_id,
                    "files": [{ "upload_id": upload_id }],
                }),
            )?;
            let single_file = eval_value(
                connection,
                &page_id,
                "async () => { const f = document.querySelector('#upload-file').files[0]; return f ? { name: f.name, text: await f.text() } : null; }",
            )?;
            checks.check(
                "`file_chooser.set_files` sets streamed file on `<input type=file>`",
                set_single.get("result").is_some()
                    && single_file == json!({ "name": "upload.txt", "text": "goodfetch-upload\n" }),
            );

            // 4. Multi-file `<input type="file" multiple>` chooser attaches multiple files.
            let _ = eval_value(
                connection,
                &page_id,
                "() => { const el = document.createElement('input'); el.id = 'multi'; el.type = 'file'; el.multiple = true; document.body.appendChild(el); return true; }",
            )?;
            let multi_click_id = connection.request(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#multi" } }),
            )?;
            let (multi_clicked, multi_chooser) =
                wait_for_file_chooser(connection, listen_id, multi_click_id)?;
            let multi_chooser_id = multi_chooser["file_chooser_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            checks.check(
                "clicking `<input type=file multiple>` emits `page.file_chooser` with `is_multiple: true`",
                multi_clicked.get("result").is_some()
                    && !multi_chooser_id.is_empty()
                    && multi_chooser["is_multiple"] == json!(true),
            );

            let set_multi = connection.call(
                FILE_CHOOSER_SET_FILES.name,
                &json!({
                    "file_chooser_id": multi_chooser_id,
                    "files": [
                        { "upload_id": upload_id },
                        { "name": "second.txt", "content_base64": BASE64.encode(b"second-bytes") },
                    ],
                }),
            )?;
            let multi_files = eval_value(
                connection,
                &page_id,
                "async () => Promise.all(Array.from(document.querySelector('#multi').files).map(async f => ({ name: f.name, text: await f.text() })))",
            )?;
            checks.check(
                "`file_chooser.set_files` attaches multiple files on a multi-file chooser",
                set_multi.get("result").is_some()
                    && multi_files
                        == json!([
                            { "name": "upload.txt", "text": "goodfetch-upload\n" },
                            { "name": "second.txt", "text": "second-bytes" },
                        ]),
            );

            // 5. Cancel `page.on` listener cleanly.
            connection.notify(CANCEL, &json!({ "id": listen_id }))?;
            let cancelled = connection.answer(listen_id)?.message;
            checks.check(
                "cancelling `page.on` `file_chooser` ends with `call_cancelled`",
                code_of(&cancelled) == &json!(CALL_CANCELLED.name),
            );
        }
    }

    finish_run(connection, run_id)
}
