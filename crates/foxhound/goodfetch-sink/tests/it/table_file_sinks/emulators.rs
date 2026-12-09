//! Hermetic loopback HTTP API emulators for the seven SaaS Sink destinations
//! (`google_drive`, `dropbox`, `onedrive`, `box`, `google_sheets`, `airtable`,
//! `notion`; ADR 0026; issue 1187).
#![expect(
    clippy::too_many_lines,
    reason = "in-process HTTP API emulators dispatch each provider's endpoints in one route table"
)]
//!
//! Each emulator binds `127.0.0.1:0` on Tokio's runtime with zero sleeps,
//! verifies real `Authorization: Bearer <token>` headers, stores actual
//! delivered bytes/rows/pages for Unicode round-trip & Secret canary scans,
//! enforces real conditional writes (`rev` / `ETag` `If-Match`) for fenced
//! cloud drives, and supports scripted failure injection for quota exhaustion,
//! auth, gone, rejected records, and unrecognized errors.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Scripted HTTP error injected into an emulator's next matching request.
#[derive(Clone, Debug)]
pub(crate) struct ScriptedFault {
    pub(crate) status: StatusCode,
    pub(crate) retry_after: Option<String>,
    pub(crate) body: String,
    /// When `Some`, only intercepts requests whose method matches.
    pub(crate) method: Option<Method>,
}

/// Shared emulator server handle shutting down cleanly on drop.
pub(crate) struct EmulatorHandle<S> {
    pub(crate) base_url: String,
    pub(crate) state: Arc<Mutex<S>>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl<S> Drop for EmulatorHandle<S> {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn spawn_emulator<S, F>(state: S, handler: F) -> EmulatorHandle<S>
where
    S: Send + 'static,
    F: Fn(&mut S, Method, String, String, hyper::HeaderMap, Bytes) -> Response<Full<Bytes>>
        + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(state));
    let handler = Arc::new(handler);
    let (tx, mut rx) = oneshot::channel::<()>();

    let accept_state = Arc::clone(&state);
    let accept_handler = Arc::clone(&handler);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let st = Arc::clone(&accept_state);
                    let h = Arc::clone(&accept_handler);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let st = Arc::clone(&st);
                            let h = Arc::clone(&h);
                            async move {
                                let method = req.method().clone();
                                let path = req.uri().path().to_owned();
                                let query = req.uri().query().unwrap_or("").to_owned();
                                let headers = req.headers().clone();
                                let body = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|c| c.to_bytes())
                                    .unwrap_or_default();
                                let resp = {
                                    let mut guard = st.lock().unwrap();
                                    h(&mut guard, method, path, query, headers, body)
                                };
                                Ok::<_, hyper::Error>(resp)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    EmulatorHandle {
        base_url: format!("http://{addr}"),
        state,
        shutdown: Some(tx),
    }
}

fn json_resp(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(value).unwrap())))
        .unwrap()
}

fn fault_resp(fault: ScriptedFault) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(fault.status)
        .header("content-type", "application/json");
    if let Some(ra) = fault.retry_after {
        builder = builder.header("retry-after", ra);
    }
    builder.body(Full::new(Bytes::from(fault.body))).unwrap()
}

fn check_bearer(expected_token: &str, headers: &hyper::HeaderMap, hits: &mut usize) -> bool {
    let expected = format!("Bearer {expected_token}");
    let ok = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected);
    if ok {
        *hits += 1;
    }
    ok
}

fn pop_matching_fault(
    faults: &mut VecDeque<ScriptedFault>,
    method: &Method,
) -> Option<ScriptedFault> {
    if let Some(front) = faults.front()
        && front.method.as_ref().is_none_or(|m| m == method)
    {
        return faults.pop_front();
    }
    None
}

// =============================================================================
// 1. Google Drive v3 Emulator
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct DriveFile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) app_properties: BTreeMap<String, String>,
    pub(crate) content: Vec<u8>,
}

