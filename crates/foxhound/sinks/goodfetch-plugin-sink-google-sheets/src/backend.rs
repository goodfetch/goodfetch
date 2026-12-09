//! Google Sheets API v4 backend (`goodfetch-plugin-sink-google-sheets`).
//!
//! Delivers Records as spreadsheet rows using `valueInputOption=RAW` (so
//! Unicode strings round-trip byte for byte without formula parsing),
//! engine-side lookup for deduplication and keyed write modes (`upsert`,
//! `insert_only`, `replace`, `history`), schema evolution, and ADR 0026's
//! 80% cell-limit warning + numbered tab spillover (`<target>_2`, ...).
//! Reports `GuaranteeClass::AtLeastOnce`.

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
    BASE_SYSTEM_COLUMNS, COL_DATASET, COL_DELIVERY_ID, COL_KEY, COL_RECORD_NUMBER, COL_RUN_EPOCH,
    COL_RUN_ID, COL_VALID_FROM, COL_VALID_TO, ContractOutcome, apply_schema_contract,
    build_row_map, encode_record_key, extract_user_fields, value_to_cell_string,
};
use http::StatusCode;
use http::header::AUTHORIZATION;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::error::classify_sheets_error;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-google-sheets";
/// Default sheet tab name when `sinks.<name>.target` is unset.
pub(crate) const DEFAULT_TARGET: &str = "records";
const DEFAULT_API_BASE: &str = "https://sheets.googleapis.com";
const DEFAULT_MAX_CELLS: usize = 10_000_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// First-party Google Sheets Sink process backend.
pub(crate) struct GoogleSheetsBackend {
    env: ProcessEnv,
    state: Mutex<SheetsRunState>,
}

#[derive(Default)]
struct SheetsRunState {
    replace_staged: Option<(String, u64)>,
    active_tab_index: usize,
    warned_80_tabs: BTreeSet<String>,
}

#[derive(Deserialize)]
struct SpreadsheetMeta {
    #[serde(default)]
    sheets: Vec<SheetItem>,
}

#[derive(Deserialize)]
struct SheetItem {
    properties: SheetProperties,
}

#[derive(Deserialize)]
struct SheetProperties {
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
struct ValueRange {
    #[serde(default)]
    values: Vec<Vec<Value>>,
}

struct ParsedSheet {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    delivery_ids: BTreeSet<String>,
    /// Map of `_goodfetch_key` -> 1-based sheet row index (latest occurrence).
    key_rows: BTreeMap<String, usize>,
    /// Map of `_goodfetch_key` -> 1-based sheet row index where `_goodfetch_valid_to` is empty.
    open_history_rows: BTreeMap<String, usize>,
}

impl GoogleSheetsBackend {
    /// Constructs a backend from startup [`ProcessEnv`].
    pub(crate) fn from_env(env: ProcessEnv) -> Self {
        Self {
            env,
            state: Mutex::new(SheetsRunState::default()),
        }
    }

