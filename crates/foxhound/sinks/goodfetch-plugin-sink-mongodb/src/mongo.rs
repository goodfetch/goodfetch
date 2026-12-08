//! MongoDB delivery backend for `goodfetch-plugin-sink-mongodb` (ADRs 0008,
//! 0026, 0067 and 0127; issue 1176).
//!
//! - Dynamic topology probe: inspects `hello` (`setName` / `msg: "isdbgrid"`)
//!   to report [`GuaranteeClass::Fenced`] on replica sets / sharded clusters
//!   (multi-document ACID transactions across `_goodfetch_deliveries` and target
//!   writes) and [`GuaranteeClass::RecordFenced`] on standalone `mongod`
//!   (epoch fence document in `_goodfetch_deliveries` plus record-level epoch
//!   guards preventing stale epochs from overwriting newer records).
//! - Supports all five write modes (`append`, `upsert`, `insert_only`,
//!   `replace` with staging collection + atomic `$out` swap on `sink.finish`,
//!   and `history` with `_goodfetch_valid_from` / `_goodfetch_valid_to`).
//! - Preserves Unicode values byte-for-byte through native BSON UTF-8 strings.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_protocol::foxhound::sink::{
    GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
    SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult, SinkPluginRecord,
    SinkPluginRejectedRecord, WriteMode,
};
use mongodb::bson::{Bson, Document, doc};
use mongodb::options::{ClientOptions, IndexOptions, ReplaceOptions, UpdateOptions};
use mongodb::{Client, ClientSession, Collection, Database, IndexModel};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use crate::error::{MongoSinkError, SinkFailureKind};

/// Default collection name when `GOODFETCH_SINK_TARGET` is unset.
pub(crate) const DEFAULT_TARGET: &str = "records";
/// Default database name when neither URI path nor `GOODFETCH_SINK_DATABASE` sets one.
const DEFAULT_DATABASE: &str = "goodfetch";
/// Delivery fence and watermark collection (ADR 0026).
const DELIVERIES_COLLECTION: &str = "_goodfetch_deliveries";
/// Prompt server-selection timeout so unreachable hosts surface cleanly inside `timeout.sink_write`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`MongoBackend`], holding the connection URI in a
/// zeroized [`SecretString`].
pub(crate) struct MongoConfig {
    /// MongoDB connection URI (`mongodb://...` or `mongodb+srv://...`).
    pub(crate) uri: SecretString,
    /// Optional explicit database name overriding the URI's default database.
    pub(crate) database: Option<String>,
    /// Target collection name.
    pub(crate) target: String,
}

impl fmt::Debug for MongoConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MongoConfig")
            .field("uri", &"<redacted>")
            .field("database", &self.database)
            .field("target", &self.target)
            .finish()
    }
}

struct Connected {
    client: Client,
    database: Database,
    guarantee_class: GuaranteeClass,
    ensured_modes: Vec<WriteMode>,
}

/// Stateful MongoDB Sink backend serving `sink.probe`, `sink.deliver`, and
/// `sink.finish`.
pub(crate) struct MongoBackend {
    config: MongoConfig,
    connected: Option<Connected>,
}

impl fmt::Debug for MongoBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MongoBackend")
            .field("config", &self.config)
            .field("connected", &self.connected.is_some())
            .finish()
    }
}

impl MongoBackend {
    /// Creates a lazily connected [`MongoBackend`].
    #[must_use]
    pub(crate) const fn new(config: MongoConfig) -> Self {
        Self {
            config,
            connected: None,
        }
    }