pub(crate) struct DriveEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) folder_id: String,
    pub(crate) auth_hits: usize,
    pub(crate) next_id: u64,
    pub(crate) files: Vec<DriveFile>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_drive_emulator(
    token: &str,
    folder_id: &str,
) -> EmulatorHandle<DriveEmulatorState> {
    let state = DriveEmulatorState {
        expected_token: token.to_owned(),
        folder_id: folder_id.to_owned(),
        auth_hits: 0,
        next_id: 1,
        files: Vec::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"error": {"code": 401, "message": "Invalid Credentials"}}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        if method == Method::GET && path == format!("/drive/v3/files/{}", st.folder_id) {
            return json_resp(
                StatusCode::OK,
                &json!({
                    "id": st.folder_id,
                    "name": "goodfetch",
                    "mimeType": "application/vnd.google-apps.folder"
                }),
            );
        }
        if method == Method::GET && path == "/drive/v3/files" {
            let files: Vec<Value> = st
                .files
                .iter()
                .map(|f| {
                    json!({
                        "id": f.id,
                        "name": f.name,
                        "appProperties": f.app_properties,
                    })
                })
                .collect();
            return json_resp(StatusCode::OK, &json!({ "files": files }));
        }
        if method == Method::POST && path == "/upload/drive/v3/files" {
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let boundary = ct
                .split("boundary=")
                .nth(1)
                .unwrap_or("")
                .trim_matches('"')
                .to_owned();
            let parts = parse_multipart_parts(&body, &boundary);
            let meta: Value = serde_json::from_slice(&parts[0].1).unwrap();
            let name = meta["name"].as_str().unwrap_or("").to_owned();
            let app_properties: BTreeMap<String, String> = meta
                .get("appProperties")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let id = format!("drive-file-{}", st.next_id);
            st.next_id += 1;
            st.files.push(DriveFile {
                id: id.clone(),
                name: name.clone(),
                app_properties,
                content: parts[1].1.clone(),
            });
            return json_resp(StatusCode::OK, &json!({ "id": id, "name": name }));
        }
        json_resp(StatusCode::NOT_FOUND, &json!({"error": {"code": 404}}))
    })
    .await
}

// =============================================================================
// 2. Dropbox API v2 Emulator (with conditional `rev` fencing)
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct DropboxFile {
    pub(crate) rev: String,
    pub(crate) content: Vec<u8>,
}

