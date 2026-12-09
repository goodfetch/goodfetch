//! Microsoft Graph OneDrive/SharePoint Files-mode backend
//! (`goodfetch-plugin-sink-onedrive`).
//!
//! Uses Microsoft Graph's `If-None-Match: *` / `If-Match: <eTag>` conditional
//! writes on `_goodfetch_deliveries/<run_id>.json` to prove
//! `GuaranteeClass::Fenced` (falling back to `Keyed` if the server omits an
//! ETag), and uploads numbered Export parts under `/root:/<key>:/content`.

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
use http::StatusCode;
use http::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::Value;

use crate::error::classify_onedrive_error;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-onedrive";
/// Default target folder prefix when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "goodfetch";
const DEFAULT_API_BASE: &str = "https://graph.microsoft.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party OneDrive / SharePoint Sink process backend.
pub(crate) struct OneDriveBackend {
    files: FilesBackend<OneDriveStore>,
}

impl OneDriveBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        let prefix = env.target.trim_matches('/').to_owned();
        let sink_name = env.sink_name.clone();
        let files_cfg = env.files.clone();
        let store = OneDriveStore {
            prefix: prefix.clone(),
            env,
        };
        Self {
            files: FilesBackend::new(store, prefix, sink_name, files_cfg),
        }
    }
}

impl SinkBackend for OneDriveBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "OneDrive sink"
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

struct OneDriveStore {
    prefix: String,
    env: ProcessEnv,
}

#[derive(Deserialize)]
struct ChildrenPage {
    #[serde(default)]
    value: Vec<DriveItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
}

#[derive(Deserialize)]
struct DriveItem {
    #[serde(default)]
    name: String,
    folder: Option<Value>,
}

impl OneDriveStore {
    fn parse_config(&self) -> Result<(DestinationConfig, reqwest::Client, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_API_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let drive_base = match cfg.param("drive_id") {
            Some(id) => format!("/v1.0/drives/{id}"),
            None => "/v1.0/me/drive".to_owned(),
        };
        Ok((cfg, client, drive_base))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn content_url(cfg: &DestinationConfig, drive_base: &str, rel_path: &str) -> String {
        let clean = rel_path.trim_matches('/');
        cfg.api_base
            .join_path(&format!("{drive_base}/root:/{clean}:/content"))
    }

    fn item_url(cfg: &DestinationConfig, drive_base: &str, rel_path: &str) -> String {
        let clean = rel_path.trim_matches('/');
        cfg.api_base
            .join_path(&format!("{drive_base}/root:/{clean}"))
    }

    fn children_url(cfg: &DestinationConfig, drive_base: &str, rel_path: &str) -> String {
        let clean = rel_path.trim_matches('/');
        cfg.api_base
            .join_path(&format!("{drive_base}/root:/{clean}:/children"))
    }

    async fn read_fence(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        drive_base: &str,
        fence_rel: &str,
    ) -> Result<Option<(FenceDocument, String)>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let meta_resp = client
            .get(Self::item_url(cfg, drive_base, fence_rel))
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        let meta_status = meta_resp.status();
        let meta_headers = meta_resp.headers().clone();
        let meta_body = meta_resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        if meta_status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !meta_status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "onedrive",
                meta_status,
                &meta_headers,
                &meta_body,
                Self::now(),
                &secrets,
                classify_onedrive_error,
            ));
        }
        let etag = serde_json::from_str::<Value>(&meta_body)
            .ok()
            .and_then(|v| v.get("eTag").and_then(Value::as_str).map(str::to_owned))
            .or_else(|| {
                meta_headers
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            })
            .unwrap_or_default();

        let content_resp = client
            .get(Self::content_url(cfg, drive_base, fence_rel))
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        let c_status = content_resp.status();
        let c_headers = content_resp.headers().clone();
        let c_body = content_resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        if c_status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !c_status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "onedrive",
                c_status,
                &c_headers,
                &c_body,
                Self::now(),
                &secrets,
                classify_onedrive_error,
            ));
        }
        let doc: FenceDocument = serde_json::from_str(&c_body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("OneDrive fence document was not valid JSON: {err}"),
            )
        })?;
        Ok(Some((doc, etag)))
    }

    async fn write_fence_conditional(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        drive_base: &str,
        fence_rel: &str,
        doc: &FenceDocument,
        expected_etag: Option<&str>,
    ) -> Result<Result<Option<String>, ()>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let payload = serde_json::to_vec(doc).expect("invariant: FenceDocument serializes");
        let mut req = client
            .put(Self::content_url(cfg, drive_base, fence_rel))
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header(CONTENT_TYPE, "application/json")
            .body(payload);
        req = match expected_etag {
            Some(etag) if !etag.is_empty() => req.header(IF_MATCH, etag),
            _ => req.header(IF_NONE_MATCH, "*"),
        };
        let resp = req
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
        if status == StatusCode::PRECONDITION_FAILED || status == StatusCode::CONFLICT {
            return Ok(Err(()));
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "onedrive",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_onedrive_error,
            ));
        }
        let new_etag = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("eTag").and_then(Value::as_str).map(str::to_owned))
            .or_else(|| {
                headers
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            })
            .filter(|e| !e.is_empty());
        Ok(Ok(new_etag))
    }

    async fn list_parts_recursive(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        drive_base: &str,
        run_prefix: &str,
    ) -> Result<Vec<String>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let mut keys = Vec::new();
        let mut queue = vec![run_prefix.trim_matches('/').to_owned()];

        while let Some(folder) = queue.pop() {
            let mut next_url = Some(Self::children_url(cfg, drive_base, &folder));
            while let Some(url) = next_url.take() {
                let resp = client
                    .get(&url)
                    .header(AUTHORIZATION, cfg.token.authorization_header())
                    .send()
                    .await
                    .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
                let status = resp.status();
                let headers = resp.headers().clone();
                let body = resp
                    .text()
                    .await
                    .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
                if status == StatusCode::NOT_FOUND {
                    break;
                }
                if !status.is_success() {
                    return Err(HttpSinkError::from_http_response(
                        "onedrive",
                        status,
                        &headers,
                        &body,
                        Self::now(),
                        &secrets,
                        classify_onedrive_error,
                    ));
                }
                let page: ChildrenPage = serde_json::from_str(&body).map_err(|err| {
                    HttpSinkError::new(
                        SinkFailureKind::Unrecognized,
                        format!("OneDrive children response was not valid JSON: {err}"),
                    )
                })?;
                for item in page.value {
                    if item.name.is_empty() {
                        continue;
                    }
                    let child_rel = if folder.is_empty() {
                        item.name
                    } else {
                        format!("{folder}/{}", item.name)
                    };
                    if item.folder.is_some() {
                        queue.push(child_rel);
                    } else {
                        keys.push(child_rel);
                    }
                }
                next_url = page.next_link.filter(|l| !l.is_empty());
            }
        }
        Ok(keys)
    }
}

