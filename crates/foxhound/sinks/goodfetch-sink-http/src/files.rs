//! Shared Files-mode Export part buffering, deterministic part key formatting,
//! and epoch-fencing coordination for file-holding Sink processes
//! (`google_drive`, `dropbox`, `onedrive`, `box`; ADR 0026; issue 1187).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_dataset::{ExportOptions, PartColumns, PartRecord};
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult, SinkPluginRecord,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::config::FilesEnvConfig;
use crate::error::{HttpSinkError, SinkFailureKind};

/// Boxed async result returned by [`RemoteFileStore`] operations.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, HttpSinkError>> + Send + 'a>>;

/// Fence record stored inside `_goodfetch_deliveries/<run_id>.json` for
/// conditional-write epoch fencing (Dropbox, OneDrive, Box; ADR 0026).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceDocument {
    /// Run identifier.
    pub run_id: String,
    /// Highest active run epoch.
    pub run_epoch: u64,
    /// Monotonic fence write counter so every conditional write proves current
    /// ownership before publishing a part.
    pub seq: u64,
}

/// Outcome of probing a [`RemoteFileStore`]'s fencing and existing parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteProbeOutcome {
    /// Guarantee class proven by this probe (`Fenced` when conditional writes
    /// succeeded on the fence object; `Keyed` otherwise).
    pub class: GuaranteeClass,
    /// Relative part keys already present for this Run.
    pub part_keys: Vec<String>,
    /// Opaque conditional-write version token (ETag or Dropbox `rev`), if
    /// fenced.
    pub fence_token: Option<String>,
    /// Fence sequence number if fenced.
    pub fence_seq: u64,
    /// If a higher epoch already owns this Run, that superseding epoch.
    pub superseded_by: Option<u64>,
}

/// Outcome of writing one complete Export part to a [`RemoteFileStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemotePutOutcome {
    /// The part is durable at its final key; carries updated fence token when
    /// fenced.
    Written {
        /// Updated conditional-write fence token, if applicable.
        next_fence_token: Option<String>,
        /// Updated fence sequence number, if applicable.
        next_fence_seq: u64,
    },
    /// A newer copy of the Run superseded this copy; the part was not written.
    Superseded {
        /// Superseding run epoch.
        run_epoch: u64,
    },
}

/// Provider-specific remote file store primitives implemented by `google_drive`,
/// `dropbox`, `onedrive`, and `box`.
pub trait RemoteFileStore: Send + Sync + 'static {
    /// Probes the destination folder, tests conditional fencing (when the
    /// service supports it), and lists existing part keys under `run_prefix`.
    fn probe_run<'a>(
        &'a self,
        run_id: &'a str,
        run_epoch: u64,
        run_prefix: &'a str,
    ) -> StoreFuture<'a, RemoteProbeOutcome>;

    /// Uploads one complete Export part at `key`, checking the epoch fence
    /// first when `fence_token` is present.
    fn put_part<'a>(
        &'a self,
        key: &'a str,
        bytes: Vec<u8>,
        run_id: &'a str,
        run_epoch: u64,
        fence_token: Option<&'a str>,
        fence_seq: u64,
    ) -> StoreFuture<'a, RemotePutOutcome>;
}

/// File extension for a `(format, compression)` Export part, identical to
/// `goodfetch-sink::files::part_extension`.
#[must_use]
pub fn part_extension(format: ExportFormat, compression: ExportCompression) -> String {
    let base = match format {
        ExportFormat::Json => "json",
        ExportFormat::Jsonl => "jsonl",
        ExportFormat::Csv => "csv",
        ExportFormat::Xlsx => "xlsx",
        ExportFormat::HtmlTable => "html",
        ExportFormat::Markdown => "md",
        ExportFormat::Xml => "xml",
        ExportFormat::Parquet => "parquet",
        ExportFormat::Avro => "avro",
        ExportFormat::ArrowIpc => "arrow",
        ExportFormat::Rss => "rss.xml",
        ExportFormat::Atom => "atom.xml",
    };
    match compression {
        ExportCompression::None => base.to_owned(),
        ExportCompression::Gzip => format!("{base}.gz"),
        ExportCompression::Zstd => format!("{base}.zst"),
    }
}

/// Formats a deterministic Files-mode part key matching
/// `goodfetch-sink::files::format_part_key`.
#[expect(
    clippy::too_many_arguments,
    reason = "part key combines prefix, run identity, dataset, ordinal, delivery range and Export format"
)]
#[must_use]
pub fn format_part_key(
    prefix: &str,
    run_id: &str,
    sink_name: &str,
    dataset: &str,
    run_epoch: u64,
    part_number: u64,
    first_delivery_id: &str,
    from: u64,
    through: u64,
    format: ExportFormat,
    compression: ExportCompression,
) -> String {
    let delivery_safe = first_delivery_id.replace('/', "_");
    let ext = part_extension(format, compression);
    let rel = format!(
        "{run_id}/{sink_name}/{dataset}/epoch-{run_epoch}/part-{part_number:05}-{delivery_safe}-r{from:010}-{through:010}.{ext}"
    );
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        rel
    } else {
        format!("{trimmed}/{rel}")
    }
}