pub(crate) struct DropboxEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) auth_hits: usize,
    pub(crate) next_rev: u64,
    pub(crate) files: BTreeMap<String, DropboxFile>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_dropbox_emulator(token: &str) -> EmulatorHandle<DropboxEmulatorState> {
    let state = DropboxEmulatorState {
        expected_token: token.to_owned(),
        auth_hits: 0,
        next_rev: 1,
        files: BTreeMap::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"error_summary": "invalid_access_token/."}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        if method == Method::POST && path == "/2/files/list_folder" {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let prefix = req["path"].as_str().unwrap_or("");
            let prefix_slash = format!("{}/", prefix.trim_end_matches('/'));
            let entries: Vec<Value> = st
                .files
                .keys()
                .filter(|k| k.starts_with(&prefix_slash) || k.as_str() == prefix)
                .map(|k| json!({ ".tag": "file", "path_display": k }))
                .collect();
            if entries.is_empty() {
                return json_resp(
                    StatusCode::CONFLICT,
                    &json!({"error_summary": "path/not_found/."}),
                );
            }
            return json_resp(
                StatusCode::OK,
                &json!({ "entries": entries, "has_more": false, "cursor": "" }),
            );
        }
        if method == Method::POST && path == "/2/files/download" {
            let arg: Value = headers
                .get("dropbox-api-arg")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let file_path = arg["path"].as_str().unwrap_or("");
            let Some(file) = st.files.get(file_path) else {
                return json_resp(
                    StatusCode::CONFLICT,
                    &json!({"error_summary": "path/not_found/."}),
                );
            };
            let result_hdr = serde_json::to_string(&json!({
                "path_display": file_path,
                "rev": file.rev,
            }))
            .unwrap();
            return Response::builder()
                .status(StatusCode::OK)
                .header("dropbox-api-result", result_hdr)
                .body(Full::new(Bytes::from(file.content.clone())))
                .unwrap();
        }
        if method == Method::POST && path == "/2/files/upload" {
            let arg: Value = headers
                .get("dropbox-api-arg")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let file_path = arg["path"].as_str().unwrap_or("").to_owned();
            let mode = &arg["mode"];
            let mode_tag = mode
                .as_str()
                .or_else(|| mode.get(".tag").and_then(Value::as_str))
                .unwrap_or("add");
            match mode_tag {
                "add" => {
                    if st.files.contains_key(&file_path) {
                        return json_resp(
                            StatusCode::CONFLICT,
                            &json!({"error_summary": "path/conflict/file/."}),
                        );
                    }
                }
                "update" => {
                    let expected_rev = mode.get("update").and_then(Value::as_str).unwrap_or("");
                    let matches = st
                        .files
                        .get(&file_path)
                        .is_some_and(|f| f.rev == expected_rev);
                    if !matches {
                        return json_resp(
                            StatusCode::CONFLICT,
                            &json!({"error_summary": "path/conflict/file/."}),
                        );
                    }
                }
                _ => {}
            }
            let rev = format!("rev{:06}", st.next_rev);
            st.next_rev += 1;
            st.files.insert(
                file_path.clone(),
                DropboxFile {
                    rev: rev.clone(),
                    content: body.to_vec(),
                },
            );
            return json_resp(
                StatusCode::OK,
                &json!({ "path_display": file_path, "rev": rev }),
            );
        }
        json_resp(
            StatusCode::NOT_FOUND,
            &json!({"error_summary": "not_found"}),
        )
    })
    .await
}

// =============================================================================
// 3. OneDrive / Microsoft Graph v1.0 Emulator (with `If-Match`/`If-None-Match`)
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct GraphFile {
    pub(crate) etag: String,
    pub(crate) content: Vec<u8>,
}