    /// Probes the MongoDB server, dynamically determining its [`GuaranteeClass`]
    /// and reading per-Dataset watermarks for `(target, run_id, run_epoch)`.
    pub(crate) async fn probe(
        &mut self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, MongoSinkError> {
        self.ensure_connected().await?;
        let conn = self
            .connected
            .as_ref()
            .expect("invariant: ensure_connected populates connected");
        let guarantee_class = conn.guarantee_class;
        self.ensure_indexes(params.write_mode).await?;

        let delivered = if params.run_id.is_empty() {
            BTreeMap::new()
        } else {
            self.read_watermarks(&params.run_id, params.run_epoch)
                .await?
        };

        Ok(SinkPluginProbeResult {
            guarantee_class,
            delivered,
        })
    }

    /// Delivers a commit-ordered batch of Records in `params.write_mode`,
    /// enforcing run-epoch fencing and delivery-ID idempotency.
    pub(crate) async fn deliver(
        &mut self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        self.ensure_connected().await?;
        self.ensure_indexes(params.write_mode).await?;

        if params.records.is_empty() {
            return Ok(SinkPluginDeliverResult {
                delivered: true,
                superseded_run_epoch: None,
                rejected: Vec::new(),
            });
        }

        // Validate keys before writing anything so keyed modes route keyless
        // Records straight to dead letters without partial writes.
        let mut rejected = Vec::new();
        let mut prepared = Vec::with_capacity(params.records.len());
        for record in &params.records {
            match prepare_record(record, params) {
                Ok(item) => prepared.push(item),
                Err(reason) => rejected.push(SinkPluginRejectedRecord {
                    delivery_id: record.delivery_id.clone(),
                    number: record.number,
                    reason,
                }),
            }
        }
        if !rejected.is_empty() {
            return Ok(SinkPluginDeliverResult {
                delivered: false,
                superseded_run_epoch: None,
                rejected,
            });
        }

        let is_fenced = self
            .connected
            .as_ref()
            .expect("invariant: connected")
            .guarantee_class
            == GuaranteeClass::Fenced;

        if is_fenced {
            self.deliver_fenced_transaction(params, &prepared).await
        } else {
            self.deliver_record_fenced(params, &prepared).await
        }
    }

    /// Finalises delivery at the end of a finished Run: for `replace` mode,
    /// atomically swaps the staged Run's documents into the target collection
    /// once per `(target, run_id, run_epoch)`.
    pub(crate) async fn finish(
        &mut self,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, MongoSinkError> {
        self.ensure_connected().await?;
        let conn = self.connected.as_ref().expect("invariant: connected");
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);

        let fence = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
            .await
            .map_err(|err| self.map_err(&err))?;

        let Some(fence_doc) = fence else {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        };

        let stored_epoch = read_u64_field(&fence_doc, "run_epoch").unwrap_or(0);
        if stored_epoch > params.run_epoch {
            return Ok(SinkPluginFinishResult {
                delivered: false,
                superseded_run_epoch: Some(stored_epoch),
            });
        }
        let swapped_epoch = read_u64_field(&fence_doc, "swapped_epoch").unwrap_or(0);
        if swapped_epoch >= params.run_epoch {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        }

        let mode_str = fence_doc
            .get_str("write_mode")
            .unwrap_or("append")
            .to_owned();
        if mode_str != "replace" {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        }

        let staging_name = staging_collection_name(&self.config.target);
        let staging: Collection<Document> = conn.database.collection(&staging_name);
        let run_epoch_i64 = i64_epoch(params.run_epoch)?;
        let staged_count = staging
            .count_documents(doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": run_epoch_i64,
            })
            .await
            .map_err(|err| self.map_err(&err))?;

        if staged_count == 0 {
            let target_col: Collection<Document> = conn.database.collection(&self.config.target);
            target_col
                .delete_many(doc! {})
                .await
                .map_err(|err| self.map_err(&err))?;
        } else {
            // `$out` writes into a temporary collection and atomically renames it
            // over `target` inside the same database without requiring `admin`
            // database privileges (works on both standalone and replica sets).
            let pipeline = vec![
                doc! {
                    "$match": {
                        "_goodfetch_run_id": &params.run_id,
                        "_goodfetch_run_epoch": run_epoch_i64,
                    }
                },
                doc! { "$out": &self.config.target },
            ];
            let mut cursor = staging
                .aggregate(pipeline)
                .await
                .map_err(|err| self.map_err(&err))?;
            while cursor
                .try_next()
                .await
                .map_err(|err| self.map_err(&err))?
                .is_some()
            {}
        }

        deliveries
            .update_one(
                doc! {
                    "target": &self.config.target,
                    "run_id": &params.run_id,
                    "run_epoch": { "$lte": run_epoch_i64 },
                },
                doc! { "$set": { "swapped_epoch": run_epoch_i64 } },
            )
            .await
            .map_err(|err| self.map_err(&err))?;

        let _ = staging
            .delete_many(doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
            })
            .await;

        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }

    async fn ensure_connected(&mut self) -> Result<(), MongoSinkError> {
        if self.connected.is_some() {
            return Ok(());
        }
        let uri_str = self.config.uri.expose_secret().trim();
        if uri_str.is_empty() {
            return Err(MongoSinkError::config(
                "MongoDB Sink destination URI must not be empty",
            ));
        }
        if self.config.target.trim().is_empty() {
            return Err(MongoSinkError::config(
                "MongoDB Sink target collection must not be empty",
            ));
        }

        let mut options = ClientOptions::parse(uri_str)
            .await
            .map_err(|err| self.map_err(&err))?;
        options.connect_timeout = Some(CONNECT_TIMEOUT);
        options.server_selection_timeout = Some(CONNECT_TIMEOUT);

        let db_name = self
            .config
            .database
            .clone()
            .or_else(|| options.default_database.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_DATABASE.to_owned());

        let client = Client::with_options(options).map_err(|err| self.map_err(&err))?;
        let database = client.database(&db_name);

        // Dynamic topology probe (ADR 0026): inspect `hello` to prove replica-set
        // multi-document transaction capability vs standalone record-level fencing.
        let hello_doc = database
            .run_command(doc! { "hello": 1 })
            .await
            .map_err(|err| self.map_err(&err))?;
        let guarantee_class = classify_topology(&hello_doc);

        self.connected = Some(Connected {
            client,
            database,
            guarantee_class,
            ensured_modes: Vec::new(),
        });
        Ok(())
    }

    async fn ensure_indexes(&mut self, mode: WriteMode) -> Result<(), MongoSinkError> {
        if self
            .connected
            .as_ref()
            .is_some_and(|conn| conn.ensured_modes.contains(&mode))
        {
            return Ok(());
        }
        let conn = self.connected.as_ref().expect("invariant: connected");
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        deliveries
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "target": 1, "run_id": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await
            .map_err(|err| self.map_err(&err))?;

        let write_col_name = self.write_collection_name(mode);
        let write_col: Collection<Document> = conn.database.collection(&write_col_name);
        write_col
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "_goodfetch_delivery_id": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await
            .map_err(|err| self.map_err(&err))?;

        match mode {
            WriteMode::Upsert | WriteMode::InsertOnly => {
                write_col
                    .create_index(
                        IndexModel::builder()
                            .keys(doc! { "_goodfetch_dataset": 1, "_goodfetch_key": 1 })
                            .options(
                                IndexOptions::builder()
                                    .unique(true)
                                    .partial_filter_expression(doc! {
                                        "_goodfetch_key": { "$type": "string" }
                                    })
                                    .build(),
                            )
                            .build(),
                    )
                    .await
                    .map_err(|err| self.map_err(&err))?;
            }
            WriteMode::Replace => {
                write_col
                    .create_index(
                        IndexModel::builder()
                            .keys(doc! {
                                "_goodfetch_run_id": 1,
                                "_goodfetch_dataset": 1,
                                "_goodfetch_key": 1,
                            })
                            .options(
                                IndexOptions::builder()
                                    .unique(true)
                                    .partial_filter_expression(doc! {
                                        "_goodfetch_key": { "$type": "string" }
                                    })
                                    .build(),
                            )
                            .build(),
                    )
                    .await
                    .map_err(|err| self.map_err(&err))?;
            }
            WriteMode::History => {
                write_col
                    .create_index(
                        IndexModel::builder()
                            .keys(doc! {
                                "_goodfetch_dataset": 1,
                                "_goodfetch_key": 1,
                                "_goodfetch_valid_to": 1,
                            })
                            .build(),
                    )
                    .await
                    .map_err(|err| self.map_err(&err))?;
            }
            WriteMode::Append => {}
        }
        if let Some(conn) = self.connected.as_mut()
            && !conn.ensured_modes.contains(&mode)
        {
            conn.ensured_modes.push(mode);
        }
        Ok(())
    }

    async fn read_watermarks(
        &self,
        run_id: &str,
        run_epoch: u64,
    ) -> Result<BTreeMap<String, u64>, MongoSinkError> {
        let conn = self.connected.as_ref().expect("invariant: connected");
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        let Some(doc) = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": run_id })
            .await
            .map_err(|err| self.map_err(&err))?
        else {
            return Ok(BTreeMap::new());
        };
        let stored_epoch = read_u64_field(&doc, "run_epoch").unwrap_or(0);
        if stored_epoch != run_epoch {
            return Ok(BTreeMap::new());
        }
        Ok(read_watermarks_from_doc(&doc))
    }

    /// Replica-set / sharded-cluster delivery: executes fence verification,
    /// epoch takeover, batch writes, and watermark update in one multi-document
    /// ACID transaction (`GuaranteeClass::Fenced`).
    async fn deliver_fenced_transaction(
        &self,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        let conn = self.connected.as_ref().expect("invariant: connected");
        let mut session = conn
            .client
            .start_session()
            .await
            .map_err(|err| self.map_err(&err))?;
        session
            .start_transaction()
            .await
            .map_err(|err| self.map_err(&err))?;

        match self
            .execute_delivery_steps(params, prepared, Some(&mut session))
            .await
        {
            Ok(outcome) => {
                if outcome.superseded_run_epoch.is_some() {
                    let _ = session.abort_transaction().await;
                } else {
                    session
                        .commit_transaction()
                        .await
                        .map_err(|err| self.map_err(&err))?;
                }
                Ok(outcome)
            }
            Err(err) => {
                let _ = session.abort_transaction().await;
                Err(err)
            }
        }
    }

    /// Standalone `mongod` delivery: fences via `_goodfetch_deliveries` and
    /// record-level epoch guards so a stale epoch never overwrites a newer
    /// record (`GuaranteeClass::RecordFenced`).
    async fn deliver_record_fenced(
        &self,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        self.execute_delivery_steps(params, prepared, None).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "fenced and record-fenced paths share one ordered fence -> takeover -> write -> watermark sequence"
    )]
    async fn execute_delivery_steps(
        &self,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
        mut session: Option<&mut ClientSession>,
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        let conn = self.connected.as_ref().expect("invariant: connected");
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        let write_col_name = self.write_collection_name(params.write_mode);
        let write_col: Collection<Document> = conn.database.collection(&write_col_name);
        let run_epoch_i64 = i64_epoch(params.run_epoch)?;
        let mode_str = write_mode_name(params.write_mode);

        // 1. Check and claim the epoch fence in `_goodfetch_deliveries`.
        let existing_fence = match session.as_deref_mut() {
            Some(sess) => deliveries
                .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
                .session(sess)
                .await
                .map_err(|err| self.map_err(&err))?,
            None => deliveries
                .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
                .await
                .map_err(|err| self.map_err(&err))?,
        };

        let mut watermarks = BTreeMap::new();
        let mut took_over = false;
        match existing_fence {
            Some(ref fence_doc) => {
                let stored_epoch = read_u64_field(fence_doc, "run_epoch").unwrap_or(0);
                if stored_epoch > params.run_epoch {
                    return Ok(SinkPluginDeliverResult {
                        delivered: false,
                        superseded_run_epoch: Some(stored_epoch),
                        rejected: Vec::new(),
                    });
                }
                if stored_epoch < params.run_epoch {
                    took_over = true;
                } else {
                    watermarks = read_watermarks_from_doc(fence_doc);
                }
            }
            None => {
                let initial = doc! {
                    "target": &self.config.target,
                    "run_id": &params.run_id,
                    "run_epoch": run_epoch_i64,
                    "write_mode": mode_str,
                    "watermarks": Vec::<Document>::new(),
                };
                let insert_res = match session.as_deref_mut() {
                    Some(sess) => deliveries.insert_one(initial).session(sess).await,
                    None => deliveries.insert_one(initial).await,
                };
                if let Err(err) = insert_res {
                    let mapped = self.map_err(&err);
                    if mapped.kind == SinkFailureKind::RejectedRecords {
                        // Another writer inserted concurrently; re-read fence.
                        if let Some(current) = deliveries
                            .find_one(
                                doc! { "target": &self.config.target, "run_id": &params.run_id },
                            )
                            .await
                            .map_err(|e| self.map_err(&e))?
                        {
                            let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
                            if stored > params.run_epoch {
                                return Ok(SinkPluginDeliverResult {
                                    delivered: false,
                                    superseded_run_epoch: Some(stored),
                                    rejected: Vec::new(),
                                });
                            }
                            if stored < params.run_epoch {
                                took_over = true;
                            } else {
                                watermarks = read_watermarks_from_doc(&current);
                            }
                        }
                    } else {
                        return Err(mapped);
                    }
                }
            }
        }

        if took_over {
            let filter = doc! {
                "target": &self.config.target,
                "run_id": &params.run_id,
                "run_epoch": { "$lt": run_epoch_i64 },
            };
            let update = doc! {
                "$set": {
                    "run_epoch": run_epoch_i64,
                    "write_mode": mode_str,
                    "watermarks": Vec::<Document>::new(),
                }
            };
            let modified = match session.as_deref_mut() {
                Some(sess) => {
                    deliveries
                        .update_one(filter, update)
                        .session(sess)
                        .await
                        .map_err(|err| self.map_err(&err))?
                        .modified_count
                }
                None => {
                    deliveries
                        .update_one(filter, update)
                        .await
                        .map_err(|err| self.map_err(&err))?
                        .modified_count
                }
            };
            if modified == 0 {
                // Re-read fence to check if a higher epoch raced ahead.
                if let Some(current) = deliveries
                    .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
                    .await
                    .map_err(|err| self.map_err(&err))?
                {
                    let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
                    if stored > params.run_epoch {
                        return Ok(SinkPluginDeliverResult {
                            delivered: false,
                            superseded_run_epoch: Some(stored),
                            rejected: Vec::new(),
                        });
                    }
                }
            }
            // Clear prior-epoch documents of this Run so the new epoch writes cleanly.
            let stale_filter = doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": { "$lt": run_epoch_i64 },
            };
            match session.as_deref_mut() {
                Some(sess) => {
                    write_col
                        .delete_many(stale_filter)
                        .session(sess)
                        .await
                        .map_err(|err| self.map_err(&err))?;
                }
                None => {
                    write_col
                        .delete_many(stale_filter)
                        .await
                        .map_err(|err| self.map_err(&err))?;
                }
            }
        }

        // 2. Write each Record under the requested write mode.
        let initial_watermark = watermarks.get(&params.dataset).copied().unwrap_or(0);
        let mut max_number = initial_watermark;
        for item in prepared {
            if !took_over && item.number <= initial_watermark {
                continue;
            }
            if let Some(superseded) = self
                .write_one_record(
                    &write_col,
                    params,
                    item,
                    run_epoch_i64,
                    session.as_deref_mut(),
                )
                .await?
            {
                return Ok(SinkPluginDeliverResult {
                    delivered: false,
                    superseded_run_epoch: Some(superseded),
                    rejected: Vec::new(),
                });
            }
            if item.number > max_number {
                max_number = item.number;
            }
        }

        // 3. Persist updated watermarks guarded by `run_epoch == params.run_epoch`.
        watermarks.insert(params.dataset.clone(), max_number);
        let watermark_docs = encode_watermarks(&watermarks);
        let wm_filter = doc! {
            "target": &self.config.target,
            "run_id": &params.run_id,
            "run_epoch": run_epoch_i64,
        };
        let wm_update = doc! {
            "$set": {
                "write_mode": mode_str,
                "watermarks": watermark_docs,
            }
        };
        let matched = match session.as_deref_mut() {
            Some(sess) => {
                deliveries
                    .update_one(wm_filter, wm_update)
                    .session(sess)
                    .await
                    .map_err(|err| self.map_err(&err))?
                    .matched_count
            }
            None => {
                deliveries
                    .update_one(wm_filter, wm_update)
                    .await
                    .map_err(|err| self.map_err(&err))?
                    .matched_count
            }
        };
        if matched == 0
            && let Some(current) = deliveries
                .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
                .await
                .map_err(|err| self.map_err(&err))?
        {
            let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
            if stored > params.run_epoch {
                return Ok(SinkPluginDeliverResult {
                    delivered: false,
                    superseded_run_epoch: Some(stored),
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

    #[expect(
        clippy::too_many_lines,
        reason = "five write modes share one record-level epoch guard and idempotent delivery-id check"
    )]
    async fn write_one_record(
        &self,
        collection: &Collection<Document>,
        params: &SinkPluginDeliverParams,
        item: &PreparedRecord,
        run_epoch_i64: i64,
        mut session: Option<&mut ClientSession>,
    ) -> Result<Option<u64>, MongoSinkError> {
        // Idempotent retry check by `_goodfetch_delivery_id`.
        let existing_by_delivery = match session.as_deref_mut() {
            Some(sess) => collection
                .find_one(doc! { "_goodfetch_delivery_id": &item.delivery_id })
                .session(sess)
                .await
                .map_err(|err| self.map_err(&err))?,
            None => collection
                .find_one(doc! { "_goodfetch_delivery_id": &item.delivery_id })
                .await
                .map_err(|err| self.map_err(&err))?,
        };
        if let Some(existing) = existing_by_delivery {
            let existing_epoch = read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
            if existing_epoch > params.run_epoch {
                return Ok(Some(existing_epoch));
            }
            if existing_epoch == params.run_epoch {
                return Ok(None);
            }
        }

        match params.write_mode {
            WriteMode::Append => {
                let filter = doc! {
                    "_goodfetch_delivery_id": &item.delivery_id,
                    "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
                };
                let opts = ReplaceOptions::builder().upsert(true).build();
                let res = match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .replace_one(filter, item.document.clone())
                            .with_options(opts)
                            .session(sess)
                            .await
                    }
                    None => {
                        collection
                            .replace_one(filter, item.document.clone())
                            .with_options(opts)
                            .await
                    }
                };
                self.check_epoch_conflict(res, collection, &item.delivery_id, params.run_epoch)
                    .await
            }
            WriteMode::Upsert => {
                let key = item
                    .key_json
                    .as_deref()
                    .expect("invariant: prepare_record enforces key for Upsert");
                let key_filter = doc! {
                    "_goodfetch_dataset": &params.dataset,
                    "_goodfetch_key": key,
                };
                if let Some(existing) =
                    find_one_opt(collection, key_filter.clone(), session.as_deref_mut())
                        .await
                        .map_err(|err| self.map_err(&err))?
                {
                    let existing_epoch =
                        read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
                    if existing_epoch > params.run_epoch {
                        return Ok(Some(existing_epoch));
                    }
                }
                let guarded_filter = doc! {
                    "_goodfetch_dataset": &params.dataset,
                    "_goodfetch_key": key,
                    "$or": [
                        { "_goodfetch_run_epoch": { "$lte": run_epoch_i64 } },
                        { "_goodfetch_run_epoch": { "$exists": false } },
                    ],
                };
                let opts = ReplaceOptions::builder().upsert(true).build();
                let res = match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .replace_one(guarded_filter, item.document.clone())
                            .with_options(opts)
                            .session(sess)
                            .await
                    }
                    None => {
                        collection
                            .replace_one(guarded_filter, item.document.clone())
                            .with_options(opts)
                            .await
                    }
                };
                self.check_key_epoch_conflict(res, collection, key_filter, params.run_epoch)
                    .await
            }
            WriteMode::InsertOnly => {
                let key = item
                    .key_json
                    .as_deref()
                    .expect("invariant: prepare_record enforces key for InsertOnly");
                let key_filter = doc! {
                    "_goodfetch_dataset": &params.dataset,
                    "_goodfetch_key": key,
                };
                if let Some(existing) =
                    find_one_opt(collection, key_filter.clone(), session.as_deref_mut())
                        .await
                        .map_err(|err| self.map_err(&err))?
                {
                    let existing_epoch =
                        read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
                    if existing_epoch > params.run_epoch {
                        return Ok(Some(existing_epoch));
                    }
                    // InsertOnly keeps the first version on key conflict.
                    return Ok(None);
                }
                let opts = UpdateOptions::builder().upsert(true).build();
                let res = match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .update_one(
                                key_filter.clone(),
                                doc! { "$setOnInsert": item.document.clone() },
                            )
                            .with_options(opts)
                            .session(sess)
                            .await
                    }
                    None => {
                        collection
                            .update_one(
                                key_filter.clone(),
                                doc! { "$setOnInsert": item.document.clone() },
                            )
                            .with_options(opts)
                            .await
                    }
                };
                if let Err(err) = res {
                    let mapped = self.map_err(&err);
                    // Duplicate key race on insert_only means an existing row already won.
                    if mapped.kind != SinkFailureKind::RejectedRecords {
                        return Err(mapped);
                    }
                }
                Ok(None)
            }
            WriteMode::Replace => {
                let filter = match item.key_json.as_deref() {
                    Some(key) => doc! {
                        "_goodfetch_run_id": &params.run_id,
                        "_goodfetch_dataset": &params.dataset,
                        "_goodfetch_key": key,
                    },
                    None => doc! { "_goodfetch_delivery_id": &item.delivery_id },
                };
                let opts = ReplaceOptions::builder().upsert(true).build();
                match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .replace_one(filter, item.document.clone())
                            .with_options(opts)
                            .session(sess)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                    None => {
                        collection
                            .replace_one(filter, item.document.clone())
                            .with_options(opts)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                }
                Ok(None)
            }
            WriteMode::History => {
                let key = item
                    .key_json
                    .as_deref()
                    .expect("invariant: prepare_record enforces key for History");
                let open_filter = doc! {
                    "_goodfetch_dataset": &params.dataset,
                    "_goodfetch_key": key,
                    "_goodfetch_valid_to": Bson::Null,
                };
                if let Some(existing) =
                    find_one_opt(collection, open_filter.clone(), session.as_deref_mut())
                        .await
                        .map_err(|err| self.map_err(&err))?
                {
                    let existing_epoch =
                        read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
                    if existing_epoch > params.run_epoch {
                        return Ok(Some(existing_epoch));
                    }
                }
                let close_filter = doc! {
                    "_goodfetch_dataset": &params.dataset,
                    "_goodfetch_key": key,
                    "_goodfetch_valid_to": Bson::Null,
                    "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
                };
                let close_update = doc! {
                    "$set": { "_goodfetch_valid_to": &item.committed_at }
                };
                match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .update_many(close_filter, close_update)
                            .session(sess)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                    None => {
                        collection
                            .update_many(close_filter, close_update)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                }
                let mut version_doc = item.document.clone();
                version_doc.insert("_goodfetch_valid_from", &item.committed_at);
                version_doc.insert("_goodfetch_valid_to", Bson::Null);
                match session.as_deref_mut() {
                    Some(sess) => {
                        collection
                            .insert_one(version_doc)
                            .session(sess)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                    None => {
                        collection
                            .insert_one(version_doc)
                            .await
                            .map_err(|err| self.map_err(&err))?;
                    }
                }
                Ok(None)
            }
        }
    }

    async fn check_epoch_conflict<T>(
        &self,
        res: mongodb::error::Result<T>,
        collection: &Collection<Document>,
        delivery_id: &str,
        run_epoch: u64,
    ) -> Result<Option<u64>, MongoSinkError> {
        let Err(err) = res else {
            return Ok(None);
        };
        let mapped = self.map_err(&err);
        if mapped.kind == SinkFailureKind::RejectedRecords
            && let Some(existing) = collection
                .find_one(doc! { "_goodfetch_delivery_id": delivery_id })
                .await
                .map_err(|e| self.map_err(&e))?
        {
            let existing_epoch = read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
            if existing_epoch > run_epoch {
                return Ok(Some(existing_epoch));
            }
            if existing_epoch == run_epoch {
                return Ok(None);
            }
        }
        Err(mapped)
    }

    async fn check_key_epoch_conflict<T>(
        &self,
        res: mongodb::error::Result<T>,
        collection: &Collection<Document>,
        key_filter: Document,
        run_epoch: u64,
    ) -> Result<Option<u64>, MongoSinkError> {
        let Err(err) = res else {
            return Ok(None);
        };
        let mapped = self.map_err(&err);
        if mapped.kind == SinkFailureKind::RejectedRecords
            && let Some(existing) = collection
                .find_one(key_filter)
                .await
                .map_err(|e| self.map_err(&e))?
        {
            let existing_epoch = read_u64_field(&existing, "_goodfetch_run_epoch").unwrap_or(0);
            if existing_epoch > run_epoch {
                return Ok(Some(existing_epoch));
            }
        }
        Err(mapped)
    }

    fn write_collection_name(&self, mode: WriteMode) -> String {
        if mode == WriteMode::Replace {
            staging_collection_name(&self.config.target)
        } else {
            self.config.target.clone()
        }
    }

    fn map_err(&self, err: &mongodb::error::Error) -> MongoSinkError {
        MongoSinkError::from_mongo(err, Some(self.config.uri.expose_secret()))
    }
}

