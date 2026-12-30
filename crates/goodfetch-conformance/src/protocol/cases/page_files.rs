//! Page files conformance cases (ADR 0089; spec #580, ticket #806):
//! a Download started by an external library on a Lent page stays the Run's,
//! can be saved whole via `download.save_as` after the lent connection closes,
//! and is deleted with the Run on `run.discard`.

#[expect(
    clippy::disallowed_types,
    reason = "conformance case connects as an external CDP library to the Lent page's loopback WebSocket (ADR 0089)"
)]
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::download::{DOWNLOAD_SAVE_AS, DownloadSaved};
use goodfetch_protocol::events::{CREDIT, EVENTS_SUBSCRIBE};
use goodfetch_protocol::page::lend::PAGE_LEND;
use goodfetch_protocol::page::{CHUNK, PAGE_DOWNLOAD, PAGE_GOTO, PageDownload};
use goodfetch_protocol::result_document::OracleOutcome;
use goodfetch_protocol::run::{RUN_DISCARD, RUN_NOT_FOUND};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use super::exchange::Exchange;
use super::{Checks, Site, finish_run, start_run};
use crate::protocol::connection::{Connection, Gone, code_of};
use crate::protocol::target::{DEADLINE, EngineMode, EngineTarget};

const DOWNLOAD_TASK: &str = "files/3";
const CREDITS: u32 = 256;

/// A page files conformance case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    LentDownloadKeptAndSavedAfterClose,
    LentDownloadDeletedOnDiscard,
}

impl Case {
    /// The case a suite's case ID names.
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "a-download-started-on-a-lent-page-is-kept-with-the-run-and-saved-whole-after-close" => {
                Self::LentDownloadKeptAndSavedAfterClose
            }
            "a-lent-pages-download-is-deleted-with-the-run-on-discard" => {
                Self::LentDownloadDeletedOnDiscard
            }
            _ => return None,
        })
    }

    /// Runs the case on the open Connection against `site`.
    pub(crate) fn run(
        self,
        connection: &mut Connection,
        target: &EngineTarget,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        match self {
            Self::LentDownloadKeptAndSavedAfterClose => {
                kept_and_saved_after_close(connection, target, site, checks)
            }
            Self::LentDownloadDeletedOnDiscard => {
                deleted_on_discard(connection, target, site, checks)
            }
        }
    }
}