pub(crate) struct OneDriveEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) auth_hits: usize,
    pub(crate) next_etag: u64,
    pub(crate) files: BTreeMap<String, GraphFile>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_onedrive_emulator(token: &str) -> EmulatorHandle<OneDriveEmulatorState> {
    let state = OneDriveEmulatorState {
        expected_token: token.to_owned(),
        auth_hits: 0,
        next_etag: 1,
        files: BTreeMap::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"error": {"code": "InvalidAuthenticationToken"}}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        let Some(after_root) = path.strip_prefix("/v1.0/me/drive/root:/") else {
            return json_resp(
                StatusCode::NOT_FOUND,
                &json!({"error": {"code": "itemNotFound"}}),
            );
        };
        if let Some(folder_rel) = after_root.strip_suffix(":/children") {
            let folder_clean = folder_rel.trim_matches('/');
            let prefix = if folder_clean.is_empty() {
                String::new()
            } else {
                format!("{folder_clean}/")
            };
            let mut dirs = std::collections::BTreeSet::new();
            let mut files = Vec::new();
            for key in st.files.keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    if let Some((dir, _)) = rest.split_once('/') {
                        dirs.insert(dir.to_owned());
                    } else if !rest.is_empty() {
                        files.push(rest.to_owned());
                    }
                }
            }
            if dirs.is_empty() && files.is_empty() {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    &json!({"error": {"code": "itemNotFound"}}),
                );
            }
            let mut value = Vec::new();
            for d in dirs {
                value.push(json!({ "name": d, "folder": {} }));
            }
            for f in files {
                value.push(json!({ "name": f }));
            }
            return json_resp(StatusCode::OK, &json!({ "value": value }));
        }
        if let Some(file_rel) = after_root.strip_suffix(":/content") {
            let key = file_rel.trim_matches('/').to_owned();
            if method == Method::GET {
                let Some(file) = st.files.get(&key) else {
                    return json_resp(
                        StatusCode::NOT_FOUND,
                        &json!({"error": {"code": "itemNotFound"}}),
                    );
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("etag", &file.etag)
                    .body(Full::new(Bytes::from(file.content.clone())))
                    .unwrap();
            }
            if method == Method::PUT {
                if headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v == "*")
                    && st.files.contains_key(&key)
                {
                    return json_resp(
                        StatusCode::PRECONDITION_FAILED,
                        &json!({"error": {"code": "preconditionFailed"}}),
                    );
                }
                if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok()) {
                    let ok = st.files.get(&key).is_some_and(|f| f.etag == expected);
                    if !ok {
                        return json_resp(
                            StatusCode::PRECONDITION_FAILED,
                            &json!({"error": {"code": "preconditionFailed"}}),
                        );
                    }
                }
                let etag = format!("\"etag-{}\"", st.next_etag);
                st.next_etag += 1;
                st.files.insert(
                    key.clone(),
                    GraphFile {
                        etag: etag.clone(),
                        content: body.to_vec(),
                    },
                );
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("etag", &etag)
                    .body(Full::new(Bytes::from(
                        serde_json::to_vec(&json!({ "name": key, "eTag": etag })).unwrap(),
                    )))
                    .unwrap();
            }
        }
        // Metadata GET /v1.0/me/drive/root:/<key>
        if method == Method::GET {
            let key = after_root.trim_matches('/');
            let Some(file) = st.files.get(key) else {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    &json!({"error": {"code": "itemNotFound"}}),
                );
            };
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .header("etag", &file.etag)
                .body(Full::new(Bytes::from(
                    serde_json::to_vec(&json!({ "name": key, "eTag": file.etag })).unwrap(),
                )))
                .unwrap();
        }
        json_resp(
            StatusCode::NOT_FOUND,
            &json!({"error": {"code": "itemNotFound"}}),
        )
    })
    .await
}

// =============================================================================
// 4. Box Content API v2.0 Emulator (with `If-Match` ETag fencing)
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct BoxFile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) etag: String,
    pub(crate) content: Vec<u8>,
}