/// Parsed metadata from a part key produced by [`format_part_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPartKey {
    /// Dataset name.
    pub dataset: String,
    /// Run epoch.
    pub run_epoch: u64,
    /// 1-based part ordinal.
    pub part_number: u64,
    /// Last Record number included in this part.
    pub through: u64,
}

/// Parses a part key produced by [`format_part_key`].
#[must_use]
pub fn parse_part_key(
    prefix: &str,
    run_id: &str,
    sink_name: &str,
    key: &str,
) -> Option<ParsedPartKey> {
    let trimmed = key.trim_start_matches('/');
    let pref = prefix.trim_matches('/');
    let base = if pref.is_empty() {
        format!("{run_id}/{sink_name}/")
    } else {
        format!("{pref}/{run_id}/{sink_name}/")
    };
    let rest = trimmed.strip_prefix(&base)?;
    let mut segments = rest.split('/');
    let dataset = segments.next()?.to_owned();
    let epoch_seg = segments.next()?;
    let run_epoch: u64 = epoch_seg.strip_prefix("epoch-")?.parse().ok()?;
    let filename = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let stem = filename.split('.').next()?;
    let after_part = stem.strip_prefix("part-")?;
    let (part_str, tail) = after_part.split_once('-')?;
    let part_number: u64 = part_str.parse().ok()?;
    let range = tail.rsplit_once("-r")?.1;
    let (_from_str, through_str) = range.split_once('-')?;
    let through: u64 = through_str.parse().ok()?;
    Some(ParsedPartKey {
        dataset,
        run_epoch,
        part_number,
        through,
    })
}

/// Returns the deterministic fence-file relative key for `run_id` under `prefix`.
#[must_use]
pub fn fence_object_key(prefix: &str, run_id: &str) -> String {
    let safe_run = run_id.replace('/', "_");
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        format!("_goodfetch_deliveries/{safe_run}.json")
    } else {
        format!("{trimmed}/_goodfetch_deliveries/{safe_run}.json")
    }
}

struct PartBuffer {
    records: Vec<SinkPluginRecord>,
    opened_at: Option<Instant>,
    estimated_bytes: usize,
    next_part: u64,
    columns: PartColumns,
}

impl PartBuffer {
    fn new(format: ExportFormat, export_options: &ExportOptions) -> Self {
        Self {
            records: Vec::new(),
            opened_at: None,
            estimated_bytes: 0,
            next_part: 1,
            columns: PartColumns::new(format, export_options),
        }
    }

    fn is_expired(&self, now: Instant, max_age: Duration) -> bool {
        self.opened_at
            .is_some_and(|opened| now.saturating_duration_since(opened) >= max_age)
    }
}

struct RunState {
    run_id: String,
    run_epoch: u64,
    fence_token: Option<String>,
    fence_seq: u64,
    superseded_by: Option<u64>,
    buffers: BTreeMap<String, PartBuffer>,
}

/// Stateful Files-mode coordinator wrapping any [`RemoteFileStore`].
pub struct FilesBackend<S: RemoteFileStore> {
    store: Arc<S>,
    prefix: String,
    sink_name: String,
    config: FilesEnvConfig,
    export_options: ExportOptions,
    state: Mutex<Option<RunState>>,
}

impl<S: RemoteFileStore> FilesBackend<S> {
    /// Creates a new Files-mode coordinator for `store`.
    #[must_use]
    pub fn new(
        store: S,
        prefix: impl Into<String>,
        sink_name: impl Into<String>,
        config: FilesEnvConfig,
    ) -> Self {
        Self {
            store: Arc::new(store),
            prefix: prefix.into().trim_matches('/').to_owned(),
            sink_name: sink_name.into(),
            config,
            export_options: ExportOptions::of("records"),
            state: Mutex::new(None),
        }
    }

    fn run_prefix(&self, run_id: &str) -> String {
        if self.prefix.is_empty() {
            format!("{run_id}/{}", self.sink_name)
        } else {
            format!("{}/{run_id}/{}", self.prefix, self.sink_name)
        }
    }