/// Connects to `ws_url` with `auth_header`, exercises the Playwright-style CDP
/// attach sequence (`Browser.setDownloadBehavior` no-op, target attach,
/// clicking `<a download>`, waiting for `Browser.downloadWillBegin`), verifies
/// `filePath` is never leaked on forwarded `Browser.downloadProgress`, and
/// detaches with `Browser.close`.
#[expect(
    clippy::disallowed_types,
    reason = "conformance case connects as an external CDP library to the Lent page's loopback WebSocket (ADR 0089)"
)]
fn trigger_lent_download_and_close(ws_url: &str, auth_header: &str) -> Result<bool, String> {
    let mut request = ws_url.into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(auth_header).map_err(|e| e.to_string())?,
    );
    let authority = request
        .uri()
        .authority()
        .map(|a| a.as_str().to_owned())
        .ok_or_else(|| "missing authority".to_owned())?;
    let stream = TcpStream::connect(&authority).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    let (mut ws, _) = tungstenite::client(request, stream).map_err(|e| e.to_string())?;

    // Playwright sends Browser.setDownloadBehavior on connect; the lending
    // endpoint answers no-op so downloads stay the Run's (ADR 0089).
    let (dl_noop, mut events) = ws_cdp_call(
        &mut ws,
        1,
        None,
        "Browser.setDownloadBehavior",
        &json!({
            "behavior": "allowAndName",
            "downloadPath": "/tmp/library-download-hijack",
            "eventsEnabled": true,
        }),
    )?;
    if !dl_noop["error"].is_null() {
        return Err(format!("Browser.setDownloadBehavior failed: {dl_noop}"));
    }

    let (targets, evts) = ws_cdp_call(&mut ws, 2, None, "Target.getTargets", &json!({}))?;
    events.extend(evts);
    let lent_tid = targets["result"]["targetInfos"]
        .as_array()
        .and_then(|infos| {
            infos
                .iter()
                .find(|info| info["type"] == json!("page"))
                .or_else(|| infos.first())
        })
        .and_then(|info| info["targetId"].as_str())
        .ok_or_else(|| format!("missing lent targetId in {targets}"))?
        .to_owned();

    let (attached, evts) = ws_cdp_call(
        &mut ws,
        3,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    )?;
    events.extend(evts);
    let sid = attached["result"]["sessionId"]
        .as_str()
        .ok_or_else(|| format!("missing sessionId in {attached}"))?
        .to_owned();

    let (eval, evts) = ws_cdp_call(
        &mut ws,
        4,
        Some(&sid),
        "Runtime.evaluate",
        &json!({
            "expression": "(() => { const a = document.querySelector('a[download]'); if (!a) return false; a.click(); return true; })()",
            "returnByValue": true,
        }),
    )?;
    events.extend(evts);
    if eval["result"]["result"]["value"] != json!(true) {
        return Err(format!("download link click returned: {eval}"));
    }

    // Wait for Chromium to report the download beginning so we know the click
    // started the download before the library closes its connection.
    let mut saw_begin = events
        .iter()
        .any(|evt| evt["method"] == json!("Browser.downloadWillBegin"));
    let mut leaked_file_path = events.iter().any(has_leaked_file_path);
    while !saw_begin {
        let msg = ws.read().map_err(|e| e.to_string())?;
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
        if parsed["method"] == json!("Browser.downloadWillBegin") {
            saw_begin = true;
        }
        if has_leaked_file_path(&parsed) {
            leaked_file_path = true;
        }
    }

    let (closed, evts) = ws_cdp_call(&mut ws, 5, None, "Browser.close", &json!({}))?;
    if evts.iter().any(has_leaked_file_path) {
        leaked_file_path = true;
    }
    if !closed["error"].is_null() {
        return Err(format!("Browser.close failed: {closed}"));
    }
    let _ = ws.close(None);
    Ok(!leaked_file_path)
}

fn has_leaked_file_path(msg: &Value) -> bool {
    matches!(
        msg["method"].as_str(),
        Some("Browser.downloadProgress" | "Page.downloadProgress")
    ) && msg["params"].get("filePath").is_some()
}

#[expect(
    clippy::disallowed_types,
    reason = "conformance case exchanges JSON-RPC CDP frames over its loopback WebSocket"
)]
fn ws_cdp_call(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> Result<(Value, Vec<Value>), String> {
    let mut frame = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send(Message::Text(frame.to_string().into()))
        .map_err(|e| e.to_string())?;
    let mut events = Vec::new();
    loop {
        let msg = ws.read().map_err(|e| e.to_string())?;
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok((parsed, events));
        }
        events.push(parsed);
    }
}