pub(crate) struct BoxEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) folder_id: String,
    pub(crate) auth_hits: usize,
    pub(crate) next_id: u64,
    pub(crate) next_etag: u64,
    pub(crate) files: Vec<BoxFile>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_box_emulator(
    token: &str,
    folder_id: &str,
) -> EmulatorHandle<BoxEmulatorState> {
    let state = BoxEmulatorState {
        expected_token: token.to_owned(),
        folder_id: folder_id.to_owned(),
        auth_hits: 0,
        next_id: 1,
        next_etag: 1,
        files: Vec::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"code": "unauthorized", "status": 401}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        if method == Method::GET && path == format!("/folders/{}/items", st.folder_id) {
            let entries: Vec<Value> = st
                .files
                .iter()
                .map(|f| {
                    json!({
                        "id": f.id,
                        "name": f.name,
                        "etag": f.etag,
                        "type": "file"
                    })
                })
                .collect();
            return json_resp(
                StatusCode::OK,
                &json!({ "entries": entries, "total_count": entries.len() }),
            );
        }
        if method == Method::GET
            && let Some(rest) = path.strip_prefix("/files/")
            && let Some(file_id) = rest.strip_suffix("/content")
        {
            let Some(file) = st.files.iter().find(|f| f.id == file_id) else {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    &json!({"code": "not_found", "status": 404}),
                );
            };
            return Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(file.content.clone())))
                .unwrap();
        }
        if method == Method::POST && path == "/files/content" {
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let boundary = ct
                .split("boundary=")
                .nth(1)
                .unwrap_or("")
                .trim_matches('"')
                .to_owned();
            let parts = parse_multipart_parts(&body, &boundary);
            let attrs: Value = serde_json::from_slice(&parts[0].1).unwrap();
            let name = attrs["name"].as_str().unwrap_or("").to_owned();
            if st.files.iter().any(|f| f.name == name) {
                return json_resp(
                    StatusCode::CONFLICT,
                    &json!({"code": "item_name_in_use", "status": 409}),
                );
            }
            let id = format!("box-{}", st.next_id);
            st.next_id += 1;
            let etag = st.next_etag.to_string();
            st.next_etag += 1;
            st.files.push(BoxFile {
                id: id.clone(),
                name: name.clone(),
                etag: etag.clone(),
                content: parts[1].1.clone(),
            });
            return json_resp(
                StatusCode::CREATED,
                &json!({ "entries": [{ "id": id, "name": name, "etag": etag, "type": "file" }] }),
            );
        }
        if method == Method::POST
            && let Some(rest) = path.strip_prefix("/files/")
            && let Some(file_id) = rest.strip_suffix("/content")
        {
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let boundary = ct
                .split("boundary=")
                .nth(1)
                .unwrap_or("")
                .trim_matches('"')
                .to_owned();
            let parts = parse_multipart_parts(&body, &boundary);
            let Some(file) = st.files.iter_mut().find(|f| f.id == file_id) else {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    &json!({"code": "not_found", "status": 404}),
                );
            };
            if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
                && file.etag != expected
            {
                return json_resp(
                    StatusCode::PRECONDITION_FAILED,
                    &json!({"code": "precondition_failed", "status": 412}),
                );
            }
            let etag = st.next_etag.to_string();
            st.next_etag += 1;
            file.etag = etag.clone();
            file.content = parts[1].1.clone();
            return json_resp(
                StatusCode::CREATED,
                &json!({ "entries": [{ "id": file.id, "name": file.name, "etag": etag, "type": "file" }] }),
            );
        }
        json_resp(
            StatusCode::NOT_FOUND,
            &json!({"code": "not_found", "status": 404}),
        )
    })
    .await
}

// =============================================================================
// 5. Google Sheets API v4 Emulator
// =============================================================================

