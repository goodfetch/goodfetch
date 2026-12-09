//! Box Content API v2.0 Files-mode backend (`goodfetch-plugin-sink-box`).
//!
//! Uses Box's `If-Match: <etag>` conditional version upload on the run fence
//! file (`_goodfetch_fence_<run_id>.json`) to prove `GuaranteeClass::Fenced`
//! (falling back to `Keyed` if the server returns no ETag), and uploads
//! numbered Export parts via Box multipart upload (`POST /files/content`).

use std::time::{Duration, SystemTime};

use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult,
};
use goodfetch_sink_http::config::{DestinationConfig, ProcessEnv, build_http_client};
use goodfetch_sink_http::error::{HttpSinkError, SinkFailureKind};
use goodfetch_sink_http::files::{
    FenceDocument, FilesBackend, RemoteFileStore, RemoteProbeOutcome, RemotePutOutcome, StoreFuture,
};
use goodfetch_sink_http::protocol::{BackendFuture, SinkBackend};
use http::StatusCode;
use http::header::{AUTHORIZATION, CONTENT_TYPE, IF_MATCH};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::json;

use crate::error::{classify_box_error, is_box_name_conflict};

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-box";
/// Default target prefix when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "goodfetch";
const DEFAULT_API_BASE: &str = "https://api.box.com/2.0";
const DEFAULT_UPLOAD_BASE: &str = "https://upload.box.com/api/2.0";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Box Sink process backend.
pub(crate) struct BoxBackend {
    files: FilesBackend<BoxStore>,
}

impl BoxBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        let prefix = env.target.trim_matches('/').to_owned();
        let sink_name = env.sink_name.clone();
        let files_cfg = env.files.clone();
        let store = BoxStore { env };
        Self {
            files: FilesBackend::new(store, prefix, sink_name, files_cfg),
        }
    }
}

impl SinkBackend for BoxBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Box sink"
    }

    fn probe<'a>(
        &'a self,
        params: &'a SinkPluginProbeParams,
    ) -> BackendFuture<'a, SinkPluginProbeResult> {
        Box::pin(self.files.handle_probe(params))
    }

    fn deliver<'a>(
        &'a self,
        params: &'a SinkPluginDeliverParams,
    ) -> BackendFuture<'a, SinkPluginDeliverResult> {
        Box::pin(self.files.handle_deliver(params))
    }

    fn finish<'a>(
        &'a self,
        params: &'a SinkPluginFinishParams,
    ) -> BackendFuture<'a, SinkPluginFinishResult> {
        Box::pin(self.files.handle_finish(params))
    }
}

struct BoxStore {
    env: ProcessEnv,
}

#[derive(Deserialize)]
struct BoxItemsResponse {
    #[serde(default)]
    entries: Vec<BoxItem>,
    #[serde(default)]
    total_count: usize,
}

#[derive(Clone, Deserialize)]
struct BoxItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    etag: Option<String>,
    #[serde(rename = "type", default)]
    item_type: String,
}

#[derive(Deserialize)]
struct BoxUploadResponse {
    #[serde(default)]
    entries: Vec<BoxItem>,
}

/// Injectively encodes `/` as `~s` and `~` as `~t` so Box flat folder filenames
/// never contain disallowed `/` characters while round-tripping losslessly.
fn encode_box_filename(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 8);
    for ch in key.chars() {
        match ch {
            '~' => out.push_str("~t"),
            '/' => out.push_str("~s"),
            other => out.push(other),
        }
    }
    out
}