    fn parse_config(
        &self,
    ) -> Result<(DestinationConfig, reqwest::Client, String, usize), HttpSinkError> {
        let cfg = DestinationConfig::parse(
            self.env.destination.expose_secret(),
            DEFAULT_API_BASE,
            DEFAULT_API_BASE,
        )?;
        let client = build_http_client(HTTP_TIMEOUT)?;
        let spreadsheet_id = cfg
            .param("spreadsheet_id")
            .or_else(|| cfg.param("host"))
            .or_else(|| cfg.param("path"))
            .or(self.env.database.as_deref())
            .ok_or_else(|| {
                HttpSinkError::config(
                    "Google Sheets destination requires `spreadsheet_id` (in JSON or URI)",
                )
            })?
            .to_owned();
        let max_cells = cfg
            .param("max_cells")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_CELLS);
        Ok((cfg, client, spreadsheet_id, max_cells))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "HTTP Retry-After IMF-fixdate parsing needs current wall time inside the sink process"
    )]
    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn tab_name(&self, index: usize) -> String {
        if index == 0 {
            self.env.target.clone()
        } else {
            format!("{}_{}", self.env.target, index + 1)
        }
    }

    fn staging_tab_name(&self) -> String {
        format!("{}__goodfetch_staging", self.env.target)
    }

    async fn get_sheet_titles(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
    ) -> Result<Vec<String>, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let url = format!(
            "{}?fields=spreadsheetId,sheets(properties(sheetId,title))",
            cfg.api_base
                .join_path(&format!("/v4/spreadsheets/{spreadsheet_id}"))
        );
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        let meta: SpreadsheetMeta = serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Google Sheets metadata response was not valid JSON: {err}"),
            )
        })?;
        Ok(meta
            .sheets
            .into_iter()
            .map(|s| s.properties.title)
            .collect())
    }

    async fn ensure_tab(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
        title: &str,
        existing_titles: &[String],
    ) -> Result<(), HttpSinkError> {
        if existing_titles.iter().any(|t| t == title) {
            return Ok(());
        }
        let secrets = cfg.secrets_for_redaction();
        let url = cfg
            .api_base
            .join_path(&format!("/v4/spreadsheets/{spreadsheet_id}:batchUpdate"));
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .json(&json!({
                "requests": [{
                    "addSheet": {
                        "properties": { "title": title }
                    }
                }]
            }))
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        Ok(())
    }

    async fn read_tab(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
        title: &str,
    ) -> Result<ParsedSheet, HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let range = format!("{title}!A1:ZZ");
        let encoded_range: String =
            url::form_urlencoded::byte_serialize(range.as_bytes()).collect();
        let url = format!(
            "{}?valueRenderOption=UNFORMATTED_VALUE",
            cfg.api_base.join_path(&format!(
                "/v4/spreadsheets/{spreadsheet_id}/values/{encoded_range}"
            ))
        );
        let resp = client
            .get(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if status == StatusCode::BAD_REQUEST && body.contains("Unable to parse range") {
            return Ok(ParsedSheet {
                headers: Vec::new(),
                rows: Vec::new(),
                delivery_ids: BTreeSet::new(),
                key_rows: BTreeMap::new(),
                open_history_rows: BTreeMap::new(),
            });
        }
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        let vr: ValueRange = serde_json::from_str(&body).map_err(|err| {
            HttpSinkError::new(
                SinkFailureKind::Unrecognized,
                format!("Google Sheets values response was not valid JSON: {err}"),
            )
        })?;
        Ok(parse_value_rows(vr.values))
    }

    async fn put_values(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
        range: &str,
        values: Vec<Vec<Value>>,
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let encoded_range: String =
            url::form_urlencoded::byte_serialize(range.as_bytes()).collect();
        let url = format!(
            "{}?valueInputOption=RAW",
            cfg.api_base.join_path(&format!(
                "/v4/spreadsheets/{spreadsheet_id}/values/{encoded_range}"
            ))
        );
        let resp = client
            .put(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .json(&json!({ "values": values }))
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        Ok(())
    }

    async fn append_values(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
        title: &str,
        values: Vec<Vec<Value>>,
    ) -> Result<(), HttpSinkError> {
        if values.is_empty() {
            return Ok(());
        }
        let secrets = cfg.secrets_for_redaction();
        let range = format!("{title}!A1");
        let encoded_range: String =
            url::form_urlencoded::byte_serialize(range.as_bytes()).collect();
        let url = format!(
            "{}?valueInputOption=RAW&insertDataOption=INSERT_ROWS",
            cfg.api_base.join_path(&format!(
                "/v4/spreadsheets/{spreadsheet_id}/values/{encoded_range}:append"
            ))
        );
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .json(&json!({ "values": values }))
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        Ok(())
    }

    async fn clear_tab(
        client: &reqwest::Client,
        cfg: &DestinationConfig,
        spreadsheet_id: &str,
        title: &str,
    ) -> Result<(), HttpSinkError> {
        let secrets = cfg.secrets_for_redaction();
        let range = format!("{title}!A1:ZZ");
        let encoded_range: String =
            url::form_urlencoded::byte_serialize(range.as_bytes()).collect();
        let url = cfg.api_base.join_path(&format!(
            "/v4/spreadsheets/{spreadsheet_id}/values/{encoded_range}:clear"
        ));
        let resp = client
            .post(&url)
            .header(AUTHORIZATION, cfg.token.authorization_header())
            .json(&json!({}))
            .send()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|err| HttpSinkError::from_reqwest("google_sheets", &err, &secrets))?;
        if !status.is_success() {
            return Err(HttpSinkError::from_http_response(
                "google_sheets",
                status,
                &headers,
                &body,
                Self::now(),
                &secrets,
                classify_sheets_error,
            ));
        }
        Ok(())
    }

    async fn probe_impl(
        &self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, HttpSinkError> {
        let (cfg, client, spreadsheet_id, _) = self.parse_config()?;
        let titles = Self::get_sheet_titles(&client, &cfg, &spreadsheet_id).await?;
        let primary = self.tab_name(0);
        Self::ensure_tab(&client, &cfg, &spreadsheet_id, &primary, &titles).await?;

        // Scan primary tab and any spilled numbered tabs (`<target>_2`, ...) for watermarks.
        let mut delivered: BTreeMap<String, u64> = BTreeMap::new();
        let mut scan_tabs = vec![primary];
        let spill_prefix = format!("{}_", self.env.target);
        let mut max_spill_index = 0usize;
        for title in &titles {
            if let Some(suffix) = title.strip_prefix(&spill_prefix)
                && let Ok(num) = suffix.parse::<usize>()
                && num >= 2
            {
                scan_tabs.push(title.clone());
                max_spill_index = max_spill_index.max(num - 1);
            }
        }
        {
            let mut st = self.state.lock().await;
            st.active_tab_index = max_spill_index;
        }
        for tab in scan_tabs {
            let parsed = Self::read_tab(&client, &cfg, &spreadsheet_id, &tab).await?;
            collect_watermarks(&parsed, &params.run_id, params.run_epoch, &mut delivered);
        }

        Ok(SinkPluginProbeResult {
            guarantee_class: GuaranteeClass::AtLeastOnce,
            delivered,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Google Sheets delivery coordinates schema evolution, lookup-based write modes, 80% cell-limit spill, and append/update batches in one transaction"
    )]
    async fn deliver_impl(
        &self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, HttpSinkError> {
        let (cfg, client, spreadsheet_id, max_cells) = self.parse_config()?;
        let mut titles = Self::get_sheet_titles(&client, &cfg, &spreadsheet_id).await?;

        let mut active_tab = if params.write_mode == WriteMode::Replace {
            let staging = self.staging_tab_name();
            Self::ensure_tab(&client, &cfg, &spreadsheet_id, &staging, &titles).await?;
            if !titles.iter().any(|t| t == &staging) {
                titles.push(staging.clone());
            }
            let mut st = self.state.lock().await;
            let key = (params.run_id.clone(), params.run_epoch);
            if st.replace_staged.as_ref() != Some(&key) {
                Self::clear_tab(&client, &cfg, &spreadsheet_id, &staging).await?;
                st.replace_staged = Some(key);
            }
            staging
        } else {
            let idx = self.state.lock().await.active_tab_index;
            let tab = self.tab_name(idx);
            Self::ensure_tab(&client, &cfg, &spreadsheet_id, &tab, &titles).await?;
            if !titles.iter().any(|t| t == &tab) {
                titles.push(tab.clone());
            }
            tab
        };

        let mut sheet = Self::read_tab(&client, &cfg, &spreadsheet_id, &active_tab).await?;
        let mut headers = sheet.headers.clone();
        let initial_headers_empty = headers.is_empty();
        let mut headers_changed = false;

        if headers.is_empty() {
            headers.extend(BASE_SYSTEM_COLUMNS.iter().map(|&s| s.to_owned()));
            if params.write_mode == WriteMode::History {
                headers.push(COL_VALID_FROM.to_owned());
                headers.push(COL_VALID_TO.to_owned());
            }
            headers_changed = true;
        } else if params.write_mode == WriteMode::History {
            for col in [COL_VALID_FROM, COL_VALID_TO] {
                if !headers.iter().any(|h| h == col) {
                    headers.push(col.to_owned());
                    headers_changed = true;
                }
            }
        }

        let mut known_user_cols: BTreeSet<String> = headers
            .iter()
            .filter(|h| !h.starts_with("_goodfetch_"))
            .cloned()
            .collect();

        let mut rejected = Vec::new();
        let mut pending_updates: Vec<(usize, serde_json::Map<String, Value>)> = Vec::new();
        let mut pending_appends: Vec<serde_json::Map<String, Value>> = Vec::new();

        for record in &params.records {
            if sheet.delivery_ids.contains(&record.delivery_id) {
                continue;
            }
            let raw_fields = extract_user_fields(&record.value, self.env.schema.flatten);
            let fields = match apply_schema_contract(self.env.schema, &known_user_cols, raw_fields)
            {
                ContractOutcome::Accept {
                    fields,
                    added_columns,
                } => {
                    for col in added_columns {
                        if !headers.iter().any(|h| h == &col) {
                            headers.push(col.clone());
                            headers_changed = true;
                        }
                        known_user_cols.insert(col);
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

            let row_map = build_row_map(params, record, &fields);
            let key_opt = encode_record_key(&params.dataset, record);
            match params.write_mode {
                WriteMode::Append | WriteMode::Replace => {
                    pending_appends.push(row_map);
                }
                WriteMode::InsertOnly => {
                    if let Some(ref k) = key_opt
                        && sheet.key_rows.contains_key(k)
                    {
                        continue;
                    }
                    if let Some(k) = key_opt {
                        sheet.key_rows.insert(k, usize::MAX);
                    }
                    pending_appends.push(row_map);
                }
                WriteMode::Upsert => {
                    if let Some(ref k) = key_opt
                        && let Some(&row_idx) = sheet.key_rows.get(k)
                    {
                        pending_updates.push((row_idx, row_map));
                    } else {
                        if let Some(k) = key_opt {
                            sheet.key_rows.insert(k, usize::MAX);
                        }
                        pending_appends.push(row_map);
                    }
                }
                WriteMode::History => {
                    if let Some(ref k) = key_opt
                        && let Some(&open_row_idx) = sheet.open_history_rows.get(k)
                        && let Some(mut closed) =
                            row_map_from_existing(&sheet.headers, &sheet.rows, open_row_idx)
                    {
                        closed.insert(
                            COL_VALID_TO.to_owned(),
                            Value::String(record.committed_at.clone()),
                        );
                        pending_updates.push((open_row_idx, closed));
                        sheet.open_history_rows.remove(k);
                    }
                    pending_appends.push(row_map);
                }
            }
            sheet.delivery_ids.insert(record.delivery_id.clone());
        }

        // Check 80% cell-limit warning & numbered tab spill (ADR 0026) for non-replace appends.
        let cols_count = headers.len().max(1);
        let current_rows = usize::from(!initial_headers_empty) + sheet.rows.len();
        let current_cells = current_rows.saturating_mul(cols_count);
        let projected_cells = (current_rows + pending_appends.len()).saturating_mul(cols_count);

        if projected_cells.saturating_mul(100) >= max_cells.saturating_mul(80) {
            let mut st = self.state.lock().await;
            if st.warned_80_tabs.insert(active_tab.clone()) {
                tracing::warn!(
                    tab = %active_tab,
                    projected_cells,
                    max_cells,
                    "Google Sheets tab reached 80% of its cell limit (ADR 0026)"
                );
            }
        }

        let mut spilled = false;
        if params.write_mode != WriteMode::Replace
            && !pending_appends.is_empty()
            && current_rows > 0
            && projected_cells > max_cells
        {
            let next_idx = {
                let mut st = self.state.lock().await;
                st.active_tab_index += 1;
                st.active_tab_index
            };
            let next_tab = self.tab_name(next_idx);
            tracing::warn!(
                from_tab = %active_tab,
                to_tab = %next_tab,
                projected_cells,
                max_cells,
                "Google Sheets cell limit exceeded; spilling into numbered tab (ADR 0026)"
            );
            Self::ensure_tab(&client, &cfg, &spreadsheet_id, &next_tab, &titles).await?;
            active_tab = next_tab;
            headers_changed = true;
            spilled = true;
        }

        if !spilled && headers_changed {
            let header_row: Vec<Value> = headers.iter().cloned().map(Value::String).collect();
            Self::put_values(
                &client,
                &cfg,
                &spreadsheet_id,
                &format!("{active_tab}!A1:ZZ1"),
                vec![header_row],
            )
            .await?;
        }

        for (row_idx, row_map) in pending_updates {
            let row_vals = serialize_row(&headers, &row_map);
            Self::put_values(
                &client,
                &cfg,
                &spreadsheet_id,
                &format!("{active_tab}!A{row_idx}:ZZ{row_idx}"),
                vec![row_vals],
            )
            .await?;
        }

        if spilled {
            let header_row: Vec<Value> = headers.iter().cloned().map(Value::String).collect();
            Self::put_values(
                &client,
                &cfg,
                &spreadsheet_id,
                &format!("{active_tab}!A1:ZZ1"),
                vec![header_row],
            )
            .await?;
        }

        if !pending_appends.is_empty() {
            let append_rows: Vec<Vec<Value>> = pending_appends
                .iter()
                .map(|m| serialize_row(&headers, m))
                .collect();
            Self::append_values(&client, &cfg, &spreadsheet_id, &active_tab, append_rows).await?;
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
        let should_swap = {
            let st = self.state.lock().await;
            st.replace_staged.as_ref() == Some(&(params.run_id.clone(), params.run_epoch))
        };
        if should_swap {
            let (cfg, client, spreadsheet_id, _) = self.parse_config()?;
            let staging = self.staging_tab_name();
            let target = self.tab_name(0);
            let staged = Self::read_tab(&client, &cfg, &spreadsheet_id, &staging).await?;
            Self::clear_tab(&client, &cfg, &spreadsheet_id, &target).await?;
            if !staged.headers.is_empty() {
                let mut all_rows: Vec<Vec<Value>> = Vec::with_capacity(1 + staged.rows.len());
                all_rows.push(staged.headers.into_iter().map(Value::String).collect());
                for row in staged.rows {
                    all_rows.push(row.into_iter().map(Value::String).collect());
                }
                Self::put_values(
                    &client,
                    &cfg,
                    &spreadsheet_id,
                    &format!("{target}!A1"),
                    all_rows,
                )
                .await?;
            }
            Self::clear_tab(&client, &cfg, &spreadsheet_id, &staging).await?;
            self.state.lock().await.replace_staged = None;
        }
        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }
}

impl SinkBackend for GoogleSheetsBackend {
    fn plugin_name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn label(&self) -> &'static str {
        "Google Sheets sink"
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

fn parse_value_rows(values: Vec<Vec<Value>>) -> ParsedSheet {
    let mut iter = values.into_iter();
    let headers: Vec<String> = iter
        .next()
        .unwrap_or_default()
        .into_iter()
        .map(|v| value_to_cell_string(&v))
        .collect();
    let idx_of = |name: &str| headers.iter().position(|h| h == name);
    let delivery_idx = idx_of(COL_DELIVERY_ID);
    let key_idx = idx_of(COL_KEY);
    let valid_to_idx = idx_of(COL_VALID_TO);

    let mut rows = Vec::new();
    let mut delivery_ids = BTreeSet::new();
    let mut key_rows = BTreeMap::new();
    let mut open_history_rows = BTreeMap::new();

    for (offset, raw_row) in iter.enumerate() {
        let sheet_row_num = offset + 2; // 1-based; row 1 is header
        let row: Vec<String> = raw_row.iter().map(value_to_cell_string).collect();
        if let Some(di) = delivery_idx
            && let Some(id) = row.get(di)
            && !id.is_empty()
        {
            delivery_ids.insert(id.clone());
        }
        if let Some(ki) = key_idx
            && let Some(k) = row.get(ki)
            && !k.is_empty()
        {
            key_rows.insert(k.clone(), sheet_row_num);
            let is_open = valid_to_idx
                .and_then(|vi| row.get(vi))
                .is_none_or(String::is_empty);
            if is_open {
                open_history_rows.insert(k.clone(), sheet_row_num);
            }
        }
        rows.push(row);
    }

    ParsedSheet {
        headers,
        rows,
        delivery_ids,
        key_rows,
        open_history_rows,
    }
}

fn collect_watermarks(
    parsed: &ParsedSheet,
    run_id: &str,
    run_epoch: u64,
    delivered: &mut BTreeMap<String, u64>,
) {
    let idx_of = |name: &str| parsed.headers.iter().position(|h| h == name);
    let (Some(ds_i), Some(num_i), Some(rid_i), Some(ep_i)) = (
        idx_of(COL_DATASET),
        idx_of(COL_RECORD_NUMBER),
        idx_of(COL_RUN_ID),
        idx_of(COL_RUN_EPOCH),
    ) else {
        return;
    };
    for row in &parsed.rows {
        let row_rid = row.get(rid_i).map_or("", String::as_str);
        let row_ep = row
            .get(ep_i)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if row_rid != run_id || row_ep != run_epoch {
            continue;
        }
        if let (Some(ds), Some(num)) = (
            row.get(ds_i).filter(|s| !s.is_empty()),
            row.get(num_i).and_then(|s| s.parse::<u64>().ok()),
        ) {
            delivered
                .entry(ds.clone())
                .and_modify(|max| *max = (*max).max(num))
                .or_insert(num);
        }
    }
}

fn row_map_from_existing(
    headers: &[String],
    rows: &[Vec<String>],
    sheet_row_num: usize,
) -> Option<serde_json::Map<String, Value>> {
    let row = rows.get(sheet_row_num.checked_sub(2)?)?;
    let mut map = serde_json::Map::new();
    for (idx, col) in headers.iter().enumerate() {
        let cell = row.get(idx).cloned().unwrap_or_default();
        map.insert(col.clone(), Value::String(cell));
    }
    Some(map)
}

fn serialize_row(headers: &[String], row: &serde_json::Map<String, Value>) -> Vec<Value> {
    headers
        .iter()
        .map(|h| {
            row.get(h).map_or_else(
                || Value::String(String::new()),
                |v| Value::String(value_to_cell_string(v)),
            )
        })
        .collect()
}
