//! Airtable Web API v0 backend (`goodfetch-plugin-sink-airtable`).
//!
//! Uses Airtable's native `performUpsert` (`fieldsToMergeOn`) in chunks of at
//! most 10 records per request (matching Airtable's published 5 req/s & 10
//! records/request API limits) to prove `GuaranteeClass::Keyed`.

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

use crate::error::{classify_airtable_error, with_airtable_backoff};

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-airtable";
/// Default table name when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "records";
const DEFAULT_API_BASE: &str = "https://api.airtable.com";
/// Airtable's hard per-request record cap (ADR 0026).
const AIRTABLE_MAX_BATCH: usize = 10;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Airtable Sink process backend.
pub(crate) struct AirtableBackend {
    env: ProcessEnv,
    replace_buffer: Mutex<Option<ReplaceStage>>,
}

struct ReplaceStage {
    run_id: String,
    run_epoch: u64,
    rows: Vec<Map<String, Value>>,
}

#[derive(Deserialize)]
struct AirtableListResponse {
    #[serde(default)]
    records: Vec<AirtableRecord>,
    #[serde(default)]
    offset: Option<String>,
}

#[derive(Deserialize)]
struct AirtableRecord {
    #[serde(default)]
    id: String,
    #[serde(default)]
    fields: Map<String, Value>,
}