fn decode_box_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next() {
                Some('s') => out.push('/'),
                Some('t') => out.push('~'),
                Some(other) => {
                    out.push('~');
                    out.push(other);
                }
                None => out.push('~'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn fence_filename(run_id: &str) -> String {
    format!("_goodfetch_fence_{}.json", encode_box_filename(run_id))
}

fn build_multipart_upload(
    attributes_json: &str,
    filename: &str,
    file_bytes: &[u8],
) -> (String, Vec<u8>) {
    let boundary = "goodfetch_box_boundary_91e2a4";
    let mut body = Vec::with_capacity(attributes_json.len() + file_bytes.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"attributes\"\r\nContent-Type: application/json\r\n\r\n{attributes_json}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

impl BoxStore {
    fn parse_config(&self) -> Result<(DestinationConfig, reqwest::Client, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_UPLOAD_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let folder_id = cfg
            .param("folder_id")
            .or_else(|| cfg.param("host"))
            .unwrap_or("0")
            .to_owned();
        Ok((cfg, client, folder_id))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    async fn list_folder_items(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        folder_id: &str,
    ) -> Result<Vec<BoxItem>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let mut all = Vec::new();
        let mut offset = 0usize;
        let limit = 1000usize;

        loop {
            let url = format!(
                "{}?fields=id,name,etag,type&limit={limit}&offset={offset}",
                cfg.api_base
                    .join_path(&format!("/folders/{folder_id}/items"))
            );
            let resp = client
                .get(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "box",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_box_error,
                ));
            }
            let page: BoxItemsResponse = serde_json::from_str(&body).map_err(|err| {
                HttpSinkError::new(
                    SinkFailureKind::Unrecognized,
                    format!("Box folder items response was not valid JSON: {err}"),
                )
            })?;
            let batch_len = page.entries.len();
            all.extend(page.entries);
            offset += batch_len;
            if batch_len == 0 || offset >= page.total_count {
                break;
            }
        }
        Ok(all)
    }

    async fn read_fence(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        folder_id: &str,
        fence_name: &str,
    ) -> Result<Option<(FenceDocument, String, String)>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let items = Self::list_folder_items(client, cfg, folder_id).await?;
        let Some(item) = items
            .into_iter()
            .find(|it| it.item_type == "file" && it.name == fence_name)
        else {
            return Ok(None);
        };
        let url = cfg
            .api_base
            .join_path(&format!("/files/{}/content", item.id));
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "box",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_box_error,
            ));
        }
        let doc: FenceDocument = serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Box fence document was not valid JSON: {err}"),
            )
        })?;
        Ok(Some((doc, item.id, item.etag.unwrap_or_default())))
    }

    async fn write_fence_conditional(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        folder_id: &str,
        fence_name: &str,
        doc: &FenceDocument,
        existing: Option<(&str, &str)>,
    ) -> Result<Result<Option<String>, ()>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let payload = serde_json::to_vec(doc).expect("invariant: FenceDocument serializes");
        let attrs = serde_json::to_string(&json!({
            "name": fence_name,
            "parent": { "id": folder_id },
        }))
        .expect("invariant: Box attributes JSON serializes");
        let (ct, body_bytes) = build_multipart_upload(&attrs, fence_name, &payload);

        let req = match existing {
            Some((file_id, etag)) if !file_id.is_empty() => {
                let url = cfg
                    .upload_base
                    .join_path(&format!("/files/{file_id}/content"));
                let mut r = client
                    .post(&url)
                    .header(AUTHORIZATION, cfg.token.authorization_header())
                    .header(CONTENT_TYPE, ct)
                    .body(body_bytes);
                if !etag.is_empty() {
                    r = r.header(IF_MATCH, etag);
                }
                r
            }
            _ => {
                let url = cfg.upload_base.join_path("/files/content");
                client
                    .post(&url)
                    .header(AUTHORIZATION, cfg.token.authorization_header())
                    .header(CONTENT_TYPE, ct)
                    .body(body_bytes)
            }
        };

        let resp = req
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
        if status == StatusCode::PRECONDITION_FAILED || is_box_name_conflict(status, &body) {
            return Ok(Err(()));
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "box",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_box_error,
            ));
        }
        let token = serde_json::from_str::<BoxUploadResponse>(&body)
            .ok()
            .and_then(|u| u.entries.into_iter().next())
            .and_then(|item| {
                let etag = item.etag.filter(|e| !e.is_empty())?;
                if item.id.is_empty() {
                    None
                } else {
                    Some(format!("{}:{etag}", item.id))
                }
            });
        Ok(Ok(token))
    }
}

