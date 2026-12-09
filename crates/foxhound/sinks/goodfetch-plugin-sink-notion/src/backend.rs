//! Notion REST API v1 backend (`goodfetch-plugin-sink-notion`).
//!
//! Creates and updates database pages via `/v1/databases/{id}/query`,
//! `POST /v1/pages`, and `PATCH /v1/pages/{id}` with `Notion-Version: 2022-06-28`.
//! Performs engine-side lookup for deduplication and keyed write modes (ADR 0026),
//! splits long UTF-8 strings across <= 2,000-char `rich_text` segments for
//! lossless byte-for-byte Unicode round-tripping, and reports
//! `GuaranteeClass::AtLeastOnce`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult, SinkPluginRejectedRecord,
    WriteMode,
};
use goodfetch_sink_http::config::{DestinationConfig, ProcessEnv, build_http_client};
use goodfetch_sink_http::error::{HttpSinkError, SinkFailureKind};
use goodfetch_sink_http::protocol::{BackendFuture, SinkBackend};
use goodfetch_sink_http::table::{
    COL_DATASET, COL_DELIVERY_ID, COL_KEY, COL_RECORD_NUMBER, COL_RUN_EPOCH, COL_RUN_ID,
    COL_VALID_TO, ContractOutcome, apply_schema_contract, build_row_map, encode_record_key,
    extract_user_fields, value_to_cell_string,
};
use http::header::AUTHORIZATION;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::error::classify_notion_error;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-notion";
/// Default database target when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "records";
const DEFAULT_API_BASE: &str = "https://api.notion.com";
const NOTION_VERSION_HEADER: &str = "Notion-Version";
const NOTION_VERSION: &str = "2022-06-28";
/// Notion `rich_text` element character cap.
const NOTION_RICH_TEXT_CHUNK_CHARS: usize = 2_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Notion Sink process backend.
pub(crate) struct NotionBackend {
    env: ProcessEnv,
    replace_buffer: Mutex<Option<ReplaceStage>>,
}

struct ReplaceStage {
    run_id: String,
    run_epoch: u64,
    rows: Vec<Map<String, Value>>,
}

#[derive(Deserialize)]
struct DatabaseMeta {
    #[serde(default)]
    properties: Map<String, Value>,
}

