//! Dropbox API v2 Files-mode backend (`goodfetch-plugin-sink-dropbox`).
//!
//! Uses Dropbox's conditional write (`mode: { ".tag": "update", "update": rev }`
//! / `mode: { ".tag": "add" }`) on `_goodfetch_deliveries/<run_id>.json` to
//! prove `GuaranteeClass::Fenced` (falling back to `Keyed` if the server returns
//! no `rev`), and uploads numbered Export parts under the configured root path.

use std::time::{Duration, SystemTime};

use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult,
};
use goodfetch_sink_http::config::{DestinationConfig, ProcessEnv, build_http_client};
use goodfetch_sink_http::error::{HttpSinkError, SinkFailureKind};
use goodfetch_sink_http::files::{
    FenceDocument, FilesBackend, RemoteFileStore, RemoteProbeOutcome, RemotePutOutcome,
    StoreFuture, fence_object_key,
};
use goodfetch_sink_http::protocol::{BackendFuture, SinkBackend};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{classify_dropbox_error, is_dropbox_conflict, is_dropbox_not_found};

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-dropbox";
/// Default target folder path when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "goodfetch";
const DEFAULT_API_BASE: &str = "https://api.dropboxapi.com";
const DEFAULT_CONTENT_BASE: &str = "https://content.dropboxapi.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Dropbox Sink process backend.
pub(crate) struct DropboxBackend {
    files: FilesBackend<DropboxStore>,
}

impl DropboxBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        let prefix = env.target.trim_matches('/').to_owned();
        let sink_name = env.sink_name.clone();
        let files_cfg = env.files.clone();
        let store = DropboxStore {
            prefix: prefix.clone(),
            env,
        };
        Self {
            files: FilesBackend::new(store, prefix, sink_name, files_cfg),
        }
    }
}

impl SinkBackend for DropboxBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Dropbox sink"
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

struct DropboxStore {
    prefix: String,
    env: ProcessEnv,
}

#[derive(Deserialize)]
struct ListFolderResponse {
    #[serde(default)]
    entries: Vec<ListFolderEntry>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    cursor: String,
}

#[derive(Deserialize)]
struct ListFolderEntry {
    #[serde(rename = ".tag", default)]
    tag: String,
    #[serde(default)]
    path_display: String,
}

#[derive(Deserialize)]
struct UploadMetadata {
    #[serde(default)]
    rev: String,
}

impl DropboxStore {
    fn parse_config(&self) -> Result<(DestinationConfig, reqwest::Client, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_CONTENT_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let root_path = cfg
            .param("root_path")
            .or_else(|| cfg.param("path"))
            .unwrap_or("")
            .trim_matches('/')
            .to_owned();
        Ok((cfg, client, root_path))
    }

    fn full_dropbox_path(root_path: &str, key: &str) -> String {
        let k = key.trim_start_matches('/');
        if root_path.is_empty() {
            format!("/{k}")
        } else {
            format!("/{root_path}/{k}")
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    async fn list_parts(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        root_path: &str,
        run_prefix: &str,
    ) -> Result<Vec<String>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let list_path = Self::full_dropbox_path(root_path, run_prefix);
        let url = cfg.api_base.join_path("/2/files/list_folder");
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .json(&json!({
                "path": list_path,
                "recursive": true,
            }))
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        if is_dropbox_not_found(status, &body) {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "dropbox",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_dropbox_error,
            ));
        }

        let mut list: ListFolderResponse = serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Dropbox list_folder response was not valid JSON: {err}"),
            )
        })?;
        let mut keys = Vec::new();
        let strip_prefix = if root_path.is_empty() {
            "/".to_owned()
        } else {
            format!("/{root_path}/")
        };
        loop {
            for entry in list.entries {
                if entry.tag == "file" {
                    let rel = entry
                        .path_display
                        .strip_prefix(&strip_prefix)
                        .unwrap_or(entry.path_display.trim_start_matches('/'));
                    keys.push(rel.to_owned());
                }
            }
            if !list.has_more || list.cursor.is_empty() {
                break;
            }
            let cont_url = cfg.api_base.join_path("/2/files/list_folder/continue");
            let cont_resp = client
                .post(&cont_url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .json(&json!({ "cursor": list.cursor }))
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
            let c_status = cont_resp.status();
            let c_headers = cont_resp.headers().clone();
            let c_body = cont_resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
            if !c_status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "dropbox",
                    c_status,
                    &c_headers,
                    &c_body,
                    Self::now(),
                    &secrets,
                    classify_dropbox_error,
                ));
            }
            list = serde_json::from_str(&c_body).map_err(|err| {
                HttpSinkError::new(
                    SinkFailureKind::Unrecognized,
                    format!("Dropbox list_folder/continue response was not valid JSON: {err}"),
                )
            })?;
        }
        Ok(keys)
    }

    async fn read_fence(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        fence_path: &str,
    ) -> Result<Option<(FenceDocument, String)>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg.upload_base.join_path("/2/files/download");
        let arg = serde_json::to_string(&json!({ "path": fence_path }))
            .expect("invariant: Dropbox-API-Arg serializes");
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header("Dropbox-API-Arg", arg)
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        if is_dropbox_not_found(status, &body) {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "dropbox",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_dropbox_error,
            ));
        }
        let rev = headers
            .get("dropbox-api-result")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.get("rev").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let doc: FenceDocument = serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Dropbox fence document was not valid JSON: {err}"),
            )
        })?;
        Ok(Some((doc, rev)))
    }

    async fn write_fence_conditional(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        fence_path: &str,
        doc: &FenceDocument,
        expected_rev: Option<&str>,
    ) -> Result<Result<Option<String>, ()>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg.upload_base.join_path("/2/files/upload");
        let mode = match expected_rev {
            Some(rev) if !rev.is_empty() => json!({ ".tag": "update", "update": rev }),
            _ => json!({ ".tag": "add" }),
        };
        let arg = serde_json::to_string(&json!({
            "path": fence_path,
            "mode": mode,
            "autorename": false,
            "mute": true,
        }))
        .expect("invariant: Dropbox-API-Arg serializes");
        let payload = serde_json::to_vec(doc).expect("invariant: FenceDocument serializes to JSON");
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header("Dropbox-API-Arg", arg)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(payload)
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
        if is_dropbox_conflict(status, &body) {
            return Ok(Err(()));
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "dropbox",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_dropbox_error,
            ));
        }
        let rev = serde_json::from_str::<UploadMetadata>(&body)
            .ok()
            .map(|m| m.rev)
            .filter(|r| !r.is_empty());
        Ok(Ok(rev))
    }
}