pub(crate) struct SheetsEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) spreadsheet_id: String,
    pub(crate) auth_hits: usize,
    pub(crate) tabs: BTreeMap<String, Vec<Vec<Value>>>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_sheets_emulator(
    token: &str,
    spreadsheet_id: &str,
    initial_tab: &str,
) -> EmulatorHandle<SheetsEmulatorState> {
    let mut tabs = BTreeMap::new();
    tabs.insert(initial_tab.to_owned(), Vec::new());
    let state = SheetsEmulatorState {
        expected_token: token.to_owned(),
        spreadsheet_id: spreadsheet_id.to_owned(),
        auth_hits: 0,
        tabs,
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        let base = format!("/v4/spreadsheets/{}", st.spreadsheet_id);
        if method == Method::GET && path == base {
            let sheets: Vec<Value> = st
                .tabs
                .keys()
                .enumerate()
                .map(|(i, title)| json!({ "properties": { "sheetId": i, "title": title } }))
                .collect();
            return json_resp(
                StatusCode::OK,
                &json!({ "spreadsheetId": st.spreadsheet_id, "sheets": sheets }),
            );
        }
        if method == Method::POST && path == format!("{base}:batchUpdate") {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if let Some(reqs) = req["requests"].as_array() {
                for r in reqs {
                    if let Some(title) = r
                        .get("addSheet")
                        .and_then(|a| a.get("properties"))
                        .and_then(|p| p.get("title"))
                        .and_then(Value::as_str)
                    {
                        st.tabs.entry(title.to_owned()).or_default();
                    }
                }
            }
            return json_resp(
                StatusCode::OK,
                &json!({ "spreadsheetId": st.spreadsheet_id }),
            );
        }
        let values_prefix = format!("{base}/values/");
        if let Some(rest) = path.strip_prefix(&values_prefix) {
            if let Some(encoded_range) = rest.strip_suffix(":append") {
                let range = percent_decode(encoded_range);
                let tab = range.split('!').next().unwrap_or(&range).to_owned();
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let new_rows: Vec<Vec<Value>> =
                    serde_json::from_value(req["values"].clone()).unwrap_or_default();
                st.tabs.entry(tab).or_default().extend(new_rows);
                return json_resp(StatusCode::OK, &json!({ "updates": {} }));
            }
            if let Some(encoded_range) = rest.strip_suffix(":clear") {
                let range = percent_decode(encoded_range);
                let tab = range.split('!').next().unwrap_or(&range).to_owned();
                st.tabs.entry(tab).or_default().clear();
                return json_resp(StatusCode::OK, &json!({}));
            }
            let range = percent_decode(rest);
            let (tab, cell_range) = range.split_once('!').unwrap_or((&range, "A1"));
            if method == Method::GET {
                let rows = st.tabs.get(tab).cloned().unwrap_or_default();
                return json_resp(StatusCode::OK, &json!({ "range": range, "values": rows }));
            }
            if method == Method::PUT {
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let new_rows: Vec<Vec<Value>> =
                    serde_json::from_value(req["values"].clone()).unwrap_or_default();
                let start_row = parse_a1_start_row(cell_range).unwrap_or(1);
                let sheet_rows = st.tabs.entry(tab.to_owned()).or_default();
                for (offset, row) in new_rows.into_iter().enumerate() {
                    let idx = (start_row - 1) + offset;
                    if idx >= sheet_rows.len() {
                        sheet_rows.resize_with(idx + 1, Vec::new);
                    }
                    sheet_rows[idx] = row;
                }
                return json_resp(StatusCode::OK, &json!({ "updatedRange": range }));
            }
        }
        json_resp(
            StatusCode::NOT_FOUND,
            &json!({"error": {"code": 404, "status": "NOT_FOUND"}}),
        )
    })
    .await
}

fn parse_a1_start_row(cell_range: &str) -> Option<usize> {
    let first = cell_range.split(':').next()?;
    let digits: String = first
        .chars()
        .skip_while(|c| c.is_ascii_alphabetic())
        .collect();
    digits.parse::<usize>().ok().filter(|&n| n >= 1)
}

// =============================================================================
// 6. Airtable Web API v0 Emulator (with 10-record cap & native `performUpsert`)
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct AirtableRow {
    pub(crate) id: String,
    pub(crate) fields: Map<String, Value>,
}