#[derive(Deserialize)]
struct QueryResponse {
    #[serde(default)]
    results: Vec<NotionPage>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct NotionPage {
    #[serde(default)]
    id: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    properties: Map<String, Value>,
}

impl NotionBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        Self {
            env,
            replace_buffer: Mutex::new(None),
        }
    }

    fn parse_config(&self) -> Result<(DestinationConfig, reqwest::Client, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_API_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let database_id = cfg
            .param("database_id")
            .or_else(|| cfg.param("host"))
            .or_else(|| cfg.param("path"))
            .or(self.env.database.as_deref())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                HttpSinkError::config("Notion destination requires `database_id` (in JSON or URI)")
            })?
            .to_owned();
        Ok((cfg, client, database_id))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    async fn get_database(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        database_id: &str,
    ) -> Result<DatabaseMeta, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg
            .api_base
            .join_path(&format!("/v1/databases/{database_id}"));
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header(NOTION_VERSION_HEADER, NOTION_VERSION)
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "notion",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_notion_error,
            ));
        }
        serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Notion database response was not valid JSON: {err}"),
            )
        })
    }

    async fn query_all_pages(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        database_id: &str,
    ) -> Result<Vec<NotionPage>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg
            .api_base
            .join_path(&format!("/v1/databases/{database_id}/query"));
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let mut req_body = Map::new();
            req_body.insert("page_size".to_owned(), json!(100));
            if let Some(ref c) = cursor {
                req_body.insert("start_cursor".to_owned(), Value::String(c.clone()));
            }
            let resp = client
                .post(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .header(NOTION_VERSION_HEADER, NOTION_VERSION)
                .json(&req_body)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
            if !status.is_success() {
                return Err(HttpSinkError::from_http_response(
                    "notion",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_notion_error,
                ));
            }
            let page: QueryResponse = serde_json::from_str(&body).map_err(|err| {
                HttpSinkError::new(
                    SinkFailureKind::Unrecognized,
                    format!("Notion query response was not valid JSON: {err}"),
                )
            })?;
            all.extend(page.results.into_iter().filter(|p| !p.archived));
            if !page.has_more {
                break;
            }
            match page.next_cursor.filter(|c| !c.is_empty()) {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(all)
    }

    async fn create_page(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        database_id: &str,
        title_prop: Option<&str>,
        row: &Map<String, Value>,
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg.api_base.join_path("/v1/pages");
        let props = encode_notion_properties(row, title_prop);
        let payload = json!({
            "parent": { "database_id": database_id },
            "properties": props,
        });
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header(NOTION_VERSION_HEADER, NOTION_VERSION)
            .json(&payload)
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "notion",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_notion_error,
            ));
        }
        Ok(())
    }

    async fn patch_page(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        page_id: &str,
        payload: Value,
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = cfg.api_base.join_path(&format!("/v1/pages/{page_id}"));
        let resp = client
            .patch(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .header(NOTION_VERSION_HEADER, NOTION_VERSION)
            .json(&payload)
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("notion", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "notion",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_notion_error,
            ));
        }
        Ok(())
    }

    async fn probe_impl(
        &self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, HttpSinkError> {
        let (cfg, client, database_id) = self.parse_config()?;
        let _meta = Self::get_database(&client, &cfg, &database_id).await?;
        let pages = Self::query_all_pages(&client, &cfg, &database_id).await?;

        let mut delivered: BTreeMap<String, u64> = BTreeMap::new();
        for page in &pages {
            let rid = read_prop_string(&page.properties, COL_RUN_ID).unwrap_or_default();
            let ep = read_prop_u64(&page.properties, COL_RUN_EPOCH).unwrap_or(0);
            if rid != params.run_id || ep != params.run_epoch {
                continue;
            }
            if let (Some(ds), Some(num)) = (
                read_prop_string(&page.properties, COL_DATASET),
                read_prop_u64(&page.properties, COL_RECORD_NUMBER),
            ) {
                delivered
                    .entry(ds)
                    .and_modify(|max| *max = (*max).max(num))
                    .or_insert(num);
            }
        }
        Ok(SinkPluginProbeResult {
            guarantee_class: GuaranteeClass::AtLeastOnce,
            delivered,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Notion delivery coordinates database lookup, schema contract enforcement, and write-mode page dispatch in one pass"
    )]
    async fn deliver_impl(
        &self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, HttpSinkError> {
        let (cfg, client, database_id) = self.parse_config()?;
        let meta = Self::get_database(&client, &cfg, &database_id).await?;
        let title_prop = find_title_property(&meta.properties);
        let pages = Self::query_all_pages(&client, &cfg, &database_id).await?;

        let mut known_cols: BTreeSet<String> = meta
            .properties
            .keys()
            .filter(|k| !k.starts_with("_goodfetch_"))
            .cloned()
            .collect();
        let mut seen_delivery_ids = BTreeSet::new();
        let mut key_to_page: BTreeMap<String, String> = BTreeMap::new();
        let mut open_history_page: BTreeMap<String, String> = BTreeMap::new();

        for page in &pages {
            for k in page.properties.keys() {
                if !k.starts_with("_goodfetch_") {
                    known_cols.insert(k.clone());
                }
            }
            if let Some(did) = read_prop_string(&page.properties, COL_DELIVERY_ID)
                && !did.is_empty()
            {
                seen_delivery_ids.insert(did);
            }
            if let Some(key) = read_prop_string(&page.properties, COL_KEY)
                && !key.is_empty()
            {
                key_to_page.insert(key.clone(), page.id.clone());
                let is_open =
                    read_prop_string(&page.properties, COL_VALID_TO).is_none_or(|s| s.is_empty());
                if is_open {
                    open_history_page.insert(key, page.id.clone());
                }
            }
        }

        let mut rejected = Vec::new();
        let mut replace_rows = Vec::new();

        for record in &params.records {
            if seen_delivery_ids.contains(&record.delivery_id) {
                continue;
            }
            let raw_fields = extract_user_fields(&record.value, self.env.schema.flatten);
            let fields = match apply_schema_contract(self.env.schema, &known_cols, raw_fields) {
                ContractOutcome::Accept {
                    fields,
                    added_columns,
                } => {
                    for c in added_columns {
                        known_cols.insert(c);
                    }
                    fields
                }
                ContractOutcome::DiscardRow => continue,
                ContractOutcome::Reject(reason) => {
                    rejected.push(SinkPluginRejectedRecord {
                        delivery_id: record.delivery_id.clone(),
                        number: record.number,
                        reason,
                    });
                    continue;
                }
            };
            let row = build_row_map(params, record, &fields);
            let key_opt = encode_record_key(&params.dataset, record);
            match params.write_mode {
                WriteMode::Replace => {
                    replace_rows.push(row);
                }
                WriteMode::Append => {
                    Self::create_page(&client, &cfg, &database_id, title_prop.as_deref(), &row)
                        .await?;
                }
                WriteMode::InsertOnly => {
                    if let Some(ref k) = key_opt
                        && key_to_page.contains_key(k)
                    {
                        continue;
                    }
                    Self::create_page(&client, &cfg, &database_id, title_prop.as_deref(), &row)
                        .await?;
                    if let Some(k) = key_opt {
                        key_to_page.insert(k, String::new());
                    }
                }
                WriteMode::Upsert => {
                    if let Some(ref k) = key_opt
                        && let Some(page_id) = key_to_page.get(k).filter(|id| !id.is_empty())
                    {
                        let props = encode_notion_properties(&row, title_prop.as_deref());
                        Self::patch_page(&client, &cfg, page_id, json!({ "properties": props }))
                            .await?;
                    } else {
                        Self::create_page(&client, &cfg, &database_id, title_prop.as_deref(), &row)
                            .await?;
                    }
                }
                WriteMode::History => {
                    if let Some(ref k) = key_opt
                        && let Some(open_id) = open_history_page.remove(k)
                    {
                        let mut close_map = Map::new();
                        close_map.insert(
                            COL_VALID_TO.to_owned(),
                            Value::String(record.committed_at.clone()),
                        );
                        let close_props = encode_notion_properties(&close_map, None);
                        Self::patch_page(
                            &client,
                            &cfg,
                            &open_id,
                            json!({ "properties": close_props }),
                        )
                        .await?;
                    }
                    Self::create_page(&client, &cfg, &database_id, title_prop.as_deref(), &row)
                        .await?;
                }
            }
            seen_delivery_ids.insert(record.delivery_id.clone());
        }

        if params.write_mode == WriteMode::Replace {
            let mut guard = self.replace_buffer.lock().await;
            let stage = match guard.as_mut() {
                Some(s) if s.run_id == params.run_id && s.run_epoch == params.run_epoch => s,
                _ => {
                    *guard = Some(ReplaceStage {
                        run_id: params.run_id.clone(),
                        run_epoch: params.run_epoch,
                        rows: Vec::new(),
                    });
                    guard.as_mut().expect("invariant: stage set above")
                }
            };
            stage.rows.extend(replace_rows);
        }

        Ok(SinkPluginDeliverResult {
            delivered: rejected.is_empty(),
            superseded_run_epoch: None,
            rejected,
        })
    }

    async fn finish_impl(
        &self,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, HttpSinkError> {
        let staged = {
            let mut guard = self.replace_buffer.lock().await;
            if guard
                .as_ref()
                .is_some_and(|s| s.run_id == params.run_id && s.run_epoch == params.run_epoch)
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(stage) = staged {
            let (cfg, client, database_id) = self.parse_config()?;
            let meta = Self::get_database(&client, &cfg, &database_id).await?;
            let title_prop = find_title_property(&meta.properties);
            let existing = Self::query_all_pages(&client, &cfg, &database_id).await?;
            for page in existing {
                Self::patch_page(&client, &cfg, &page.id, json!({ "archived": true })).await?;
            }
            for row in &stage.rows {
                Self::create_page(&client, &cfg, &database_id, title_prop.as_deref(), row).await?;
            }
        }
        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }
}

impl SinkBackend for NotionBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Notion sink"
    }

    fn probe<'a>(
        &'a self,
        params: &'a SinkPluginProbeParams,
    ) -> BackendFuture<'a, SinkPluginProbeResult> {
        Box::pin(self.probe_impl(params))
    }

    fn deliver<'a>(
        &'a self,
        params: &'a SinkPluginDeliverParams,
    ) -> BackendFuture<'a, SinkPluginDeliverResult> {
        Box::pin(self.deliver_impl(params))
    }

    fn finish<'a>(
        &'a self,
        params: &'a SinkPluginFinishParams,
    ) -> BackendFuture<'a, SinkPluginFinishResult> {
        Box::pin(self.finish_impl(params))
    }
}

