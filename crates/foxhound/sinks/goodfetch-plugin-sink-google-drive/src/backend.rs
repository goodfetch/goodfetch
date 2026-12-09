//! Google Drive API v3 Files-mode backend (`goodfetch-plugin-sink-google-drive`).
//!
//! Uploads numbered Export parts into the configured Drive folder via
//! `multipart/related` uploads carrying `appProperties.goodfetch_part_key`,
//! `goodfetch_run_id`, and `goodfetch_run_epoch`. Proves `GuaranteeClass::Keyed`
//! by deduplicating existing parts on retry.

use std::time::{Duration, SystemTime};

use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult,
};
use goodfetch_sink_http::config::{DestinationConfig, ProcessEnv, build_http_client};
use goodfetch_sink_http::error::HttpSinkError;
use goodfetch_sink_http::files::{
    FilesBackend, RemoteFileStore, RemoteProbeOutcome, RemotePutOutcome, StoreFuture,
};
use goodfetch_sink_http::protocol::{BackendFuture, SinkBackend};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::json;

use crate::error::classify_drive_error;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-google-drive";
/// Default target prefix / folder name when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "goodfetch";
const DEFAULT_API_BASE: &str = "https://www.googleapis.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Google Drive Sink process backend.
pub(crate) struct GoogleDriveBackend {
    files: FilesBackend<GoogleDriveStore>,
}

impl GoogleDriveBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        let prefix = env.target.clone();
        let sink_name = env.sink_name.clone();
        let files_cfg = env.files.clone();
        let store = GoogleDriveStore { env };
        Self {
            files: FilesBackend::new(store, prefix, sink_name, files_cfg),
        }
    }
}

impl SinkBackend for GoogleDriveBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Google Drive sink"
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

struct GoogleDriveStore {
    env: ProcessEnv,
}

#[derive(Deserialize)]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFileItem>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct DriveFileItem {
    #[serde(default)]
    name: String,
    #[serde(rename = "appProperties", default)]
    app_properties: std::collections::BTreeMap<String, String>,
}

impl GoogleDriveStore {
    fn parse_config(&self) -> Result<(DestinationConfig, reqwest::Client, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_API_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let folder_id = cfg
            .param("folder_id")
            .or_else(|| cfg.param("host"))
            .or_else(|| cfg.param("path"))
            .unwrap_or("root")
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

    async fn list_folder_keys(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        folder_id: &str,
    ) -> Result<Vec<String>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let mut keys = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut url = url::Url::parse(&cfg.api_base.join_path("/drive/v3/files"))
                .map_err(|err| HttpSinkError::config(format!("invalid Drive list URL: {err}")))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair(
                    "q",
                    &format!(
                        "'{}' in parents and trashed = false",
                        escape_query(folder_id)
                    ),
                );
                pairs.append_pair("fields", "nextPageToken,files(id,name,appProperties)");
                pairs.append_pair("pageSize", "1000");
                if let Some(ref token) = page_token {
                    pairs.append_pair("pageToken", token);
                }
            }
            let resp = client
                .get(url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "google_drive",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_drive_error,
                ));
            }
            let list: DriveFileList = serde_json::from_str(&body).map_err(|err| {
                HttpSinkError::new(
                    goodfetch_sink_http::error::SinkFailureKind::Unrecognized,
                    format!("Google Drive list response was not valid JSON: {err}"),
                )
            })?;
            for file in list.files {
                if let Some(part_key) = file.app_properties.get("goodfetch_part_key") {
                    keys.push(part_key.clone());
                } else if !file.name.is_empty() {
                    keys.push(file.name);
                }
            }
            match list.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
        Ok(keys)
    }
}

impl RemoteFileStore for GoogleDriveStore {
    fn probe_run<'a>(
        &'a self,
        _run_id: &'a str,
        _run_epoch: u64,
        _run_prefix: &'a str,
    ) -> StoreFuture<'a, RemoteProbeOutcome> {
        Box::pin(async move {
            let (cfg, client, folder_id) = self.parse_config()?;
            let secrets = cfg.secrets_for_redaction();

            // Verify folder exists and token is authorized.
            let check_url = format!(
                "{}?fields=id,name,mimeType",
                cfg.api_base
                    .join_path(&format!("/drive/v3/files/{folder_id}"))
            );
            let resp = client
                .get(&check_url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "google_drive",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_drive_error,
                ));
            }

            let part_keys = Self::list_folder_keys(&client, &cfg, &folder_id).await?;
            Ok(RemoteProbeOutcome {
                class: GuaranteeClass::Keyed,
                part_keys,
                fence_token: None,
                fence_seq: 0,
                superseded_by: None,
            })
        })
    }

    fn put_part<'a>(
        &'a self,
        key: &'a str,
        bytes: Vec<u8>,
        run_id: &'a str,
        run_epoch: u64,
        _fence_token: Option<&'a str>,
        _fence_seq: u64,
    ) -> StoreFuture<'a, RemotePutOutcome> {
        Box::pin(async move {
            let (cfg, client, folder_id) = self.parse_config()?;
            let secrets = cfg.secrets_for_redaction();

            // Idempotent check: if this exact part key already landed, skip duplicate upload.
            let existing = Self::list_folder_keys(&client, &cfg, &folder_id).await?;
            if existing.iter().any(|k| k == key) {
                return Ok(RemotePutOutcome::Written {
                    next_fence_token: None,
                    next_fence_seq: 0,
                });
            }

            let metadata = json!({
                "name": key,
                "parents": [folder_id],
                "appProperties": {
                    "goodfetch_part_key": key,
                    "goodfetch_run_id": run_id,
                    "goodfetch_run_epoch": run_epoch.to_string(),
                }
            });
            let metadata_json = serde_json::to_string(&metadata)
                .expect("invariant: Drive metadata JSON serializes");

            let boundary = "goodfetch_drive_part_boundary_7f3c9a";
            let mut body_bytes = Vec::with_capacity(metadata_json.len() + bytes.len() + 256);
            body_bytes.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata_json}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            );
            body_bytes.extend_from_slice(&bytes);
            body_bytes.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

            let upload_url = format!(
                "{}?uploadType=multipart&fields=id,name",
                cfg.upload_base.join_path("/upload/drive/v3/files")
            );
            let resp = client
                .post(&upload_url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .header(
                    CONTENT_TYPE,
                    format!("multipart/related; boundary={boundary}"),
                )
                .body(body_bytes)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let resp_text = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("google_drive", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "google_drive",
                    status,
                    &headers,
                    &resp_text,
                    Self::now(),
                    &secrets,
                    classify_drive_error,
                ));
            }
            Ok(RemotePutOutcome::Written {
                next_fence_token: None,
                next_fence_seq: 0,
            })
        })
    }
}

fn escape_query(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('\'', "\\'")
}