async fn find_one_opt(
    collection: &Collection<Document>,
    filter: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<Option<Document>> {
    match session {
        Some(sess) => collection.find_one(filter).session(sess).await,
        None => collection.find_one(filter).await,
    }
}

/// Dynamic topology classification (ADR 0026): a replica set (`setName` non-empty)
/// or sharded cluster (`msg == "isdbgrid"`) supports multi-document ACID
/// transactions and proves [`GuaranteeClass::Fenced`]; standalone `mongod`
/// proves [`GuaranteeClass::RecordFenced`].
#[must_use]
pub(crate) fn classify_topology(hello_doc: &Document) -> GuaranteeClass {
    let is_replica_set = hello_doc
        .get_str("setName")
        .is_ok_and(|name| !name.trim().is_empty());
    let is_mongos = hello_doc.get_str("msg").is_ok_and(|msg| msg == "isdbgrid");
    if is_replica_set || is_mongos {
        GuaranteeClass::Fenced
    } else {
        GuaranteeClass::RecordFenced
    }
}

struct PreparedRecord {
    delivery_id: String,
    number: u64,
    committed_at: String,
    key_json: Option<String>,
    document: Document,
}

/// Validates and converts one [`SinkPluginRecord`] into a MongoDB [`Document`]
/// carrying ADR 0026's system fields and exact UTF-8 BSON values.
fn prepare_record(
    record: &SinkPluginRecord,
    params: &SinkPluginDeliverParams,
) -> Result<PreparedRecord, String> {
    let key_json = match params.write_mode {
        WriteMode::Append => None,
        WriteMode::Upsert | WriteMode::InsertOnly | WriteMode::History => {
            let values = record
                .key
                .as_ref()
                .filter(|values| !values.is_empty())
                .ok_or_else(|| "keyed write mode requires key values on every record".to_owned())?;
            if values.iter().any(Value::is_null) {
                return Err("keyed write mode cannot accept null key values".to_owned());
            }
            Some(
                serde_json::to_string(values)
                    .map_err(|err| format!("failed to serialize record key: {err}"))?,
            )
        }
        WriteMode::Replace => match record.key.as_ref().filter(|values| !values.is_empty()) {
            Some(values) if values.iter().any(Value::is_null) => {
                return Err("replace write mode key cannot contain null values".to_owned());
            }
            Some(values) => Some(
                serde_json::to_string(values)
                    .map_err(|err| format!("failed to serialize record key: {err}"))?,
            ),
            None => None,
        },
    };

    let number_i64 = i64::try_from(record.number)
        .map_err(|_| format!("record number {} overflows BSON int64", record.number))?;
    let epoch_i64 = i64::try_from(params.run_epoch)
        .map_err(|_| format!("run epoch {} overflows BSON int64", params.run_epoch))?;

    let mut document = Document::new();
    match &record.value {
        Value::Object(map) => {
            for (field, val) in map {
                if field == "_id" || field.starts_with("_goodfetch_") {
                    continue;
                }
                document.insert(field.clone(), json_to_bson(val)?);
            }
        }
        other => {
            document.insert("value", json_to_bson(other)?);
        }
    }

    document.insert("_goodfetch_delivery_id", &record.delivery_id);
    document.insert("_goodfetch_dataset", &params.dataset);
    document.insert("_goodfetch_record_number", number_i64);
    document.insert("_goodfetch_run_id", &params.run_id);
    document.insert("_goodfetch_run_epoch", epoch_i64);
    document.insert("_goodfetch_committed_at", &record.committed_at);
    if let Some(ref key) = key_json {
        document.insert("_goodfetch_key", key);
    }

    Ok(PreparedRecord {
        delivery_id: record.delivery_id.clone(),
        number: record.number,
        committed_at: record.committed_at.clone(),
        key_json,
        document,
    })
}

/// Converts a `serde_json::Value` to `mongodb::bson::Bson`, preserving UTF-8
/// strings byte-for-byte and keeping 64-bit integers exact when representable.
pub(crate) fn json_to_bson(value: &Value) -> Result<Bson, String> {
    match value {
        Value::Null => Ok(Bson::Null),
        Value::Bool(b) => Ok(Bson::Boolean(*b)),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                Ok(Bson::Int64(i))
            } else if let Some(u) = num.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Bson::Int64(i))
                } else {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "BSON has no unsigned 64-bit integer beyond i64::MAX; JSON number falls back to f64"
                    )]
                    Ok(Bson::Double(u as f64))
                }
            } else if let Some(f) = num.as_f64() {
                Ok(Bson::Double(f))
            } else {
                Err("JSON number is not representable in BSON".to_owned())
            }
        }
        Value::String(s) => Ok(Bson::String(s.clone())),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_bson(item)?);
            }
            Ok(Bson::Array(out))
        }
        Value::Object(map) => {
            let mut doc = Document::new();
            for (k, v) in map {
                doc.insert(k.clone(), json_to_bson(v)?);
            }
            Ok(Bson::Document(doc))
        }
    }
}