/// Runs the shared setup: starts `run_id`, subscribes to events, loads
/// `files/3`, lends the page, triggers the download from the lent CDP client,
/// closes the lent connection, and returns the received `PageDownload`.
fn lend_trigger_download_and_collect(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    checks: &mut Checks,
) -> Result<Option<(String, PageDownload)>, Gone> {
    let Some(download_page) = site.start_url(DOWNLOAD_TASK).map(ToOwned::to_owned) else {
        checks.check(
            "the Proving ground serves the `files/3` download page",
            false,
        );
        return Ok(None);
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    let subscription = connection.request(EVENTS_SUBSCRIBE.name, &json!({}))?;
    connection.notify(CREDIT, &json!({ "id": subscription, "credits": CREDITS }))?;
    let mut exchange = Exchange::new(connection).with_events(subscription);

    let Some(page) = new_page_on_exchange(&mut exchange, run_id, checks)? else {
        exchange.cancel(subscription)?;
        exchange.answer(subscription)?;
        exchange.finish_run(run_id)?;
        return Ok(None);
    };

    let goto = exchange.call(
        PAGE_GOTO.name,
        &json!({ "page_id": page, "url": download_page }),
    )?;
    checks.check(
        "the page loads `/files/download`",
        goto["result"]["response"]["status"] == json!(200),
    );

    let lent = exchange.call(PAGE_LEND.name, &json!({ "page_id": page }))?;
    let ws_url = lent["result"]["url"].as_str().map(ToOwned::to_owned);
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .map(ToOwned::to_owned);
    checks.check(
        format!("`{}` lends the page", PAGE_LEND.name),
        ws_url.is_some() && auth.is_some(),
    );

    if let (Some(ws_url), Some(auth)) = (ws_url, auth) {
        let triggered = trigger_lent_download_and_close(&ws_url, &auth);
        checks.check(
            format!(
                "the external library triggers the download on the lent page and closes without receiving `filePath` ({triggered:?})"
            ),
            matches!(triggered, Ok(true)),
        );
    }

    let raw_download = exchange.until_within(
        PAGE_DOWNLOAD.name,
        |data| data["page_id"] == json!(page),
        DEADLINE,
    )?;
    exchange.cancel(subscription)?;
    exchange.answer(subscription)?;

    let parsed = raw_download.and_then(|value| serde_json::from_value::<PageDownload>(value).ok());
    checks.check(
        format!(
            "the Run emits `{}` naming a `download_id`",
            PAGE_DOWNLOAD.name
        ),
        parsed
            .as_ref()
            .is_some_and(|dl| !dl.download_id.0.is_empty() && dl.page_id.0 == page),
    );
    Ok(parsed.map(|dl| (download_page, dl)))
}

fn new_page_on_exchange(
    exchange: &mut Exchange<'_>,
    run_id: &str,
    checks: &mut Checks,
) -> Result<Option<String>, Gone> {
    let answer = exchange.call(
        goodfetch_protocol::page::RUN_NEW_PAGE.name,
        &json!({ "run_id": run_id }),
    )?;
    let page_id = answer["result"]["page_id"].as_str().map(ToOwned::to_owned);
    checks.check("the Run opens a page", page_id.is_some());
    Ok(page_id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous conformance harness reads back the saved file it asked the Attached engine to write"
)]
fn read_saved_file(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

#[derive(Clone, Copy)]
struct SavedDownloadCheck<'a> {
    export_url: &'a str,
    save_id: i64,
    saved: &'a DownloadSaved,
    saved_path: &'a Path,
    others: &'a [Value],
}

fn verify_saved_download_bytes(
    target: &EngineTarget,
    site: &Site,
    check: SavedDownloadCheck<'_>,
    checks: &mut Checks,
) {
    if target.mode == EngineMode::Attached {
        let bytes = read_saved_file(check.saved_path);
        checks.check(
            "the Attached engine wrote the whole Download to the requested path",
            check.saved.written
                && bytes
                    .as_ref()
                    .is_ok_and(|b| u64::try_from(b.len()).ok() == Some(check.saved.size)),
        );
        if let (Ok(bytes), Ok(expected)) = (bytes, site.page_body(check.export_url)) {
            checks.check(
                "the saved file's bytes equal `/files/export.csv` whole",
                bytes == expected.as_bytes(),
            );
        }
        return;
    }

    let mut streamed = Vec::new();
    let mut offsets_ordered = true;
    let mut decoded_ok = true;
    for msg in check.others {
        if msg["method"] != json!(CHUNK) || msg["params"]["id"] != json!(check.save_id) {
            continue;
        }
        if msg["params"]["offset"].as_u64() != u64::try_from(streamed.len()).ok() {
            offsets_ordered = false;
        }
        match msg["params"]["data"]
            .as_str()
            .and_then(|data| BASE64.decode(data.as_bytes()).ok())
        {
            Some(bytes) => streamed.extend_from_slice(&bytes),
            None => decoded_ok = false,
        }
    }
    checks.check(
        "the non-Attached engine streamed the whole Download in offset-ordered `$/chunk` notifications without writing locally",
        !check.saved.written
            && offsets_ordered
            && decoded_ok
            && u64::try_from(streamed.len()).ok() == Some(check.saved.size),
    );
    if let Ok(expected) = site.page_body(check.export_url) {
        checks.check(
            "the streamed Download's bytes equal `/files/export.csv` whole",
            streamed == expected.as_bytes(),
        );
    }
}

/// A Download started on a Lent page is kept with the Run and saved whole
/// via `download.save_as` after the lent connection closes, matching the
/// Proving ground `files/3` oracle's suggested filename and SHA-256.
fn kept_and_saved_after_close(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-lent-download-kept";
    let Some((download_page, download)) =
        lend_trigger_download_and_collect(connection, site, run_id, checks)?
    else {
        return finish_run(connection, run_id);
    };

    let download_id = download.download_id;
    let saved_path = target.folder.join("conformance-lent-export.csv");
    let params = if target.mode == EngineMode::Attached {
        json!({
            "download_id": download_id,
            "path": saved_path.display().to_string(),
        })
    } else {
        json!({ "download_id": download_id })
    };
    let save_id = connection.request(DOWNLOAD_SAVE_AS.name, &params)?;
    if target.mode != EngineMode::Attached {
        connection.notify(CREDIT, &json!({ "id": save_id, "credits": CREDITS }))?;
    }
    let save_answer = connection.browser_answer(save_id)?;
    let answer = save_answer.message;
    let saved = answer
        .get("result")
        .and_then(|result| serde_json::from_value::<DownloadSaved>(result.clone()).ok());
    checks.check(
        format!(
            "`{}` saves the lent page's Download after the lent connection closed ({answer})",
            DOWNLOAD_SAVE_AS.name
        ),
        saved.is_some(),
    );
    if let Some(saved) = saved {
        let export_url = download_page.replace("/files/download", "/files/export.csv");
        verify_saved_download_bytes(
            target,
            site,
            SavedDownloadCheck {
                export_url: &export_url,
                save_id,
                saved: &saved,
                saved_path: &saved_path,
                others: &save_answer.others,
            },
            checks,
        );

        let record = json!({
            "id": "export",
            "file_name": download.suggested_filename,
            "sha256": saved.sha256,
        });
        let oracle = site.judge(DOWNLOAD_TASK, "success", &[record]);
        checks.check(
            format!(
                "the Proving ground `files/3` oracle verifies the lent Download's filename and SHA-256 ({:?})",
                oracle.as_ref().map(|answer| &answer.outcome)
            ),
            oracle
                .as_ref()
                .is_ok_and(|answer| answer.outcome == OracleOutcome::Verified),
        );
        if let Ok(answer) = oracle {
            checks.oracle_answers.push(answer);
        }
    }

    finish_run(connection, run_id)
}

/// A Lent page's Download is deleted with its Run on `run.discard`, like any
/// other kept file of the Run.
fn deleted_on_discard(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-lent-download-discard";
    let Some((_, download)) = lend_trigger_download_and_collect(connection, site, run_id, checks)?
    else {
        return finish_run(connection, run_id);
    };

    finish_run(connection, run_id)?;
    let discarded = connection.call(RUN_DISCARD.name, &json!({ "run_id": run_id }))?;
    checks.check(
        format!("`{}` discards the Run", RUN_DISCARD.name),
        discarded.get("result").is_some(),
    );

    let download_id = download.download_id;
    let after_path = target.folder.join("conformance-lent-after-discard.csv");
    let params = if target.mode == EngineMode::Attached {
        json!({
            "download_id": download_id,
            "path": after_path.display().to_string(),
        })
    } else {
        json!({ "download_id": download_id })
    };
    let save_id = connection.request(DOWNLOAD_SAVE_AS.name, &params)?;
    if target.mode != EngineMode::Attached {
        connection.notify(CREDIT, &json!({ "id": save_id, "credits": CREDITS }))?;
    }
    let answer = connection.browser_answer(save_id)?.message;
    checks.check(
        format!(
            "`{}` raises `{}` after `{}` ({answer})",
            DOWNLOAD_SAVE_AS.name, RUN_NOT_FOUND.name, RUN_DISCARD.name
        ),
        code_of(&answer) == RUN_NOT_FOUND.name,
    );
    checks.check(
        "nothing is written to the destination path after discard",
        !after_path.exists(),
    );

    Ok(())
}