impl RemoteFileStore for BoxStore {
    fn probe_run<'a>(
        &'a self,
        run_id: &'a str,
        run_epoch: u64,
        _run_prefix: &'a str,
    ) -> StoreFuture<'a, RemoteProbeOutcome> {
        Box::pin(async move {
            let (cfg, client, folder_id) = self.parse_config()?;
            let fname = fence_filename(run_id);

            let mut fence_token: Option<String> = None;
            let mut fence_seq: u64 = 0;
            let mut superseded_by: Option<u64> = None;
            let mut class = GuaranteeClass::Keyed;

            for _attempt in 0..2 {
                let current = Self::read_fence(&client, &cfg, &folder_id, &fname).await?;
                if let Some((ref doc, _, _)) = current
                    && doc.run_epoch > run_epoch
                {
                    class = GuaranteeClass::Fenced;
                    superseded_by = Some(doc.run_epoch);
                    break;
                }
                let next_seq = current.as_ref().map_or(1, |(d, _, _)| d.seq + 1);
                let existing_ref = current
                    .as_ref()
                    .map(|(_, id, etag)| (id.as_str(), etag.as_str()));
                let new_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: next_seq,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &folder_id,
                    &fname,
                    &new_doc,
                    existing_ref,
                )
                .await?
                {
                    Ok(Some(token)) => {
                        class = GuaranteeClass::Fenced;
                        fence_token = Some(token);
                        fence_seq = next_seq;
                        break;
                    }
                    Ok(None) => {
                        class = GuaranteeClass::Keyed;
                        break;
                    }
                    Err(()) => {}
                }
            }

            let items = Self::list_folder_items(&client, &cfg, &folder_id).await?;
            let part_keys = items
                .into_iter()
                .filter(|it| it.item_type == "file" && it.name != fname)
                .map(|it| decode_box_filename(&it.name))
                .collect();

            Ok(RemoteProbeOutcome {
                class,
                part_keys,
                fence_token,
                fence_seq,
                superseded_by,
            })
        })
    }

    fn put_part<'a>(
        &'a self,
        key: &'a str,
        bytes: Vec<u8>,
        run_id: &'a str,
        run_epoch: u64,
        fence_token: Option<&'a str>,
        fence_seq: u64,
    ) -> StoreFuture<'a, RemotePutOutcome> {
        Box::pin(async move {
            let (cfg, client, folder_id) = self.parse_config()?;
            let secrets = cfg.secrets_for_redaction();

            let mut next_fence_token = fence_token.map(str::to_owned);
            let mut next_fence_seq = fence_seq;

            if let Some(tok) = fence_token
                && let Some((file_id, etag)) = tok.split_once(':')
            {
                let fname = fence_filename(run_id);
                let next_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: fence_seq + 1,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &folder_id,
                    &fname,
                    &next_doc,
                    Some((file_id, etag)),
                )
                .await?
                {
                    Ok(new_token) => {
                        next_fence_token = new_token;
                        next_fence_seq = fence_seq + 1;
                    }
                    Err(()) => {
                        if let Some((doc, _, _)) =
                            Self::read_fence(&client, &cfg, &folder_id, &fname).await?
                            && doc.run_epoch > run_epoch
                        {
                            return Ok(RemotePutOutcome::Superseded {
                                run_epoch: doc.run_epoch,
                            });
                        }
                        return Err(HttpSinkError::new(
                            SinkFailureKind::Transient,
                            "Box fence ETag conflict during write; will re-probe",
                        ));
                    }
                }
            }

            let box_name = encode_box_filename(key);
            let attrs = serde_json::to_string(&json!({
                "name": box_name,
                "parent": { "id": folder_id },
            }))
            .expect("invariant: Box attributes JSON serializes");
            let (ct, body_bytes) = build_multipart_upload(&attrs, &box_name, &bytes);
            let url = cfg.upload_base.join_path("/files/content");
            let resp = client
                .post(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .header(CONTENT_TYPE, ct)
                .body(body_bytes)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("box", &err, &secrets))?;
            if is_box_name_conflict(status, &body) {
                return Ok(RemotePutOutcome::Written {
                    next_fence_token,
                    next_fence_seq,
                });
            }
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "box",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_box_error,
                ));
            }
            Ok(RemotePutOutcome::Written {
                next_fence_token,
                next_fence_seq,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_box_filename, encode_box_filename};

    #[test]
    fn box_filename_encoding_is_lossless_and_slash_free() {
        let key = "exports/run~1/box/products/epoch-2/part-00001.jsonl.zst";
        let encoded = encode_box_filename(key);
        assert!(!encoded.contains('/'));
        assert_eq!(decode_box_filename(&encoded), key);
    }
}