impl RemoteFileStore for DropboxStore {
    fn probe_run<'a>(
        &'a self,
        run_id: &'a str,
        run_epoch: u64,
        run_prefix: &'a str,
    ) -> StoreFuture<'a, RemoteProbeOutcome> {
        Box::pin(async move {
            let (cfg, client, root_path) = self.parse_config()?;
            let fence_rel = fence_object_key(&self.prefix, run_id);
            let fence_path = Self::full_dropbox_path(&root_path, &fence_rel);

            // Attempt conditional fence read + write (one retry on concurrent conflict).
            let mut fence_token: Option<String> = None;
            let mut fence_seq: u64 = 0;
            let mut superseded_by: Option<u64> = None;
            let mut class = GuaranteeClass::Keyed;

            for _attempt in 0..2 {
                let current = Self::read_fence(&client, &cfg, &fence_path).await?;
                if let Some((ref doc, _)) = current
                    && doc.run_epoch > run_epoch
                {
                    class = GuaranteeClass::Fenced;
                    superseded_by = Some(doc.run_epoch);
                    break;
                }
                let next_seq = current.as_ref().map_or(1, |(d, _)| d.seq + 1);
                let expected_rev = current.as_ref().map(|(_, rev)| rev.as_str());
                let new_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: next_seq,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &fence_path,
                    &new_doc,
                    expected_rev,
                )
                .await?
                {
                    Ok(Some(rev)) => {
                        class = GuaranteeClass::Fenced;
                        fence_token = Some(rev);
                        fence_seq = next_seq;
                        break;
                    }
                    Ok(None) => {
                        class = GuaranteeClass::Keyed;
                        break;
                    }
                    Err(()) => {
                        // Conflict: loop once to inspect superseding epoch.
                    }
                }
            }

            let part_keys = Self::list_parts(&client, &cfg, &root_path, run_prefix).await?;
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
            let (cfg, client, root_path) = self.parse_config()?;
            let secrets = cfg.secrets_for_redaction();

            let mut next_fence_token = fence_token.map(str::to_owned);
            let mut next_fence_seq = fence_seq;

            if let Some(rev) = fence_token {
                let fence_rel = fence_object_key(&self.prefix, run_id);
                let fence_path = Self::full_dropbox_path(&root_path, &fence_rel);
                let next_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: fence_seq + 1,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &fence_path,
                    &next_doc,
                    Some(rev),
                )
                .await?
                {
                    Ok(new_rev) => {
                        next_fence_token = new_rev;
                        next_fence_seq = fence_seq + 1;
                    }
                    Err(()) => {
                        if let Some((doc, _)) = Self::read_fence(&client, &cfg, &fence_path).await?
                            && doc.run_epoch > run_epoch
                        {
                            return Ok(RemotePutOutcome::Superseded {
                                run_epoch: doc.run_epoch,
                            });
                        }
                        return Err(HttpSinkError::new(
                            SinkFailureKind::Transient,
                            "Dropbox fence rev conflict during write; will re-probe",
                        ));
                    }
                }
            }

            let part_path = Self::full_dropbox_path(&root_path, key);
            let arg = serde_json::to_string(&json!({
                "path": part_path,
                "mode": "overwrite",
                "autorename": false,
                "mute": true,
            }))
            .expect("invariant: Dropbox-API-Arg serializes");
            let url = cfg.upload_base.join_path("/2/files/upload");
            let resp = client
                .post(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .header("Dropbox-API-Arg", arg)
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(bytes)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("dropbox", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "dropbox",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_dropbox_error,
                ));
            }
            Ok(RemotePutOutcome::Written {
                next_fence_token,
                next_fence_seq,
            })
        })
    }
}