fn staging_collection_name(target: &str) -> String {
    format!("{target}__goodfetch_staging")
}

fn i64_epoch(epoch: u64) -> Result<i64, MongoSinkError> {
    i64::try_from(epoch)
        .map_err(|_| MongoSinkError::config(format!("run epoch {epoch} overflows BSON int64")))
}

const fn write_mode_name(mode: WriteMode) -> &'static str {
    match mode {
        WriteMode::Append => "append",
        WriteMode::Upsert => "upsert",
        WriteMode::InsertOnly => "insert_only",
        WriteMode::Replace => "replace",
        WriteMode::History => "history",
    }
}

fn read_u64_field(doc: &Document, field: &str) -> Option<u64> {
    match doc.get(field) {
        Some(Bson::Int64(v)) => u64::try_from(*v).ok(),
        Some(Bson::Int32(v)) => u64::try_from(*v).ok(),
        _ => None,
    }
}

fn read_watermarks_from_doc(doc: &Document) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    let Ok(array) = doc.get_array("watermarks") else {
        return map;
    };
    for entry in array {
        if let Bson::Document(item) = entry
            && let Ok(dataset) = item.get_str("dataset")
            && let Some(number) = read_u64_field(item, "number")
        {
            map.insert(dataset.to_owned(), number);
        }
    }
    map
}