pub(crate) struct AirtableEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) base_id: String,
    pub(crate) table: String,
    pub(crate) auth_hits: usize,
    pub(crate) max_batch_seen: usize,
    pub(crate) next_id: u64,
    pub(crate) records: Vec<AirtableRow>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_airtable_emulator(
    token: &str,
    base_id: &str,
    table: &str,
) -> EmulatorHandle<AirtableEmulatorState> {
    let state = AirtableEmulatorState {
        expected_token: token.to_owned(),
        base_id: base_id.to_owned(),
        table: table.to_owned(),
        auth_hits: 0,
        max_batch_seen: 0,
        next_id: 1,
        records: Vec::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"error": {"type": "AUTHENTICATION_REQUIRED"}}),
            );
        }
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        let expected_path = format!("/v0/{}/{}", st.base_id, st.table);
        if percent_decode(&path) != expected_path {
            return json_resp(
                StatusCode::NOT_FOUND,
                &json!({"error": {"type": "TABLE_NOT_FOUND"}}),
            );
        }
        if method == Method::GET {
            let recs: Vec<Value> = st
                .records
                .iter()
                .map(|r| json!({ "id": r.id, "fields": r.fields }))
                .collect();
            return json_resp(StatusCode::OK, &json!({ "records": recs }));
        }
        if method == Method::POST {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let recs = req["records"].as_array().cloned().unwrap_or_default();
            if recs.len() > 10 {
                return json_resp(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &json!({"error": {"type": "INVALID_RECORDS", "message": "max 10 records per request"}}),
                );
            }
            st.max_batch_seen = st.max_batch_seen.max(recs.len());
            let mut created = Vec::new();
            for item in recs {
                let id = format!("rec{:06}", st.next_id);
                st.next_id += 1;
                let fields = item["fields"].as_object().cloned().unwrap_or_default();
                st.records.push(AirtableRow {
                    id: id.clone(),
                    fields: fields.clone(),
                });
                created.push(json!({ "id": id, "fields": fields }));
            }
            return json_resp(StatusCode::OK, &json!({ "records": created }));
        }
        if method == Method::PATCH {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let recs = req["records"].as_array().cloned().unwrap_or_default();
            if recs.len() > 10 {
                return json_resp(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &json!({"error": {"type": "INVALID_RECORDS", "message": "max 10 records per request"}}),
                );
            }
            st.max_batch_seen = st.max_batch_seen.max(recs.len());
            let merge_field = req
                .get("performUpsert")
                .and_then(|u| u.get("fieldsToMergeOn"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut updated = Vec::new();
            for item in recs {
                let fields = item["fields"].as_object().cloned().unwrap_or_default();
                if let Some(ref mf) = merge_field {
                    let merge_val = fields.get(mf);
                    if let Some(existing) = st
                        .records
                        .iter_mut()
                        .find(|r| r.fields.get(mf) == merge_val && merge_val.is_some())
                    {
                        for (k, v) in fields {
                            existing.fields.insert(k, v);
                        }
                        updated.push(json!({ "id": existing.id, "fields": existing.fields }));
                    } else {
                        let id = format!("rec{:06}", st.next_id);
                        st.next_id += 1;
                        st.records.push(AirtableRow {
                            id: id.clone(),
                            fields: fields.clone(),
                        });
                        updated.push(json!({ "id": id, "fields": fields }));
                    }
                } else if let Some(id) = item["id"].as_str()
                    && let Some(existing) = st.records.iter_mut().find(|r| r.id == id)
                {
                    for (k, v) in fields {
                        existing.fields.insert(k, v);
                    }
                    updated.push(json!({ "id": existing.id, "fields": existing.fields }));
                }
            }
            return json_resp(StatusCode::OK, &json!({ "records": updated }));
        }
        if method == Method::DELETE {
            let to_delete: Vec<String> = url::form_urlencoded::parse(query.as_bytes())
                .filter(|(k, _)| k == "records[]")
                .map(|(_, v)| v.into_owned())
                .collect();
            st.records.retain(|r| !to_delete.contains(&r.id));
            return json_resp(StatusCode::OK, &json!({ "records": [] }));
        }
        json_resp(StatusCode::METHOD_NOT_ALLOWED, &json!({}))
    })
    .await
}

// =============================================================================
// 7. Notion REST API v1 Emulator (verifying `Notion-Version: 2022-06-28`)
// =============================================================================

#[derive(Clone, Debug)]
pub(crate) struct NotionStoredPage {
    pub(crate) id: String,
    pub(crate) archived: bool,
    pub(crate) properties: Map<String, Value>,
}

pub(crate) struct NotionEmulatorState {
    pub(crate) expected_token: String,
    pub(crate) database_id: String,
    pub(crate) auth_hits: usize,
    pub(crate) saw_notion_version: bool,
    pub(crate) next_id: u64,
    pub(crate) pages: Vec<NotionStoredPage>,
    pub(crate) faults: VecDeque<ScriptedFault>,
}