impl AirtableBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        Self {
            env,
            replace_buffer: Mutex::new(None),
        }
    }

    fn parse_config(
        &self,
    ) -> Result<(DestinationConfig, reqwest::Client, String, String), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_API_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let base_id = cfg
            .param("base_id")
            .or_else(|| cfg.param("host"))
            .or(self.env.database.as_deref())
            .ok_or_else(|| {
                HttpSinkError::config("Airtable destination requires `base_id` (in JSON or URI)")
            })?
            .to_owned();
        let table = cfg
            .param("table")
            .or_else(|| cfg.param("path"))
            .unwrap_or(&self.env.target)
            .to_owned();
        Ok((cfg, client, base_id, table))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn table_url(cfg: &DestinationConfig, base_id: &str, table: &str) -> String {
        let encoded_table: String =
            url::form_urlencoded::byte_serialize(table.as_bytes()).collect();
        cfg.api_base
            .join_path(&format!("/v0/{base_id}/{encoded_table}"))
    }

    async fn list_all_records(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        base_id: &str,
        table: &str,
    ) -> Result<Vec<AirtableRecord>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let base_url = Self::table_url(cfg, base_id, table);
        let mut all = Vec::new();
        let mut offset: Option<String> = None;

        loop {
            let mut url = url::Url::parse(&base_url)
                .map_err(|err| HttpSinkError::config(format!("invalid Airtable URL: {err}")))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("pageSize", "100");
                if let Some(ref off) = offset {
                    pairs.append_pair("offset", off);
                }
            }
            let resp = client
                .get(url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            if !status.is_success() {
                return Err(with_airtable_backoff(HttpSinkError::from_http_response(
                    "airtable",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_airtable_error,
                )));
            }
            let page: AirtableListResponse = serde_json::from_str(&body).map_err(|err| {
                HttpSinkError::new(
                    SinkFailureKind::Unrecognized,
                    format!("Airtable list response was not valid JSON: {err}"),
                )
            })?;
            all.extend(page.records);
            match page.offset.filter(|o| !o.is_empty()) {
                Some(next) => offset = Some(next),
                None => break,
            }
        }
        Ok(all)
    }

    async fn upsert_chunks(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        base_id: &str,
        table: &str,
        merge_field: &str,
        rows: &[Map<String, Value>],
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = Self::table_url(cfg, base_id, table);
        for chunk in rows.chunks(AIRTABLE_MAX_BATCH) {
            let records: Vec<Value> = chunk
                .iter()
                .map(|fields| json!({ "fields": to_airtable_fields(fields) }))
                .collect();
            let payload = json!({
                "performUpsert": {
                    "fieldsToMergeOn": [merge_field],
                },
                "typecast": false,
                "records": records,
            });
            let resp = client
                .patch(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .json(&payload)
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            if !status.is_success() {
                return Err(with_airtable_backoff(HttpSinkError::from_http_response(
                    "airtable",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_airtable_error,
                )));
            }
        }
        Ok(())
    }

    async fn create_chunks(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        base_id: &str,
        table: &str,
        rows: &[Map<String, Value>],
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = Self::table_url(cfg, base_id, table);
        for chunk in rows.chunks(AIRTABLE_MAX_BATCH) {
            let records: Vec<Value> = chunk
                .iter()
                .map(|fields| json!({ "fields": to_airtable_fields(fields) }))
                .collect();
            let resp = client
                .post(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .json(&json!({ "typecast": false, "records": records }))
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            if !status.is_success() {
                return Err(with_airtable_backoff(HttpSinkError::from_http_response(
                    "airtable",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_airtable_error,
                )));
            }
        }
        Ok(())
    }

    async fn patch_by_id_chunks(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        base_id: &str,
        table: &str,
        updates: &[(String, Map<String, Value>)],
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = Self::table_url(cfg, base_id, table);
        for chunk in updates.chunks(AIRTABLE_MAX_BATCH) {
            let records: Vec<Value> = chunk
                .iter()
                .map(|(id, fields)| json!({ "id": id, "fields": to_airtable_fields(fields) }))
                .collect();
            let resp = client
                .patch(&url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .json(&json!({ "typecast": false, "records": records }))
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            if !status.is_success() {
                return Err(with_airtable_backoff(HttpSinkError::from_http_response(
                    "airtable",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_airtable_error,
                )));
            }
        }
        Ok(())
    }

    async fn delete_ids(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        base_id: &str,
        table: &str,
        ids: &[String],
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let base_url = Self::table_url(cfg, base_id, table);
        for chunk in ids.chunks(AIRTABLE_MAX_BATCH) {
            let mut url = url::Url::parse(&base_url)
                .map_err(|err| HttpSinkError::config(format!("invalid Airtable URL: {err}")))?;
            {
                let mut pairs = url.query_pairs_mut();
                for id in chunk {
                    pairs.append_pair("records[]", id);
                }
            }
            let resp = client
                .delete(url)
                .header(AUTHORIZATION, cfg.token.authorization_header())
                .send()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|err| HttpSinkError::from_reqwest("airtable", &err, &secrets))?;
            if !status.is_success() {
                return Err(with_airtable_backoff(HttpSinkError::from_http_response(
                    "airtable",
                    status,
                    &headers,
                    &body,
                    Self::now(),
                    &secrets,
                    classify_airtable_error,
                )));
            }
        }
        Ok(())
    }

    async fn probe_impl(
        &self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, HttpSinkError> {
        let (cfg, client, base_id, table) = self.parse_config()?;
        let existing = Self::list_all_records(&client, &cfg, &base_id, &table).await?;
        let mut delivered: BTreeMap<String, u64> = BTreeMap::new();
        for rec in &existing {
            let rid = rec
                .fields
                .get(COL_RUN_ID)
                .and_then(Value::as_str)
                .unwrap_or_default();
            let ep = rec
                .fields
                .get(COL_RUN_EPOCH)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if rid != params.run_id || ep != params.run_epoch {
                continue;
            }
            if let (Some(ds), Some(num)) = (
                rec.fields.get(COL_DATASET).and_then(Value::as_str),
                rec.fields.get(COL_RECORD_NUMBER).and_then(Value::as_u64),
            ) {
                delivered
                    .entry(ds.to_owned())
                    .and_modify(|max| *max = (*max).max(num))
                    .or_insert(num);
            }
        }
        Ok(SinkPluginProbeResult {
            guarantee_class: GuaranteeClass::Keyed,
            delivered,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Airtable delivery coordinates schema contract checks, deduplication, and 10-record chunked write modes in one pass"
    )]
    async fn deliver_impl(
        &self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, HttpSinkError> {
        let (cfg, client, base_id, table) = self.parse_config()?;
        let existing = Self::list_all_records(&client, &cfg, &base_id, &table).await?;

        let mut known_cols: BTreeSet<String> = BTreeSet::new();
        let mut seen_delivery_ids: BTreeSet<String> = BTreeSet::new();
        let mut seen_keys: BTreeSet<String> = BTreeSet::new();
        let mut open_history: BTreeMap<String, String> = BTreeMap::new();

        for rec in &existing {
            for k in rec.fields.keys() {
                if !k.starts_with("_goodfetch_") {
                    known_cols.insert(k.clone());
                }
            }
            if let Some(did) = rec.fields.get(COL_DELIVERY_ID).and_then(Value::as_str) {
                seen_delivery_ids.insert(did.to_owned());
            }
            if let Some(key) = rec.fields.get(COL_KEY).and_then(Value::as_str)
                && !key.is_empty()
            {
                seen_keys.insert(key.to_owned());
                let is_open = rec
                    .fields
                    .get(COL_VALID_TO)
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty);
                if is_open {
                    open_history.insert(key.to_owned(), rec.id.clone());
                }
            }
        }

        let mut rejected = Vec::new();
        let mut rows_to_write: Vec<Map<String, Value>> = Vec::new();
        let mut history_closures: Vec<(String, Map<String, Value>)> = Vec::new();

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
                WriteMode::InsertOnly => {
                    if let Some(ref k) = key_opt
                        && seen_keys.contains(k)
                    {
                        continue;
                    }
                    if let Some(k) = key_opt {
                        seen_keys.insert(k);
                    }
                    rows_to_write.push(row);
                }
                WriteMode::History => {
                    if let Some(ref k) = key_opt
                        && let Some(open_id) = open_history.remove(k)
                    {
                        let mut patch = Map::new();
                        patch.insert(
                            COL_VALID_TO.to_owned(),
                            Value::String(record.committed_at.clone()),
                        );
                        history_closures.push((open_id, patch));
                    }
                    rows_to_write.push(row);
                }
                WriteMode::Append | WriteMode::Upsert | WriteMode::Replace => {
                    rows_to_write.push(row);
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
            stage.rows.extend(rows_to_write);
        } else {
            match params.write_mode {
                WriteMode::Append => {
                    Self::upsert_chunks(
                        &client,
                        &cfg,
                        &base_id,
                        &table,
                        COL_DELIVERY_ID,
                        &rows_to_write,
                    )
                    .await?;
                }
                WriteMode::Upsert => {
                    Self::upsert_chunks(&client, &cfg, &base_id, &table, COL_KEY, &rows_to_write)
                        .await?;
                }
                WriteMode::InsertOnly => {
                    Self::create_chunks(&client, &cfg, &base_id, &table, &rows_to_write).await?;
                }
                WriteMode::History => {
                    if !history_closures.is_empty() {
                        Self::patch_by_id_chunks(
                            &client,
                            &cfg,
                            &base_id,
                            &table,
                            &history_closures,
                        )
                        .await?;
                    }
                    Self::create_chunks(&client, &cfg, &base_id, &table, &rows_to_write).await?;
                }
                WriteMode::Replace => unreachable!("handled above"),
            }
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
            let (cfg, client, base_id, table) = self.parse_config()?;
            let existing = Self::list_all_records(&client, &cfg, &base_id, &table).await?;
            let old_ids: Vec<String> = existing.into_iter().map(|r| r.id).collect();
            if !old_ids.is_empty() {
                Self::delete_ids(&client, &cfg, &base_id, &table, &old_ids).await?;
            }
            Self::create_chunks(&client, &cfg, &base_id, &table, &stage.rows).await?;
        }
        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }
}

impl SinkBackend for AirtableBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Airtable sink"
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

/// Converts a row map into Airtable's `fields` object (scalars kept native,
/// nested arrays/objects serialized to lossless JSON strings so Unicode
/// round-trips byte for byte).
fn to_airtable_fields(row: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in row {
        match v {
            Value::Null => {}
            Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                out.insert(k.clone(), v.clone());
            }
            Value::Array(_) | Value::Object(_) => {
                out.insert(k.clone(), Value::String(value_to_cell_string(v)));
            }
        }
    }
    out
}