fn encode_watermarks(watermarks: &BTreeMap<String, u64>) -> Vec<Document> {
    watermarks
        .iter()
        .filter_map(|(dataset, number)| {
            i64::try_from(*number)
                .ok()
                .map(|n| doc! { "dataset": dataset, "number": n })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_protocol::foxhound::sink::{
        GuaranteeClass, SinkPluginDeliverParams, SinkPluginRecord, WriteMode,
    };
    use mongodb::bson::{Bson, doc};
    use serde_json::json;

    use super::{
        classify_topology, encode_watermarks, json_to_bson, prepare_record,
        read_watermarks_from_doc,
    };

    #[test]
    fn topology_probe_distinguishes_replica_set_and_standalone() {
        let standalone = doc! { "ok": 1.0, "isWritablePrimary": true };
        assert_eq!(classify_topology(&standalone), GuaranteeClass::RecordFenced);

        let replica_set = doc! { "ok": 1.0, "isWritablePrimary": true, "setName": "rs0" };
        assert_eq!(classify_topology(&replica_set), GuaranteeClass::Fenced);

        let mongos = doc! { "ok": 1.0, "msg": "isdbgrid" };
        assert_eq!(classify_topology(&mongos), GuaranteeClass::Fenced);
    }

    #[test]
    fn json_to_bson_preserves_unicode_byte_for_byte() {
        let samples = [
            "e\u{0301}",
            "\u{00e9}",
            "日本語テスト",
            "مرحبا بالعالم",
            "🚀👩‍🔬🏳️‍🌈",
            "zero\u{200b}width",
        ];
        for text in samples {
            let bson = json_to_bson(&json!(text)).unwrap();
            assert_eq!(bson, Bson::String(text.to_owned()));
            if let Bson::String(round_trip) = bson {
                assert_eq!(round_trip.as_bytes(), text.as_bytes());
            }
        }
    }

    #[test]
    fn prepare_record_rejects_missing_key_on_keyed_mode() {
        let params = SinkPluginDeliverParams {
            delivery_id: "r/s/d/1".to_owned(),
            run_id: "r".to_owned(),
            run_epoch: 1,
            dataset: "d".to_owned(),
            records: vec![],
            write_mode: WriteMode::Upsert,
            key: Some(vec!["sku".to_owned()]),
            declared_schema: None,
            handler: None,
        };
        let record = SinkPluginRecord {
            delivery_id: "r/s/d/1".to_owned(),
            number: 1,
            committed_at: "2026-12-08T00:00:00Z".to_owned(),
            value: json!({ "price": 10 }),
            key: None,
        };
        assert!(prepare_record(&record, &params).is_err());
    }

    #[test]
    fn watermarks_round_trip_with_dotted_dataset_names() {
        let map = BTreeMap::from([
            ("products.v2".to_owned(), 42_u64),
            ("$special".to_owned(), 7_u64),
        ]);
        let holder = doc! { "watermarks": encode_watermarks(&map) };
        assert_eq!(read_watermarks_from_doc(&holder), map);
    }
}