fn find_title_property(properties: &Map<String, Value>) -> Option<String> {
    properties.iter().find_map(|(name, def)| {
        let is_title =
            def.get("type").and_then(Value::as_str) == Some("title") || def.get("title").is_some();
        is_title.then(|| name.clone())
    })
}

fn encode_text_segments(text: &str) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut segments = Vec::new();
    let mut chunk = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        chunk.push(ch);
        count += 1;
        if count >= NOTION_RICH_TEXT_CHUNK_CHARS {
            segments.push(json!({
                "type": "text",
                "text": { "content": std::mem::take(&mut chunk) }
            }));
            count = 0;
        }
    }
    if !chunk.is_empty() {
        segments.push(json!({
            "type": "text",
            "text": { "content": chunk }
        }));
    }
    segments
}

fn encode_notion_properties(
    row: &Map<String, Value>,
    title_prop: Option<&str>,
) -> Map<String, Value> {
    let mut props = Map::new();
    for (k, v) in row {
        if title_prop == Some(k.as_str()) {
            let text = value_to_cell_string(v);
            props.insert(k.clone(), json!({ "title": encode_text_segments(&text) }));
            continue;
        }
        let encoded = match v {
            Value::Null => json!({ "rich_text": [] }),
            Value::Bool(b) => json!({ "checkbox": b }),
            Value::Number(n) => json!({ "number": n }),
            Value::String(s) => json!({ "rich_text": encode_text_segments(s) }),
            Value::Array(_) | Value::Object(_) => {
                json!({ "rich_text": encode_text_segments(&value_to_cell_string(v)) })
            }
        };
        props.insert(k.clone(), encoded);
    }
    if let Some(title_name) = title_prop
        && !props.contains_key(title_name)
    {
        let fallback = row
            .get(COL_DELIVERY_ID)
            .and_then(Value::as_str)
            .unwrap_or("record");
        props.insert(
            title_name.to_owned(),
            json!({ "title": encode_text_segments(fallback) }),
        );
    }
    props
}

fn read_prop_string(props: &Map<String, Value>, name: &str) -> Option<String> {
    let prop = props.get(name)?;
    if let Some(arr) = prop
        .get("rich_text")
        .or_else(|| prop.get("title"))
        .and_then(Value::as_array)
    {
        let mut out = String::new();
        for seg in arr {
            if let Some(content) = seg
                .get("text")
                .and_then(|t| t.get("content"))
                .and_then(Value::as_str)
                .or_else(|| seg.get("plain_text").and_then(Value::as_str))
            {
                out.push_str(content);
            }
        }
        return Some(out);
    }
    prop.as_str().map(str::to_owned)
}

fn read_prop_u64(props: &Map<String, Value>, name: &str) -> Option<u64> {
    let prop = props.get(name)?;
    prop.get("number")
        .and_then(Value::as_u64)
        .or_else(|| read_prop_string(props, name)?.parse::<u64>().ok())
}