    /// Handles `sink.probe`: probes remote fencing, clears any unflushed
    /// in-memory buffers, and computes per-Dataset watermarks and next part
    /// ordinals from already-published parts.
    ///
    /// # Errors
    ///
    /// Propagates remote store errors translated via ADR 0127.
    pub async fn handle_probe(
        &self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, HttpSinkError> {
        let run_prefix = self.run_prefix(&params.run_id);
        let outcome = self
            .store
            .probe_run(&params.run_id, params.run_epoch, &run_prefix)
            .await?;

        let mut delivered: BTreeMap<String, u64> = BTreeMap::new();
        let mut next_parts: BTreeMap<String, u64> = BTreeMap::new();
        for key in outcome.part_keys {
            if let Some(parsed) =
                parse_part_key(&self.prefix, &params.run_id, &self.sink_name, &key)
                && parsed.run_epoch == params.run_epoch
            {
                delivered
                    .entry(parsed.dataset.clone())
                    .and_modify(|max| *max = (*max).max(parsed.through))
                    .or_insert(parsed.through);
                next_parts
                    .entry(parsed.dataset)
                    .and_modify(|next| *next = (*next).max(parsed.part_number + 1))
                    .or_insert(parsed.part_number + 1);
            }
        }

        let mut buffers = BTreeMap::new();
        for (dataset, next_part) in next_parts {
            let mut buf = PartBuffer::new(self.config.format, &self.export_options);
            buf.next_part = next_part;
            buffers.insert(dataset, buf);
        }

        let mut guard = self.state.lock().await;
        *guard = Some(RunState {
            run_id: params.run_id.clone(),
            run_epoch: params.run_epoch,
            fence_token: outcome.fence_token,
            fence_seq: outcome.fence_seq,
            superseded_by: outcome.superseded_by,
            buffers,
        });

        Ok(SinkPluginProbeResult {
            guarantee_class: outcome.class,
            delivered,
        })
    }

    /// Handles `sink.deliver`: buffers incoming Records per Dataset and uploads
    /// complete Export parts whenever `max_records`, `max_bytes`, or `max_age`
    /// is reached.
    ///
    /// # Errors
    ///
    /// Propagates encoding or remote store errors translated via ADR 0127.
    pub async fn handle_deliver(
        &self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, HttpSinkError> {
        let mut guard = self.state.lock().await;
        if guard
            .as_ref()
            .is_none_or(|st| st.run_id != params.run_id || st.run_epoch != params.run_epoch)
        {
            drop(guard);
            let probe_params = SinkPluginProbeParams {
                run_id: params.run_id.clone(),
                run_epoch: params.run_epoch,
                write_mode: params.write_mode,
                key: params.key.clone(),
                handler: None,
            };
            let _ = self.handle_probe(&probe_params).await?;
            guard = self.state.lock().await;
        }
        let st = guard
            .as_mut()
            .expect("invariant: RunState initialized by probe above");
        if let Some(superseded) = st.superseded_by {
            return Ok(SinkPluginDeliverResult {
                delivered: false,
                superseded_run_epoch: Some(superseded),
                rejected: Vec::new(),
            });
        }

        let now = Instant::now();
        let format = self.config.format;
        st.buffers
            .entry(params.dataset.clone())
            .or_insert_with(|| PartBuffer::new(format, &self.export_options));

        if st.buffers[&params.dataset].is_expired(now, self.config.max_age())
            && let Some(superseded) = self.flush_dataset_locked(st, &params.dataset).await?
        {
            return Ok(SinkPluginDeliverResult {
                delivered: false,
                superseded_run_epoch: Some(superseded),
                rejected: Vec::new(),
            });
        }

        for record in &params.records {
            let approx = estimate_record_bytes(record);
            let would_exceed = {
                let buf = &st.buffers[&params.dataset];
                !buf.records.is_empty() && buf.estimated_bytes + approx > self.config.max_bytes
            };
            if would_exceed
                && let Some(superseded) = self.flush_dataset_locked(st, &params.dataset).await?
            {
                return Ok(SinkPluginDeliverResult {
                    delivered: false,
                    superseded_run_epoch: Some(superseded),
                    rejected: Vec::new(),
                });
            }

            let should_roll = {
                let buf = st
                    .buffers
                    .get_mut(&params.dataset)
                    .expect("invariant: buffer inserted above");
                if buf
                    .records
                    .last()
                    .is_some_and(|last| record.number <= last.number)
                {
                    continue;
                }
                if buf.opened_at.is_none() {
                    buf.opened_at = Some(now);
                }
                buf.records.push(record.clone());
                buf.estimated_bytes += approx;
                buf.records.len() >= self.config.max_records
                    || buf.estimated_bytes >= self.config.max_bytes
            };

            if should_roll
                && let Some(superseded) = self.flush_dataset_locked(st, &params.dataset).await?
            {
                return Ok(SinkPluginDeliverResult {
                    delivered: false,
                    superseded_run_epoch: Some(superseded),
                    rejected: Vec::new(),
                });
            }
        }

        Ok(SinkPluginDeliverResult {
            delivered: true,
            superseded_run_epoch: None,
            rejected: Vec::new(),
        })
    }

    /// Handles `sink.finish`: flushes every non-empty Dataset buffer as a final
    /// Export part.
    ///
    /// # Errors
    ///
    /// Propagates encoding or remote store errors translated via ADR 0127.
    pub async fn handle_finish(
        &self,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, HttpSinkError> {
        let mut guard = self.state.lock().await;
        let Some(st) = guard.as_mut() else {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        };
        if st.run_id != params.run_id || st.run_epoch != params.run_epoch {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        }
        if let Some(superseded) = st.superseded_by {
            return Ok(SinkPluginFinishResult {
                delivered: false,
                superseded_run_epoch: Some(superseded),
            });
        }

        let datasets: Vec<String> = st.buffers.keys().cloned().collect();
        for dataset in datasets {
            if let Some(superseded) = self.flush_dataset_locked(st, &dataset).await? {
                return Ok(SinkPluginFinishResult {
                    delivered: false,
                    superseded_run_epoch: Some(superseded),
                });
            }
        }
        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }

    async fn flush_dataset_locked(
        &self,
        st: &mut RunState,
        dataset: &str,
    ) -> Result<Option<u64>, HttpSinkError> {
        let Some(buf) = st.buffers.get_mut(dataset) else {
            return Ok(None);
        };
        if buf.records.is_empty() {
            return Ok(None);
        }
        let serialized: Vec<String> = buf
            .records
            .iter()
            .map(|r| serde_json::to_string(&r.value).unwrap_or_else(|_| "null".to_owned()))
            .collect();
        let part_records: Vec<PartRecord<'_>> = buf
            .records
            .iter()
            .zip(serialized.iter())
            .map(|(r, value)| PartRecord {
                number: r.number,
                value: value.as_str(),
                committed_at: &r.committed_at,
            })
            .collect();
        buf.columns.see(&part_records);
        let bytes = buf
            .columns
            .encode(
                dataset,
                self.config.format,
                &self.export_options,
                self.config.compression,
                &part_records,
            )
            .map_err(|err| {
                HttpSinkError::new(
                    SinkFailureKind::Permanent,
                    format!("Export part encoding failed: {err}"),
                )
            })?;
        let first = &buf.records[0];
        let last = buf.records.last().expect("invariant: buffer is non-empty");
        let key = format_part_key(
            &self.prefix,
            &st.run_id,
            &self.sink_name,
            dataset,
            st.run_epoch,
            buf.next_part,
            &first.delivery_id,
            first.number,
            last.number,
            self.config.format,
            self.config.compression,
        );

        let outcome = self
            .store
            .put_part(
                &key,
                bytes,
                &st.run_id,
                st.run_epoch,
                st.fence_token.as_deref(),
                st.fence_seq,
            )
            .await?;

        match outcome {
            RemotePutOutcome::Written {
                next_fence_token,
                next_fence_seq,
            } => {
                st.fence_token = next_fence_token;
                st.fence_seq = next_fence_seq;
                let buf = st
                    .buffers
                    .get_mut(dataset)
                    .expect("invariant: buffer exists");
                buf.records.clear();
                buf.opened_at = None;
                buf.estimated_bytes = 0;
                buf.next_part += 1;
                Ok(None)
            }
            RemotePutOutcome::Superseded { run_epoch } => {
                st.superseded_by = Some(run_epoch);
                Ok(Some(run_epoch))
            }
        }
    }
}

fn estimate_record_bytes(record: &SinkPluginRecord) -> usize {
    serde_json::to_vec(&record.value).map_or(0, |v| v.len() + 1)
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};

    use super::{ParsedPartKey, format_part_key, parse_part_key};

    #[test]
    fn part_key_formats_and_parses_identically_to_goodfetch_sink() {
        let key = format_part_key(
            "exports/sub",
            "run-42",
            "gdrive",
            "products",
            2,
            7,
            "run-42/gdrive/products/10",
            10,
            25,
            ExportFormat::Jsonl,
            ExportCompression::Zstd,
        );
        assert_eq!(
            key,
            "exports/sub/run-42/gdrive/products/epoch-2/part-00007-run-42_gdrive_products_10-r0000000010-0000000025.jsonl.zst"
        );
        let parsed = parse_part_key("exports/sub", "run-42", "gdrive", &key).unwrap();
        assert_eq!(
            parsed,
            ParsedPartKey {
                dataset: "products".to_owned(),
                run_epoch: 2,
                part_number: 7,
                through: 25,
            }
        );
    }
}