impl RemoteFileStore for OneDriveStore {
    fn probe_run<'a>(
        &'a self,
        run_id: &'a str,
        run_epoch: u64,
        run_prefix: &'a str,
    ) -> StoreFuture<'a, RemoteProbeOutcome> {
        Box::pin(async move {
            let (cfg, client, drive_base) = self.parse_config()?;
            let fence_rel = fence_object_key(&self.prefix, run_id);

            let mut fence_token: Option<String> = None;
            let mut fence_seq: u64 = 0;
            let mut superseded_by: Option<u64> = None;
            let mut class = GuaranteeClass::Keyed;

            for _attempt in 0..2 {
                let current = Self::read_fence(&client, &cfg, &drive_base, &fence_rel).await?;
                if let Some((ref doc, _)) = current
                    && doc.run_epoch > run_epoch
                {
                    class = GuaranteeClass::Fenced;
                    superseded_by = Some(doc.run_epoch);
                    break;
                }
                let next_seq = current.as_ref().map_or(1, |(d, _)| d.seq + 1);
                let expected_etag = current.as_ref().map(|(_, e)| e.as_str());
                let new_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: next_seq,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &drive_base,
                    &fence_rel,
                    &new_doc,
                    expected_etag,
                )
                .await?
                {
                    Ok(Some(etag)) => {
                        class = GuaranteeClass::Fenced;
                        fence_token = Some(etag);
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

            let part_keys =
                Self::list_parts_recursive(&client, &cfg, &drive_base, run_prefix).await?;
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
            let (cfg, client, drive_base) = self.parse_config()?;
            let secrets = cfg.secrets_for_redaction();

            let mut next_fence_token = fence_token.map(str::to_owned);
            let mut next_fence_seq = fence_seq;

            if let Some(etag) = fence_token {
                let fence_rel = fence_object_key(&self.prefix, run_id);
                let next_doc = FenceDocument {
                    run_id: run_id.to_owned(),
                    run_epoch,
                    seq: fence_seq + 1,
                };
                match Self::write_fence_conditional(
                    &client,
                    &cfg,
                    &drive_base,
                    &fence_rel,
                    &next_doc,
                    Some(etag),
                )
                .await?
                {
                    Ok(new_etag) => {
                        next_fence_token = new_etag;
                        next_fence_seq = fence_seq + 1;
                    }
                    Err(()) => {
                        if let Some((doc, _)) =
                            Self::read_fence(&client, &cfg, &drive_base, &fence_rel).await?
                            && doc.run_epoch > run_epoch
                        {
                            return Ok(RemotePutOutcome::Superseded {
                                run_epoch: doc.run_epoch,
                            });
                        }
                        return Err(HttpSinkError::new(
                            SinkFailureKind::Transient,
                            "OneDrive fence ETag conflict during write; will re-probe",
                        ));
                    }
                }
            }

            let resp = client
                .put(Self::content_url(&cfg, &drive_base, key))
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(bytes)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("onedrive", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "onedrive",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_onedrive_error,
                ));
            }
            Ok(RemotePutOutcome::Written {
                next_fence_token,
                next_fence_seq,
            })
        })
    }
}