pub(crate) async fn start_notion_emulator(
    token: &str,
    database_id: &str,
) -> EmulatorHandle<NotionEmulatorState> {
    let state = NotionEmulatorState {
        expected_token: token.to_owned(),
        database_id: database_id.to_owned(),
        auth_hits: 0,
        saw_notion_version: false,
        next_id: 1,
        pages: Vec::new(),
        faults: VecDeque::new(),
    };
    spawn_emulator(state, |st, method, path, _query, headers, body| {
        if !check_bearer(&st.expected_token, &headers, &mut st.auth_hits) {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                &json!({"object": "error", "status": 401, "code": "unauthorized"}),
            );
        }
        let version_ok = headers
            .get("notion-version")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "2022-06-28");
        if !version_ok {
            return json_resp(
                StatusCode::BAD_REQUEST,
                &json!({"object": "error", "status": 400, "code": "missing_version"}),
            );
        }
        st.saw_notion_version = true;
        if let Some(fault) = pop_matching_fault(&mut st.faults, &method) {
            return fault_resp(fault);
        }
        if method == Method::GET && path == format!("/v1/databases/{}", st.database_id) {
            return json_resp(
                StatusCode::OK,
                &json!({
                    "object": "database",
                    "id": st.database_id,
                    "properties": {
                        "_goodfetch_delivery_id": { "type": "title", "title": {} }
                    }
                }),
            );
        }
        if method == Method::POST && path == format!("/v1/databases/{}/query", st.database_id) {
            let results: Vec<Value> = st
                .pages
                .iter()
                .filter(|p| !p.archived)
                .map(|p| {
                    json!({
                        "id": p.id,
                        "archived": p.archived,
                        "properties": p.properties,
                    })
                })
                .collect();
            return json_resp(
                StatusCode::OK,
                &json!({ "results": results, "has_more": false, "next_cursor": null }),
            );
        }
        if method == Method::POST && path == "/v1/pages" {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let props = req["properties"].as_object().cloned().unwrap_or_default();
            let id = format!("page-{:06}", st.next_id);
            st.next_id += 1;
            st.pages.push(NotionStoredPage {
                id: id.clone(),
                archived: false,
                properties: props.clone(),
            });
            return json_resp(
                StatusCode::OK,
                &json!({ "id": id, "archived": false, "properties": props }),
            );
        }
        if method == Method::PATCH
            && let Some(page_id) = path.strip_prefix("/v1/pages/")
        {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let Some(page) = st.pages.iter_mut().find(|p| p.id == page_id) else {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    &json!({"object": "error", "status": 404, "code": "object_not_found"}),
                );
            };
            if let Some(archived) = req.get("archived").and_then(Value::as_bool) {
                page.archived = archived;
            }
            if let Some(props) = req.get("properties").and_then(Value::as_object) {
                for (k, v) in props {
                    page.properties.insert(k.clone(), v.clone());
                }
            }
            return json_resp(
                StatusCode::OK,
                &json!({ "id": page.id, "archived": page.archived, "properties": page.properties }),
            );
        }
        json_resp(
            StatusCode::NOT_FOUND,
            &json!({"object": "error", "status": 404, "code": "object_not_found"}),
        )
    })
    .await
}

// =============================================================================
// Helpers
// =============================================================================

/// Splits a multipart body by `--{boundary}` into `(headers_bytes, body_bytes)`.
fn parse_multipart_parts(body: &[u8], boundary: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = 0;
    while let Some(found) = find_subslice(&body[pos..], &delim) {
        let start = pos + found + delim.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let body_start = if body[start..].starts_with(b"\r\n") {
            start + 2
        } else {
            start
        };
        let next = find_subslice(&body[body_start..], &delim).unwrap_or(body.len() - body_start);
        let mut chunk = &body[body_start..body_start + next];
        if chunk.ends_with(b"\r\n") {
            chunk = &chunk[..chunk.len() - 2];
        }
        if let Some(hdr_end) = find_subslice(chunk, b"\r\n\r\n") {
            parts.push((chunk[..hdr_end].to_vec(), chunk[hdr_end + 4..].to_vec()));
        }
        pos = body_start + next;
    }
    parts
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn percent_decode(raw: &str) -> String {
    url::form_urlencoded::parse(format!("k={raw}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| raw.to_owned())
}
