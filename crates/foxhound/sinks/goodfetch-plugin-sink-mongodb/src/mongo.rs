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
//!   `replace` with staging collection + fenced swap on `sink.finish`,
//!   and `history` with `_goodfetch_valid_from` / `_goodfetch_valid_to` and a
//!   partial unique open-version index).
//! - Preserves Unicode values byte-for-byte through native BSON UTF-8 strings.
//!
//! Size: one concern — [`MongoBackend`] (`probe`, `deliver`, `finish`),
//! dynamic topology classification, all five write modes, and BSON record /
//! watermark helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;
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
use tokio::sync::OnceCell;

use crate::error::{
    MongoSinkError, SinkFailureKind, is_duplicate_key, is_transient_transaction_error,
    is_unknown_transaction_commit_result,
};

/// Default collection name when `GOODFETCH_SINK_TARGET` is unset.
pub const DEFAULT_TARGET: &str = "records";
/// Default database name when neither URI path nor `GOODFETCH_SINK_DATABASE` sets one.
const DEFAULT_DATABASE: &str = "goodfetch";
/// Delivery fence and watermark collection (ADR 0026).
const DELIVERIES_COLLECTION: &str = "_goodfetch_deliveries";
/// Prompt server-selection timeout so unreachable hosts surface cleanly inside `timeout.sink_write`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum retries for transient transaction write conflicts on replica sets.
const MAX_TX_RETRIES: usize = 5;
/// Prefix for hex-encoded dataset watermark keys stored in `_goodfetch_deliveries.watermarks`.
const WATERMARK_KEY_PREFIX: &str = "d_";

/// Configuration for [`MongoBackend`], holding the connection URI in a
/// zeroized [`SecretString`].
pub struct MongoConfig {
    /// MongoDB connection URI (`mongodb://...` or `mongodb+srv://...`).
    pub uri: SecretString,
    /// Optional explicit database name overriding the URI's default database.
    pub database: Option<String>,
    /// Target collection name.
    pub target: String,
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

#[derive(Clone)]
struct Connected {
    client: Client,
    database: Database,
    guarantee_class: GuaranteeClass,
    ensured_modes: Arc<[OnceCell<()>; 5]>,
}

enum DeliveryStepError {
    /// Transient transaction write conflict or cross-snapshot race: abort and retry.
    RetryTransaction(String),
    /// Non-retryable (at transaction layer) Sink failure.
    Sink(MongoSinkError),
}

enum FenceState {
    Active {
        watermarks: BTreeMap<String, u64>,
        took_over: bool,
    },
    Superseded(u64),
}

/// Stateful MongoDB Sink backend serving `sink.probe`, `sink.deliver`, and
/// `sink.finish`. Safe to share behind `Arc` so concurrent requests and
/// `$/cancel` never head-of-line block each other.
pub struct MongoBackend {
    config: MongoConfig,
    connected: OnceCell<Connected>,
}

impl fmt::Debug for MongoBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MongoBackend")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl MongoBackend {
    /// Creates a lazily connected [`MongoBackend`].
    #[must_use]
    pub fn new(config: MongoConfig) -> Self {
        Self {
            config,
            connected: OnceCell::new(),
        }
    }

    /// Probes the MongoDB server, dynamically determining its [`GuaranteeClass`].
    ///
    /// When `params.run_id` is empty (ad-hoc `sink.probe` / `sink.list`), stays
    /// strictly read-only (`ping: 1`) without running index DDL or mutating
    /// `_goodfetch_deliveries`. When `params.run_id` is non-empty, atomically
    /// checks and bumps the Run-epoch fence (including stale cleanup and scoped
    /// `history` takeover reopening) and returns per-Dataset watermarks or
    /// `superseded_run_epoch: Some(newer)`.
    pub(crate) async fn probe(
        &self,
        params: &SinkPluginProbeParams,
    ) -> Result<SinkPluginProbeResult, MongoSinkError> {
        let conn = self.ensure_connected().await?;
        if params.run_id.is_empty() {
            conn.database
                .run_command(doc! { "ping": 1 })
                .await
                .map_err(|err| self.map_err(&err))?;
            return Ok(SinkPluginProbeResult {
                guarantee_class: conn.guarantee_class,
                delivered: BTreeMap::new(),
                superseded_run_epoch: None,
            });
        }

        self.ensure_indexes(&conn, params.write_mode).await?;

        if conn.guarantee_class == GuaranteeClass::Fenced {
            self.run_fenced_transaction(
                &conn,
                "probe",
                |outcome: &SinkPluginProbeResult| outcome.superseded_run_epoch.is_none(),
                async |session| match self
                    .ensure_fence_and_cleanup(
                        &conn,
                        &params.run_id,
                        params.run_epoch,
                        params.write_mode,
                        Some(session),
                    )
                    .await?
                {
                    FenceState::Superseded(newer) => Ok(SinkPluginProbeResult {
                        guarantee_class: conn.guarantee_class,
                        delivered: BTreeMap::new(),
                        superseded_run_epoch: Some(newer),
                    }),
                    FenceState::Active { watermarks, .. } => Ok(SinkPluginProbeResult {
                        guarantee_class: conn.guarantee_class,
                        delivered: watermarks,
                        superseded_run_epoch: None,
                    }),
                },
            )
            .await
        } else {
            let state = self
                .ensure_fence_and_cleanup(
                    &conn,
                    &params.run_id,
                    params.run_epoch,
                    params.write_mode,
                    None,
                )
                .await
                .map_err(|err| match err {
                    DeliveryStepError::RetryTransaction(reason) => {
                        MongoSinkError::new(SinkFailureKind::Transient, reason)
                    }
                    DeliveryStepError::Sink(sink_err) => sink_err,
                })?;
            match state {
                FenceState::Superseded(newer) => Ok(SinkPluginProbeResult {
                    guarantee_class: conn.guarantee_class,
                    delivered: BTreeMap::new(),
                    superseded_run_epoch: Some(newer),
                }),
                FenceState::Active { watermarks, .. } => Ok(SinkPluginProbeResult {
                    guarantee_class: conn.guarantee_class,
                    delivered: watermarks,
                    superseded_run_epoch: None,
                }),
            }
        }
    }

    /// Delivers a commit-ordered batch of Records in `params.write_mode`,
    /// enforcing run-epoch fencing and delivery-ID idempotency.
    pub(crate) async fn deliver(
        &self,
        params: &SinkPluginDeliverParams,
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        let conn = self.ensure_connected().await?;
        self.ensure_indexes(&conn, params.write_mode).await?;

        if params.records.is_empty() {
            return Ok(SinkPluginDeliverResult {
                delivered: true,
                superseded_run_epoch: None,
                rejected: Vec::new(),
            });
        }

        // Validate keys before writing anything so keyed modes route keyless
        // Records straight to dead letters without partial writes.
        let (prepared, rejected) = prepare_batch(params);
        if !rejected.is_empty() {
            return Ok(SinkPluginDeliverResult {
                delivered: false,
                superseded_run_epoch: None,
                rejected,
            });
        }

        if conn.guarantee_class == GuaranteeClass::Fenced {
            self.deliver_fenced_transaction(&conn, params, &prepared)
                .await
        } else {
            self.deliver_record_fenced(&conn, params, &prepared).await
        }
    }

    /// Finalises delivery at the end of a finished Run: for `replace` mode,
    /// atomically swaps the staged Run's documents into the target collection
    /// once per `(target, run_id, run_epoch)`, verifying the epoch fence before
    /// and after swap so a superseded epoch can never wipe or overwrite target.
    pub(crate) async fn finish(
        &self,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, MongoSinkError> {
        let conn = self.ensure_connected().await?;
        if conn.guarantee_class == GuaranteeClass::Fenced {
            self.finish_fenced_transaction(&conn, params).await
        } else {
            self.finish_record_fenced(&conn, params).await
        }
    }

    async fn run_fenced_transaction<T>(
        &self,
        conn: &Connected,
        op_name: &'static str,
        should_commit: impl Fn(&T) -> bool,
        mut body: impl AsyncFnMut(&mut ClientSession) -> Result<T, DeliveryStepError>,
    ) -> Result<T, MongoSinkError> {
        for attempt in 0..MAX_TX_RETRIES {
            let mut session = conn
                .client
                .start_session()
                .await
                .map_err(|err| self.map_err(&err))?;
            session
                .start_transaction()
                .await
                .map_err(|err| self.map_err(&err))?;

            match body(&mut session).await {
                Ok(outcome) => {
                    if !should_commit(&outcome) {
                        let _ = session.abort_transaction().await;
                        return Ok(outcome);
                    }
                    match commit_with_retry(&mut session).await {
                        Ok(()) => return Ok(outcome),
                        Err(err)
                            if is_transient_transaction_error(&err)
                                && attempt + 1 < MAX_TX_RETRIES =>
                        {
                            let _ = session.abort_transaction().await;
                        }
                        Err(err) => {
                            let _ = session.abort_transaction().await;
                            return Err(self.map_err(&err));
                        }
                    }
                }
                Err(DeliveryStepError::RetryTransaction(reason))
                    if attempt + 1 < MAX_TX_RETRIES =>
                {
                    tracing::debug!(attempt, op = op_name, %reason, "retrying fenced MongoDB transaction");
                    let _ = session.abort_transaction().await;
                }
                Err(DeliveryStepError::RetryTransaction(reason)) => {
                    let _ = session.abort_transaction().await;
                    return Err(MongoSinkError::new(SinkFailureKind::Transient, reason));
                }
                Err(DeliveryStepError::Sink(err)) => {
                    let _ = session.abort_transaction().await;
                    return Err(err);
                }
            }
        }
        Err(MongoSinkError::new(
            SinkFailureKind::Transient,
            format!("exhausted MongoDB fenced {op_name} transaction retries"),
        ))
    }

    async fn finish_fenced_transaction(
        &self,
        conn: &Connected,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, MongoSinkError> {
        let run_epoch_i64 = i64_epoch(params.run_epoch)?;
        self.run_fenced_transaction(
            conn,
            "finish",
            |outcome: &SinkPluginFinishResult| {
                outcome.superseded_run_epoch.is_none() && outcome.delivered
            },
            async |session| {
                self.execute_finish_in_transaction(conn, params, run_epoch_i64, session)
                    .await
            },
        )
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "fenced replace swap executes fence claim, staged read, target replacement, and cleanup in one transaction"
    )]
    async fn execute_finish_in_transaction(
        &self,
        conn: &Connected,
        params: &SinkPluginFinishParams,
        run_epoch_i64: i64,
        session: &mut ClientSession,
    ) -> Result<SinkPluginFinishResult, DeliveryStepError> {
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        let fence = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
            .session(&mut *session)
            .await
            .map_err(|err| self.map_step_err(&err, true))?;

        let fence_doc = match check_finish_fence_precondition(fence, params.run_epoch) {
            Ok(doc) => doc,
            Err(early) => return Ok(early),
        };

        // Acquire write lock on the fence document inside the transaction so
        // any concurrent higher-epoch takeover conflicts and cannot interleave.
        let claim = deliveries
            .update_one(
                doc! {
                    "target": &self.config.target,
                    "run_id": &params.run_id,
                    "run_epoch": run_epoch_i64,
                    "$or": [
                        { "swapped_epoch": { "$lt": run_epoch_i64 } },
                        { "swapped_epoch": { "$exists": false } },
                    ],
                },
                doc! { "$set": { "swapped_epoch": run_epoch_i64 } },
            )
            .session(&mut *session)
            .await
            .map_err(|err| self.map_step_err(&err, true))?;

        if claim.matched_count == 0 {
            if let Some(current) = deliveries
                .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
                .session(&mut *session)
                .await
                .map_err(|err| self.map_step_err(&err, true))?
            {
                let cur_epoch = read_u64_field(&current, "run_epoch").unwrap_or(0);
                if cur_epoch > params.run_epoch {
                    return Ok(SinkPluginFinishResult {
                        delivered: false,
                        superseded_run_epoch: Some(cur_epoch),
                    });
                }
                if read_u64_field(&current, "swapped_epoch").unwrap_or(0) >= params.run_epoch {
                    return Ok(SinkPluginFinishResult {
                        delivered: true,
                        superseded_run_epoch: None,
                    });
                }
            }
            return Err(DeliveryStepError::RetryTransaction(
                "fence changed before fenced replace swap".to_owned(),
            ));
        }

        let staging: Collection<Document> = conn
            .database
            .collection(&staging_collection_name(&self.config.target));
        let target_col: Collection<Document> = conn.database.collection(&self.config.target);

        let mut cursor = staging
            .find(doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": run_epoch_i64,
            })
            .session(&mut *session)
            .await
            .map_err(|err| self.map_step_err(&err, true))?;
        let mut staged_docs = Vec::new();
        while let Some(doc_item) = cursor
            .next(&mut *session)
            .await
            .transpose()
            .map_err(|err| self.map_step_err(&err, true))?
        {
            staged_docs.push(doc_item);
        }

        let had_delivered = read_watermarks_from_doc(&fence_doc)
            .values()
            .any(|&n| n > 0);
        if staged_docs.is_empty() && had_delivered {
            return Err(DeliveryStepError::RetryTransaction(
                "staged documents vanished while fence still recorded delivered watermarks"
                    .to_owned(),
            ));
        }

        target_col
            .delete_many(doc! {})
            .session(&mut *session)
            .await
            .map_err(|err| self.map_step_err(&err, true))?;

        if !staged_docs.is_empty() {
            target_col
                .insert_many(staged_docs)
                .session(&mut *session)
                .await
                .map_err(|err| self.map_step_err(&err, true))?;
        }

        staging
            .delete_many(doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
            })
            .session(&mut *session)
            .await
            .map_err(|err| self.map_step_err(&err, true))?;

        Ok(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "record-fenced replace finish verifies fence before and after swap and guards against empty-staging wipe"
    )]
    async fn finish_record_fenced(
        &self,
        conn: &Connected,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, MongoSinkError> {
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);

        let fence = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
            .await
            .map_err(|err| self.map_err(&err))?;

        if let Err(early) = check_finish_fence_precondition(fence, params.run_epoch) {
            return Ok(early);
        }

        let run_epoch_i64 = i64_epoch(params.run_epoch)?;
        // 1. Atomically verify and claim the fence BEFORE touching target_col.
        let pre_claim = deliveries
            .update_one(
                doc! {
                    "target": &self.config.target,
                    "run_id": &params.run_id,
                    "run_epoch": run_epoch_i64,
                    "$or": [
                        { "swapped_epoch": { "$lt": run_epoch_i64 } },
                        { "swapped_epoch": { "$exists": false } },
                    ],
                },
                doc! { "$set": { "swapping_epoch": run_epoch_i64 } },
            )
            .await
            .map_err(|err| self.map_err(&err))?;

        if pre_claim.matched_count == 0 {
            return self
                .classify_finish_fence_mismatch(&deliveries, params)
                .await;
        }

        let staging_name = staging_collection_name(&self.config.target);
        let staging: Collection<Document> = conn.database.collection(&staging_name);
        let staged_count = staging
            .count_documents(doc! {
                "_goodfetch_run_id": &params.run_id,
                "_goodfetch_run_epoch": run_epoch_i64,
            })
            .await
            .map_err(|err| self.map_err(&err))?;

        // 2. Re-verify fence right before mutating target_col so a takeover
        //    that happened after pre_claim prevents delete_many / $out.
        let latest_fence = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
            .await
            .map_err(|err| self.map_err(&err))?;
        let Some(latest_doc) = latest_fence else {
            return Err(MongoSinkError::new(
                SinkFailureKind::Transient,
                "delivery fence missing before replace swap",
            ));
        };
        let latest_epoch = read_u64_field(&latest_doc, "run_epoch").unwrap_or(0);
        if latest_epoch > params.run_epoch {
            return Ok(SinkPluginFinishResult {
                delivered: false,
                superseded_run_epoch: Some(latest_epoch),
            });
        }
        if latest_epoch < params.run_epoch {
            return Err(MongoSinkError::new(
                SinkFailureKind::Transient,
                "delivery fence regressed before replace swap",
            ));
        }
        if read_u64_field(&latest_doc, "swapped_epoch").unwrap_or(0) >= params.run_epoch {
            return Ok(SinkPluginFinishResult {
                delivered: true,
                superseded_run_epoch: None,
            });
        }

        let had_delivered = read_watermarks_from_doc(&latest_doc)
            .values()
            .any(|&n| n > 0);
        if staged_count == 0 {
            // Never wipe target if this epoch delivered records whose staging
            // docs were already cleared by a takeover or prior swap.
            if had_delivered {
                return self
                    .classify_finish_fence_mismatch(&deliveries, params)
                    .await;
            }
            let target_col: Collection<Document> = conn.database.collection(&self.config.target);
            target_col
                .delete_many(doc! {
                    "$nor": [{
                        "_goodfetch_run_id": &params.run_id,
                        "_goodfetch_run_epoch": { "$gt": run_epoch_i64 },
                    }]
                })
                .await
                .map_err(|err| self.map_err(&err))?;
        } else {
            // `$out` writes into a temporary collection and atomically renames
            // it over `target` inside the same database without requiring
            // `admin` database privileges.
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

        // 3. Atomically verify fence AFTER swap using exact `run_epoch == params.run_epoch`.
        let post_swap = deliveries
            .update_one(
                doc! {
                    "target": &self.config.target,
                    "run_id": &params.run_id,
                    "run_epoch": run_epoch_i64,
                },
                doc! {
                    "$set": { "swapped_epoch": run_epoch_i64 },
                    "$unset": { "swapping_epoch": "" },
                },
            )
            .await
            .map_err(|err| self.map_err(&err))?;

        if post_swap.matched_count == 0 {
            return self
                .classify_finish_fence_mismatch(&deliveries, params)
                .await;
        }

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

    async fn classify_finish_fence_mismatch(
        &self,
        deliveries: &Collection<Document>,
        params: &SinkPluginFinishParams,
    ) -> Result<SinkPluginFinishResult, MongoSinkError> {
        if let Some(current) = deliveries
            .find_one(doc! { "target": &self.config.target, "run_id": &params.run_id })
            .await
            .map_err(|err| self.map_err(&err))?
        {
            let cur_epoch = read_u64_field(&current, "run_epoch").unwrap_or(0);
            if cur_epoch > params.run_epoch {
                return Ok(SinkPluginFinishResult {
                    delivered: false,
                    superseded_run_epoch: Some(cur_epoch),
                });
            }
            if read_u64_field(&current, "swapped_epoch").unwrap_or(0) >= params.run_epoch {
                return Ok(SinkPluginFinishResult {
                    delivered: true,
                    superseded_run_epoch: None,
                });
            }
        }
        Err(MongoSinkError::new(
            SinkFailureKind::Transient,
            "delivery fence changed or missing during replace finish",
        ))
    }

    async fn ensure_connected(&self) -> Result<Connected, MongoSinkError> {
        let conn = self
            .connected
            .get_or_try_init(|| self.connect_once())
            .await?;
        Ok(conn.clone())
    }

    async fn connect_once(&self) -> Result<Connected, MongoSinkError> {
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

        Ok(Connected {
            client,
            database,
            guarantee_class,
            ensured_modes: Arc::new(std::array::from_fn(|_| OnceCell::new())),
        })
    }

    async fn ensure_indexes(
        &self,
        conn: &Connected,
        mode: WriteMode,
    ) -> Result<(), MongoSinkError> {
        let slot = &conn.ensured_modes[write_mode_index(mode)];
        slot.get_or_try_init(|| async {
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
                .create_index(delivery_id_index_model())
                .await
                .map_err(|err| self.map_err(&err))?;

            for model in mode_index_models(mode) {
                write_col
                    .create_index(model)
                    .await
                    .map_err(|err| self.map_err(&err))?;
            }
            Ok::<(), MongoSinkError>(())
        })
        .await?;
        Ok(())
    }

    /// Replica-set / sharded-cluster delivery: executes fence verification,
    /// epoch takeover, batch writes, and atomic watermark update in one
    /// multi-document ACID transaction (`GuaranteeClass::Fenced`), retrying
    /// cleanly on transient write conflicts.
    async fn deliver_fenced_transaction(
        &self,
        conn: &Connected,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        self.run_fenced_transaction(
            conn,
            "delivery",
            |outcome: &SinkPluginDeliverResult| {
                outcome.superseded_run_epoch.is_none() && outcome.delivered
            },
            async |session| {
                self.execute_delivery_steps(conn, params, prepared, Some(session))
                    .await
            },
        )
        .await
    }

    /// Standalone `mongod` delivery: fences via `_goodfetch_deliveries` and
    /// record-level epoch guards so a stale epoch never overwrites a newer
    /// record (`GuaranteeClass::RecordFenced`).
    async fn deliver_record_fenced(
        &self,
        conn: &Connected,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
    ) -> Result<SinkPluginDeliverResult, MongoSinkError> {
        self.execute_delivery_steps(conn, params, prepared, None)
            .await
            .map_err(|err| match err {
                DeliveryStepError::RetryTransaction(reason) => {
                    MongoSinkError::new(SinkFailureKind::Transient, reason)
                }
                DeliveryStepError::Sink(sink_err) => sink_err,
            })
    }

    /// Shared Run-scoped fence check, epoch takeover, stale-epoch purge, and
    /// scoped `WriteMode::History` version reopening used identically by both
    /// `probe` (when `run_id` is non-empty) and `deliver`, across replica-set
    /// `Fenced` transactions (`session.is_some()`) and standalone
    /// `RecordFenced` crash-safe recovery (`session.is_none()`).
    #[expect(
        clippy::too_many_lines,
        reason = "fence claim, epoch takeover, crash-safe pending-reopen persistence, stale purge, and marker clearing share one ordered state machine"
    )]
    async fn ensure_fence_and_cleanup(
        &self,
        conn: &Connected,
        run_id: &str,
        run_epoch: u64,
        mode: WriteMode,
        mut session: Option<&mut ClientSession>,
    ) -> Result<FenceState, DeliveryStepError> {
        let in_tx = session.is_some();
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        let write_col_name = self.write_collection_name(mode);
        let write_col: Collection<Document> = conn.database.collection(&write_col_name);
        let run_epoch_i64 = i64_epoch(run_epoch).map_err(DeliveryStepError::Sink)?;
        let mode_str = write_mode_name(mode);
        let fence_key = doc! { "target": &self.config.target, "run_id": run_id };

        let existing_fence = find_one_opt(&deliveries, fence_key.clone(), session.as_deref_mut())
            .await
            .map_err(|err| self.map_step_err(&err, in_tx))?;

        let mut watermarks = BTreeMap::new();
        let mut took_over = false;
        let mut cleanup_pending_before: u64 = 0;
        let mut pending_reopen: Vec<(String, String)> = Vec::new();

        if let Some(ref fence_doc) = existing_fence {
            let stored_epoch = read_u64_field(fence_doc, "run_epoch").unwrap_or(0);
            if stored_epoch > run_epoch {
                return Ok(FenceState::Superseded(stored_epoch));
            }
            pending_reopen = read_history_reopen_pending(fence_doc);
            if stored_epoch < run_epoch {
                took_over = true;
            } else {
                watermarks = read_watermarks_from_doc(fence_doc);
                cleanup_pending_before =
                    read_u64_field(fence_doc, "cleanup_pending_before_epoch").unwrap_or(0);
            }
        } else {
            let initial = doc! {
                "target": &self.config.target,
                "run_id": run_id,
                "run_epoch": run_epoch_i64,
                "write_mode": mode_str,
                "watermarks": Document::new(),
            };
            let insert_res = insert_one_opt(&deliveries, initial, session.as_deref_mut()).await;
            if let Err(err) = insert_res {
                if is_duplicate_key(&err) {
                    // Re-read fence strictly inside `session` (never escape snapshot).
                    let current =
                        find_one_opt(&deliveries, fence_key.clone(), session.as_deref_mut())
                            .await
                            .map_err(|e| self.map_step_err(&e, in_tx))?;
                    let Some(current) = current else {
                        return Err(self.fence_retry_or_transient(
                            in_tx,
                            "concurrent fence insert not visible in current snapshot",
                        ));
                    };
                    let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
                    if stored > run_epoch {
                        return Ok(FenceState::Superseded(stored));
                    }
                    pending_reopen = read_history_reopen_pending(&current);
                    if stored < run_epoch {
                        took_over = true;
                    } else {
                        watermarks = read_watermarks_from_doc(&current);
                        cleanup_pending_before =
                            read_u64_field(&current, "cleanup_pending_before_epoch").unwrap_or(0);
                    }
                } else {
                    return Err(self.map_step_err(&err, in_tx));
                }
            }
        }

        if took_over {
            let filter = doc! {
                "target": &self.config.target,
                "run_id": run_id,
                "run_epoch": { "$lt": run_epoch_i64 },
            };
            // Record `cleanup_pending_before_epoch` atomically with epoch
            // advancement so a crash before `delete_many` still purges stale
            // prior-epoch docs on retry (and preserves any prior
            // `history_reopen_pending` entries if an earlier takeover crashed).
            let update = doc! {
                "$set": {
                    "run_epoch": run_epoch_i64,
                    "write_mode": mode_str,
                    "watermarks": Document::new(),
                    "cleanup_pending_before_epoch": run_epoch_i64,
                }
            };
            let modified = update_one_opt(&deliveries, filter, update, session.as_deref_mut())
                .await
                .map_err(|err| self.map_step_err(&err, in_tx))?
                .modified_count;
            if modified == 0 {
                // Re-read fence strictly inside `session`.
                let current = find_one_opt(&deliveries, fence_key.clone(), session.as_deref_mut())
                    .await
                    .map_err(|err| self.map_step_err(&err, in_tx))?;
                let Some(current) = current else {
                    return Err(self.fence_retry_or_transient(
                        in_tx,
                        "fence document invisible after takeover race",
                    ));
                };
                let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
                if stored > run_epoch {
                    return Ok(FenceState::Superseded(stored));
                }
                if stored < run_epoch {
                    return Err(self.fence_retry_or_transient(
                        in_tx,
                        "stale fence snapshot during takeover update",
                    ));
                }
                // Another writer of the same epoch won takeover: reload its
                // watermarks and any still-pending cleanup/reopen markers.
                took_over = false;
                watermarks = read_watermarks_from_doc(&current);
                cleanup_pending_before =
                    read_u64_field(&current, "cleanup_pending_before_epoch").unwrap_or(0);
                pending_reopen = read_history_reopen_pending(&current);
            } else {
                cleanup_pending_before = run_epoch;
            }
        }

        // Complete any pending stale-epoch cleanup and scoped `history`
        // version reopening before writing new records or returning probe watermarks.
        if cleanup_pending_before > 0 || (mode == WriteMode::History && !pending_reopen.is_empty())
        {
            let mut affected_keys: BTreeSet<(String, String)> =
                pending_reopen.into_iter().collect();
            let threshold = cleanup_pending_before.min(run_epoch);
            if threshold > 0 {
                let threshold_i64 = i64_epoch(threshold).map_err(DeliveryStepError::Sink)?;
                let stale_filter = doc! {
                    "_goodfetch_run_id": run_id,
                    "_goodfetch_run_epoch": { "$lt": threshold_i64 },
                };
                if mode == WriteMode::History {
                    let newly_affected = self
                        .collect_stale_history_keys(
                            &write_col,
                            run_id,
                            threshold_i64,
                            session.as_deref_mut(),
                        )
                        .await?;
                    if !in_tx && !newly_affected.is_empty() {
                        // On standalone `RecordFenced`, persist affected
                        // `(dataset, key)` pairs BEFORE `delete_many` so a
                        // crash between deletion and reopening recovers cleanly.
                        let pending_docs = encode_history_reopen_pending(&newly_affected);
                        let persist_res = update_one_opt(
                            &deliveries,
                            doc! {
                                "target": &self.config.target,
                                "run_id": run_id,
                                "run_epoch": run_epoch_i64,
                            },
                            doc! {
                                "$addToSet": {
                                    "history_reopen_pending": { "$each": pending_docs }
                                }
                            },
                            None,
                        )
                        .await
                        .map_err(|err| self.map_step_err(&err, false))?;
                        if persist_res.matched_count == 0 {
                            return self
                                .handle_fence_mismatch_during_cleanup(
                                    &deliveries,
                                    &fence_key,
                                    run_epoch,
                                    None,
                                    "persisting history_reopen_pending",
                                )
                                .await;
                        }
                    }
                    affected_keys.extend(newly_affected);
                }

                delete_many_opt(&write_col, stale_filter, session.as_deref_mut())
                    .await
                    .map_err(|err| self.map_step_err(&err, in_tx))?;
            }

            if mode == WriteMode::History && !affected_keys.is_empty() {
                self.reopen_history_keys(&write_col, &affected_keys, session.as_deref_mut())
                    .await?;
            }

            let mut clear_filter = doc! {
                "target": &self.config.target,
                "run_id": run_id,
                "run_epoch": run_epoch_i64,
            };
            if threshold > 0 {
                let threshold_i64 = i64_epoch(threshold).map_err(DeliveryStepError::Sink)?;
                clear_filter.insert(
                    "cleanup_pending_before_epoch",
                    doc! { "$lte": threshold_i64 },
                );
            }
            let clear_res = update_one_opt(
                &deliveries,
                clear_filter,
                doc! {
                    "$unset": {
                        "cleanup_pending_before_epoch": "",
                        "history_reopen_pending": "",
                    }
                },
                session.as_deref_mut(),
            )
            .await
            .map_err(|err| self.map_step_err(&err, in_tx))?;

            if clear_res.matched_count == 0 {
                return self
                    .handle_fence_mismatch_during_cleanup(
                        &deliveries,
                        &fence_key,
                        run_epoch,
                        session,
                        "clearing takeover cleanup markers",
                    )
                    .await;
            }
        }

        Ok(FenceState::Active {
            watermarks,
            took_over,
        })
    }

    async fn handle_fence_mismatch_during_cleanup(
        &self,
        deliveries: &Collection<Document>,
        fence_key: &Document,
        run_epoch: u64,
        session: Option<&mut ClientSession>,
        phase: &str,
    ) -> Result<FenceState, DeliveryStepError> {
        let in_tx = session.is_some();
        let current = find_one_opt(deliveries, fence_key.clone(), session)
            .await
            .map_err(|err| self.map_step_err(&err, in_tx))?;
        let Some(current) = current else {
            return Err(
                self.fence_retry_or_transient(in_tx, &format!("fence missing while {phase}"))
            );
        };
        let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
        if stored > run_epoch {
            return Ok(FenceState::Superseded(stored));
        }
        if stored < run_epoch {
            return Err(
                self.fence_retry_or_transient(in_tx, &format!("fence regressed while {phase}"))
            );
        }
        Ok(FenceState::Active {
            watermarks: read_watermarks_from_doc(&current),
            took_over: false,
        })
    }

    /// Captures all distinct non-null `(_goodfetch_dataset, _goodfetch_key)`
    /// pairs belonging to stale `(run_id, run_epoch < threshold_i64)` history
    /// documents using a projected `find` cursor (compatible with both
    /// multi-document ACID transactions and standalone `mongod`).
    async fn collect_stale_history_keys(
        &self,
        write_col: &Collection<Document>,
        run_id: &str,
        threshold_i64: i64,
        session: Option<&mut ClientSession>,
    ) -> Result<BTreeSet<(String, String)>, DeliveryStepError> {
        let filter = doc! {
            "_goodfetch_run_id": run_id,
            "_goodfetch_run_epoch": { "$lt": threshold_i64 },
            "_goodfetch_key": { "$type": "string" },
        };
        let projection = doc! {
            "_goodfetch_dataset": 1,
            "_goodfetch_key": 1,
            "_id": 0,
        };
        let mut keys = BTreeSet::new();
        if let Some(sess) = session {
            let mut cursor = write_col
                .find(filter)
                .projection(projection)
                .session(&mut *sess)
                .await
                .map_err(|err| self.map_step_err(&err, true))?;
            while let Some(item) = cursor
                .next(&mut *sess)
                .await
                .transpose()
                .map_err(|err| self.map_step_err(&err, true))?
            {
                if let (Ok(ds), Ok(key)) = (
                    item.get_str("_goodfetch_dataset"),
                    item.get_str("_goodfetch_key"),
                ) {
                    keys.insert((ds.to_owned(), key.to_owned()));
                }
            }
        } else {
            let mut cursor = write_col
                .find(filter)
                .projection(projection)
                .await
                .map_err(|err| self.map_step_err(&err, false))?;
            while let Some(item) = cursor
                .try_next()
                .await
                .map_err(|err| self.map_step_err(&err, false))?
            {
                if let (Ok(ds), Ok(key)) = (
                    item.get_str("_goodfetch_dataset"),
                    item.get_str("_goodfetch_key"),
                ) {
                    keys.insert((ds.to_owned(), key.to_owned()));
                }
            }
        }
        Ok(keys)
    }

    /// Reopens the single latest remaining closed history version for each
    /// affected `(dataset, key)` that currently has no open version (neither
    /// `_goodfetch_open: true` nor `_goodfetch_valid_to: null`, preserving
    /// concurrent Runs' live versions and open tombstones alike).
    async fn reopen_history_keys(
        &self,
        write_col: &Collection<Document>,
        affected_keys: &BTreeSet<(String, String)>,
        mut session: Option<&mut ClientSession>,
    ) -> Result<(), DeliveryStepError> {
        let in_tx = session.is_some();
        let sort_doc = history_reopen_sort_doc();
        for (dataset, key) in affected_keys {
            let open_filter = history_reopen_open_filter(dataset, key);
            if find_one_opt(write_col, open_filter.clone(), session.as_deref_mut())
                .await
                .map_err(|err| self.map_step_err(&err, in_tx))?
                .is_some()
            {
                continue;
            }
            let key_filter = doc! {
                "_goodfetch_dataset": dataset,
                "_goodfetch_key": key,
            };
            let winner = find_one_sorted_id_opt(
                write_col,
                key_filter,
                sort_doc.clone(),
                session.as_deref_mut(),
            )
            .await
            .map_err(|err| self.map_step_err(&err, in_tx))?;
            let Some(winner_doc) = winner else {
                continue;
            };
            let Some(winner_id) = winner_doc.get("_id") else {
                continue;
            };
            let reopen_res = update_one_opt(
                write_col,
                doc! { "_id": winner_id.clone() },
                doc! {
                    "$set": {
                        "_goodfetch_valid_to": Bson::Null,
                        "_goodfetch_open": true,
                    }
                },
                session.as_deref_mut(),
            )
            .await;
            if let Err(err) = reopen_res {
                if is_duplicate_key(&err) {
                    if in_tx {
                        return Err(DeliveryStepError::RetryTransaction(
                            "concurrent open history document appeared during reopen".to_owned(),
                        ));
                    }
                    // On standalone `RecordFenced`, a concurrent Run inserted
                    // an open document between `find_one` and `update_one`:
                    // tolerate E11000 cleanly if an open document now exists.
                    if find_one_opt(write_col, open_filter, None)
                        .await
                        .map_err(|e| self.map_step_err(&e, false))?
                        .is_some()
                    {
                        continue;
                    }
                }
                return Err(self.map_step_err(&err, in_tx));
            }
        }
        Ok(())
    }

    async fn execute_delivery_steps(
        &self,
        conn: &Connected,
        params: &SinkPluginDeliverParams,
        prepared: &[PreparedRecord],
        mut session: Option<&mut ClientSession>,
    ) -> Result<SinkPluginDeliverResult, DeliveryStepError> {
        let in_tx = session.is_some();
        let deliveries: Collection<Document> = conn.database.collection(DELIVERIES_COLLECTION);
        let write_col_name = self.write_collection_name(params.write_mode);
        let write_col: Collection<Document> = conn.database.collection(&write_col_name);
        let run_epoch_i64 = i64_epoch(params.run_epoch).map_err(DeliveryStepError::Sink)?;
        let mode_str = write_mode_name(params.write_mode);
        let fence_key = doc! { "target": &self.config.target, "run_id": &params.run_id };

        // 1. Check/bump fence, clean stale prior-epoch documents, and reopen
        //    affected `history` keys on takeover.
        let (watermarks, took_over) = match self
            .ensure_fence_and_cleanup(
                conn,
                &params.run_id,
                params.run_epoch,
                params.write_mode,
                session.as_deref_mut(),
            )
            .await?
        {
            FenceState::Superseded(newer) => return Ok(superseded_deliver(newer)),
            FenceState::Active {
                watermarks,
                took_over,
            } => (watermarks, took_over),
        };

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
                return Ok(superseded_deliver(superseded));
            }
            if item.number > max_number {
                max_number = item.number;
            }
        }

        // 3. Atomically advance only this dataset's watermark via `$max`,
        //    guarded by `run_epoch == params.run_epoch`, never clobbering
        //    concurrent datasets and failing closed on `matched_count == 0`.
        let max_number_i64 = i64::try_from(max_number).map_err(|_| {
            DeliveryStepError::Sink(MongoSinkError::config(format!(
                "record number {max_number} overflows BSON int64"
            )))
        })?;
        let wm_field = format!("watermarks.{}", encode_watermark_key(&params.dataset));
        let wm_filter = doc! {
            "target": &self.config.target,
            "run_id": &params.run_id,
            "run_epoch": run_epoch_i64,
        };
        let wm_update = doc! {
            "$set": { "write_mode": mode_str },
            "$max": { wm_field: max_number_i64 },
        };
        let matched = update_one_opt(&deliveries, wm_filter, wm_update, session.as_deref_mut())
            .await
            .map_err(|err| self.map_step_err(&err, in_tx))?
            .matched_count;

        if matched == 0 {
            let current = find_one_opt(&deliveries, fence_key, session)
                .await
                .map_err(|err| self.map_step_err(&err, in_tx))?;
            if let Some(current) = current {
                let stored = read_u64_field(&current, "run_epoch").unwrap_or(0);
                if stored > params.run_epoch {
                    return Ok(superseded_deliver(stored));
                }
            }
            return Err(self.fence_retry_or_transient(
                in_tx,
                "delivery fence missing or stale during watermark update",
            ));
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
    ) -> Result<Option<u64>, DeliveryStepError> {
        let in_tx = session.is_some();

        // Idempotent retry check by `_goodfetch_delivery_id`.
        let existing_by_delivery = find_one_opt(
            collection,
            doc! { "_goodfetch_delivery_id": &item.delivery_id },
            session.as_deref_mut(),
        )
        .await
        .map_err(|err| self.map_step_err(&err, in_tx))?;
        if let Some(existing) = existing_by_delivery {
            if let Some(superseded) =
                is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
            {
                return Ok(Some(superseded));
            }
            if existing
                .get_str("_goodfetch_run_id")
                .is_ok_and(|id| id == params.run_id)
                && read_u64_field(&existing, "_goodfetch_run_epoch") == Some(params.run_epoch)
            {
                return Ok(None);
            }
        }

        match params.write_mode {
            WriteMode::Append => {
                let filter = doc! {
                    "_goodfetch_delivery_id": &item.delivery_id,
                    "$or": [
                        { "_goodfetch_run_id": { "$ne": &params.run_id } },
                        { "_goodfetch_run_epoch": { "$lte": run_epoch_i64 } },
                        { "_goodfetch_run_epoch": { "$exists": false } },
                    ],
                };
                let opts = ReplaceOptions::builder().upsert(true).build();
                let res = replace_one_opt(
                    collection,
                    filter,
                    item.document.clone(),
                    opts,
                    session.as_deref_mut(),
                )
                .await;
                self.check_epoch_conflict(
                    res,
                    collection,
                    &item.delivery_id,
                    &params.run_id,
                    params.run_epoch,
                    session,
                )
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
                        .map_err(|err| self.map_step_err(&err, in_tx))?
                    && let Some(superseded) =
                        is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
                {
                    return Ok(Some(superseded));
                }
                let guarded_filter =
                    upsert_guarded_filter(&params.dataset, key, &params.run_id, run_epoch_i64);
                let opts = ReplaceOptions::builder().upsert(true).build();
                let res = replace_one_opt(
                    collection,
                    guarded_filter,
                    item.document.clone(),
                    opts,
                    session.as_deref_mut(),
                )
                .await;
                self.check_key_epoch_conflict(
                    res,
                    collection,
                    key_filter,
                    &params.run_id,
                    params.run_epoch,
                    session,
                )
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
                        .map_err(|err| self.map_step_err(&err, in_tx))?
                {
                    if let Some(superseded) =
                        is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
                    {
                        return Ok(Some(superseded));
                    }
                    // InsertOnly keeps the first version on key conflict.
                    return Ok(None);
                }
                let opts = UpdateOptions::builder().upsert(true).build();
                let res = update_one_with_opts(
                    collection,
                    key_filter.clone(),
                    doc! { "$setOnInsert": item.document.clone() },
                    opts,
                    session.as_deref_mut(),
                )
                .await;
                if let Err(err) = res {
                    // Only treat DuplicateKey (E11000) as an idempotent key race;
                    // propagate all other RejectedRecords (BadValue, validation,
                    // BSONObjectTooLarge, etc.) so they route to dead letters.
                    if is_duplicate_key(&err) {
                        let existing = find_one_opt(collection, key_filter, session.as_deref_mut())
                            .await
                            .map_err(|e| self.map_step_err(&e, in_tx))?;
                        if let Some(existing) = existing {
                            if let Some(superseded) =
                                is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
                            {
                                return Ok(Some(superseded));
                            }
                            return Ok(None);
                        }
                        return Err(self.fence_retry_or_transient(
                            in_tx,
                            "insert_only duplicate-key conflict not visible in snapshot",
                        ));
                    }
                    return Err(self.map_step_err(&err, in_tx));
                }
                Ok(None)
            }
            WriteMode::Replace => {
                let (conflict_filter, guarded_filter) = if let Some(key) = item.key_json.as_deref()
                {
                    let base = doc! {
                        "_goodfetch_run_id": &params.run_id,
                        "_goodfetch_dataset": &params.dataset,
                        "_goodfetch_key": key,
                    };
                    if let Some(existing) =
                        find_one_opt(collection, base.clone(), session.as_deref_mut())
                            .await
                            .map_err(|err| self.map_step_err(&err, in_tx))?
                        && let Some(superseded) =
                            is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
                    {
                        return Ok(Some(superseded));
                    }
                    let guarded = replace_guarded_key_filter(
                        &params.run_id,
                        &params.dataset,
                        key,
                        run_epoch_i64,
                    );
                    (base, guarded)
                } else {
                    let base = doc! { "_goodfetch_delivery_id": &item.delivery_id };
                    let guarded = doc! {
                        "_goodfetch_delivery_id": &item.delivery_id,
                        "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
                    };
                    (base, guarded)
                };
                let opts = ReplaceOptions::builder().upsert(true).build();
                let res = replace_one_opt(
                    collection,
                    guarded_filter,
                    item.document.clone(),
                    opts,
                    session.as_deref_mut(),
                )
                .await;
                self.check_key_epoch_conflict(
                    res,
                    collection,
                    conflict_filter,
                    &params.run_id,
                    params.run_epoch,
                    session,
                )
                .await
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
                        .map_err(|err| self.map_step_err(&err, in_tx))?
                    && let Some(superseded) =
                        is_superseded_by_doc(&existing, &params.run_id, params.run_epoch)
                {
                    return Ok(Some(superseded));
                }
                let close_filter =
                    history_close_filter(&params.dataset, key, &params.run_id, run_epoch_i64);
                let close_update = doc! {
                    "$set": { "_goodfetch_valid_to": &item.committed_at },
                    "$unset": { "_goodfetch_open": "" },
                };
                update_many_opt(
                    collection,
                    close_filter,
                    close_update,
                    session.as_deref_mut(),
                )
                .await
                .map_err(|err| self.map_step_err(&err, in_tx))?;

                let mut version_doc = item.document.clone();
                version_doc.insert("_goodfetch_valid_from", &item.committed_at);
                version_doc.insert("_goodfetch_valid_to", Bson::Null);
                version_doc.insert("_goodfetch_open", true);
                let res = insert_one_opt(collection, version_doc, session.as_deref_mut()).await;
                self.check_key_epoch_conflict(
                    res,
                    collection,
                    open_filter,
                    &params.run_id,
                    params.run_epoch,
                    session,
                )
                .await
            }
        }
    }

    async fn check_epoch_conflict<T>(
        &self,
        res: mongodb::error::Result<T>,
        collection: &Collection<Document>,
        delivery_id: &str,
        run_id: &str,
        run_epoch: u64,
        session: Option<&mut ClientSession>,
    ) -> Result<Option<u64>, DeliveryStepError> {
        let Err(err) = res else {
            return Ok(None);
        };
        let in_tx = session.is_some();
        if is_duplicate_key(&err) {
            let existing = find_one_opt(
                collection,
                doc! { "_goodfetch_delivery_id": delivery_id },
                session,
            )
            .await
            .map_err(|e| self.map_step_err(&e, in_tx))?;
            if let Some(existing) = existing {
                if let Some(superseded) = is_superseded_by_doc(&existing, run_id, run_epoch) {
                    return Ok(Some(superseded));
                }
                if existing
                    .get_str("_goodfetch_run_id")
                    .is_ok_and(|id| id == run_id)
                    && read_u64_field(&existing, "_goodfetch_run_epoch") == Some(run_epoch)
                {
                    return Ok(None);
                }
            } else if in_tx {
                return Err(DeliveryStepError::RetryTransaction(
                    "delivery_id conflict not visible in current transaction snapshot".to_owned(),
                ));
            }
        }
        Err(self.map_step_err(&err, in_tx))
    }

    async fn check_key_epoch_conflict<T>(
        &self,
        res: mongodb::error::Result<T>,
        collection: &Collection<Document>,
        key_filter: Document,
        run_id: &str,
        run_epoch: u64,
        session: Option<&mut ClientSession>,
    ) -> Result<Option<u64>, DeliveryStepError> {
        let Err(err) = res else {
            return Ok(None);
        };
        let in_tx = session.is_some();
        if is_duplicate_key(&err) {
            let existing = find_one_opt(collection, key_filter, session)
                .await
                .map_err(|e| self.map_step_err(&e, in_tx))?;
            if let Some(existing) = existing {
                if let Some(superseded) = is_superseded_by_doc(&existing, run_id, run_epoch) {
                    return Ok(Some(superseded));
                }
            } else if in_tx {
                return Err(DeliveryStepError::RetryTransaction(
                    "key conflict not visible in current transaction snapshot".to_owned(),
                ));
            }
        }
        Err(self.map_step_err(&err, in_tx))
    }

    fn write_collection_name(&self, mode: WriteMode) -> String {
        if mode == WriteMode::Replace {
            staging_collection_name(&self.config.target)
        } else {
            self.config.target.clone()
        }
    }

    fn map_err(&self, err: &mongodb::error::Error) -> MongoSinkError {
        MongoSinkError::from_mongo(err, Some(self.config.uri.expose_secret().trim()))
    }

    fn map_step_err(&self, err: &mongodb::error::Error, in_tx: bool) -> DeliveryStepError {
        if in_tx && is_transient_transaction_error(err) {
            DeliveryStepError::RetryTransaction(self.map_err(err).to_string())
        } else {
            DeliveryStepError::Sink(self.map_err(err))
        }
    }

    fn fence_retry_or_transient(&self, in_tx: bool, reason: &str) -> DeliveryStepError {
        let _ = self;
        if in_tx {
            DeliveryStepError::RetryTransaction(reason.to_owned())
        } else {
            DeliveryStepError::Sink(MongoSinkError::new(SinkFailureKind::Transient, reason))
        }
    }
}

fn check_finish_fence_precondition(
    fence: Option<Document>,
    run_epoch: u64,
) -> Result<Document, SinkPluginFinishResult> {
    let Some(fence_doc) = fence else {
        return Err(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        });
    };
    let stored_epoch = read_u64_field(&fence_doc, "run_epoch").unwrap_or(0);
    if stored_epoch > run_epoch {
        return Err(SinkPluginFinishResult {
            delivered: false,
            superseded_run_epoch: Some(stored_epoch),
        });
    }
    let swapped_epoch = read_u64_field(&fence_doc, "swapped_epoch").unwrap_or(0);
    if swapped_epoch >= run_epoch {
        return Err(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        });
    }
    if fence_doc.get_str("write_mode").unwrap_or("append") != "replace" {
        return Err(SinkPluginFinishResult {
            delivered: true,
            superseded_run_epoch: None,
        });
    }
    Ok(fence_doc)
}

fn superseded_deliver(run_epoch: u64) -> SinkPluginDeliverResult {
    SinkPluginDeliverResult {
        delivered: false,
        superseded_run_epoch: Some(run_epoch),
        rejected: Vec::new(),
    }
}

/// Returns `Some(existing_epoch)` if and only if `doc` belongs to the SAME
/// `run_id` and carries a strictly higher `_goodfetch_run_epoch` than
/// `run_epoch`. Documents written by a different Run never supersede this Run.
#[must_use]
pub(crate) fn is_superseded_by_doc(doc: &Document, run_id: &str, run_epoch: u64) -> Option<u64> {
    let doc_run_id = doc.get_str("_goodfetch_run_id").ok()?;
    if doc_run_id != run_id {
        return None;
    }
    let existing_epoch = read_u64_field(doc, "_goodfetch_run_epoch").unwrap_or(0);
    (existing_epoch > run_epoch).then_some(existing_epoch)
}

fn delivery_id_index_model() -> IndexModel {
    IndexModel::builder()
        .keys(doc! { "_goodfetch_delivery_id": 1 })
        .options(
            IndexOptions::builder()
                .unique(true)
                .partial_filter_expression(doc! {
                    "_goodfetch_delivery_id": { "$type": "string" }
                })
                .build(),
        )
        .build()
}

fn mode_index_models(mode: WriteMode) -> Vec<IndexModel> {
    match mode {
        WriteMode::Upsert | WriteMode::InsertOnly => vec![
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
        ],
        WriteMode::Replace => vec![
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
        ],
        WriteMode::History => vec![
            IndexModel::builder()
                .keys(doc! {
                    "_goodfetch_dataset": 1,
                    "_goodfetch_key": 1,
                    "_goodfetch_valid_to": 1,
                })
                .build(),
            IndexModel::builder()
                .keys(doc! {
                    "_goodfetch_dataset": 1,
                    "_goodfetch_key": 1,
                })
                .options(
                    IndexOptions::builder()
                        .unique(true)
                        .name(Some("goodfetch_history_open_unique".to_owned()))
                        .partial_filter_expression(doc! {
                            "_goodfetch_key": { "$type": "string" },
                            "_goodfetch_open": true,
                        })
                        .build(),
                )
                .build(),
        ],
        WriteMode::Append => Vec::new(),
    }
}

fn upsert_guarded_filter(dataset: &str, key: &str, run_id: &str, run_epoch_i64: i64) -> Document {
    doc! {
        "_goodfetch_dataset": dataset,
        "_goodfetch_key": key,
        "$or": [
            { "_goodfetch_run_id": { "$ne": run_id } },
            { "_goodfetch_run_epoch": { "$lte": run_epoch_i64 } },
            { "_goodfetch_run_epoch": { "$exists": false } },
        ],
    }
}

fn replace_guarded_key_filter(
    run_id: &str,
    dataset: &str,
    key: &str,
    run_epoch_i64: i64,
) -> Document {
    doc! {
        "_goodfetch_run_id": run_id,
        "_goodfetch_dataset": dataset,
        "_goodfetch_key": key,
        "_goodfetch_run_epoch": { "$lte": run_epoch_i64 },
    }
}

fn history_close_filter(dataset: &str, key: &str, run_id: &str, run_epoch_i64: i64) -> Document {
    doc! {
        "_goodfetch_dataset": dataset,
        "_goodfetch_key": key,
        "_goodfetch_valid_to": Bson::Null,
        "$or": [
            { "_goodfetch_run_id": { "$ne": run_id } },
            { "_goodfetch_run_epoch": { "$lte": run_epoch_i64 } },
            { "_goodfetch_run_epoch": { "$exists": false } },
        ],
    }
}

fn history_reopen_open_filter(dataset: &str, key: &str) -> Document {
    doc! {
        "_goodfetch_dataset": dataset,
        "_goodfetch_key": key,
        "$or": [
            { "_goodfetch_open": true },
            { "_goodfetch_valid_to": Bson::Null },
        ],
    }
}

fn history_reopen_sort_doc() -> Document {
    doc! {
        "_goodfetch_valid_to": -1,
        "_goodfetch_valid_from": -1,
        "_goodfetch_record_number": -1,
        "_goodfetch_delivery_id": -1,
    }
}

fn encode_history_reopen_pending(keys: &BTreeSet<(String, String)>) -> Vec<Document> {
    keys.iter()
        .map(|(dataset, key)| doc! { "dataset": dataset, "key": key })
        .collect()
}

fn read_history_reopen_pending(doc: &Document) -> Vec<(String, String)> {
    let Ok(arr) = doc.get_array("history_reopen_pending") else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let entry = item.as_document()?;
            let dataset = entry.get_str("dataset").ok()?;
            let key = entry.get_str("key").ok()?;
            Some((dataset.to_owned(), key.to_owned()))
        })
        .collect()
}

async fn commit_with_retry(session: &mut ClientSession) -> mongodb::error::Result<()> {
    for attempt in 0..MAX_TX_RETRIES {
        match session.commit_transaction().await {
            Ok(()) => return Ok(()),
            Err(err)
                if is_unknown_transaction_commit_result(&err) && attempt + 1 < MAX_TX_RETRIES => {}
            Err(err) => return Err(err),
        }
    }
    session.commit_transaction().await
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

async fn find_one_sorted_id_opt(
    collection: &Collection<Document>,
    filter: Document,
    sort: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<Option<Document>> {
    let projection = doc! { "_id": 1 };
    match session {
        Some(sess) => {
            collection
                .find_one(filter)
                .sort(sort)
                .projection(projection)
                .session(sess)
                .await
        }
        None => {
            collection
                .find_one(filter)
                .sort(sort)
                .projection(projection)
                .await
        }
    }
}

async fn insert_one_opt(
    collection: &Collection<Document>,
    doc_item: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::InsertOneResult> {
    match session {
        Some(sess) => collection.insert_one(doc_item).session(sess).await,
        None => collection.insert_one(doc_item).await,
    }
}

async fn update_one_opt(
    collection: &Collection<Document>,
    filter: Document,
    update: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::UpdateResult> {
    match session {
        Some(sess) => collection.update_one(filter, update).session(sess).await,
        None => collection.update_one(filter, update).await,
    }
}

async fn update_one_with_opts(
    collection: &Collection<Document>,
    filter: Document,
    update: Document,
    opts: UpdateOptions,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::UpdateResult> {
    match session {
        Some(sess) => {
            collection
                .update_one(filter, update)
                .with_options(opts)
                .session(sess)
                .await
        }
        None => {
            collection
                .update_one(filter, update)
                .with_options(opts)
                .await
        }
    }
}

async fn replace_one_opt(
    collection: &Collection<Document>,
    filter: Document,
    replacement: Document,
    opts: ReplaceOptions,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::UpdateResult> {
    match session {
        Some(sess) => {
            collection
                .replace_one(filter, replacement)
                .with_options(opts)
                .session(sess)
                .await
        }
        None => {
            collection
                .replace_one(filter, replacement)
                .with_options(opts)
                .await
        }
    }
}

async fn update_many_opt(
    collection: &Collection<Document>,
    filter: Document,
    update: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::UpdateResult> {
    match session {
        Some(sess) => collection.update_many(filter, update).session(sess).await,
        None => collection.update_many(filter, update).await,
    }
}

async fn delete_many_opt(
    collection: &Collection<Document>,
    filter: Document,
    session: Option<&mut ClientSession>,
) -> mongodb::error::Result<mongodb::results::DeleteResult> {
    match session {
        Some(sess) => collection.delete_many(filter).session(sess).await,
        None => collection.delete_many(filter).await,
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

/// Validates and converts every Record in `params` into a [`PreparedRecord`],
/// collecting any rejected records without performing partial writes.
fn prepare_batch(
    params: &SinkPluginDeliverParams,
) -> (Vec<PreparedRecord>, Vec<SinkPluginRejectedRecord>) {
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
    (prepared, rejected)
}

/// Benchmark entrypoint that exercises the same batch preparation path as
/// [`MongoBackend::deliver`] and serializes every prepared [`Document`] to
/// BSON bytes.
///
/// # Errors
///
/// Returns the first validation or BSON conversion error message.
#[doc(hidden)]
pub fn prepare_batch_documents(params: &SinkPluginDeliverParams) -> Result<(usize, usize), String> {
    let (prepared, rejected) = prepare_batch(params);
    if let Some(first) = rejected.into_iter().next() {
        return Err(first.reason);
    }
    let mut total_bson_bytes = 0_usize;
    for item in &prepared {
        total_bson_bytes += item
            .document
            .to_vec()
            .map_err(|err| format!("BSON serialization failed: {err}"))?
            .len();
    }
    Ok((prepared.len(), total_bson_bytes))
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

const fn write_mode_index(mode: WriteMode) -> usize {
    match mode {
        WriteMode::Append => 0,
        WriteMode::Upsert => 1,
        WriteMode::InsertOnly => 2,
        WriteMode::Replace => 3,
        WriteMode::History => 4,
    }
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
    doc.get(field).and_then(bson_to_u64)
}

fn bson_to_u64(value: &Bson) -> Option<u64> {
    match value {
        Bson::Int64(v) => u64::try_from(*v).ok(),
        Bson::Int32(v) => u64::try_from(*v).ok(),
        _ => None,
    }
}

/// Encodes an arbitrary UTF-8 dataset name into a MongoDB-safe flat document
/// field key (`d_<hex>`) containing neither `.` nor `$`, enabling atomic
/// per-dataset `$max` watermark updates without whole-document clobbering.
#[must_use]
pub(crate) fn encode_watermark_key(dataset: &str) -> String {
    let mut out = String::with_capacity(WATERMARK_KEY_PREFIX.len() + dataset.len() * 2);
    out.push_str(WATERMARK_KEY_PREFIX);
    for byte in dataset.as_bytes() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes a key produced by [`encode_watermark_key`] back to its exact UTF-8
/// dataset name.
#[must_use]
pub(crate) fn decode_watermark_key(encoded: &str) -> Option<String> {
    let hex = encoded.strip_prefix(WATERMARK_KEY_PREFIX)?;
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for chunk in chunks {
        let pair = std::str::from_utf8(chunk).ok()?;
        let val = u8::from_str_radix(pair, 16).ok()?;
        bytes.push(val);
    }
    String::from_utf8(bytes).ok()
}

fn read_watermarks_from_doc(doc: &Document) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    let Ok(wm_doc) = doc.get_document("watermarks") else {
        return map;
    };
    for (encoded_key, val) in wm_doc {
        if let Some(dataset) = decode_watermark_key(encoded_key)
            && let Some(number) = bson_to_u64(val)
        {
            map.insert(dataset, number);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use goodfetch_protocol::foxhound::sink::{
        GuaranteeClass, SinkPluginDeliverParams, SinkPluginRecord, WriteMode,
    };
    use mongodb::bson::{Bson, Document, doc};
    use serde_json::json;

    use super::{
        classify_topology, decode_watermark_key, delivery_id_index_model,
        encode_history_reopen_pending, encode_watermark_key, history_close_filter,
        history_reopen_open_filter, history_reopen_sort_doc, is_superseded_by_doc, json_to_bson,
        mode_index_models, prepare_record, read_history_reopen_pending, read_watermarks_from_doc,
        replace_guarded_key_filter, upsert_guarded_filter,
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
    fn watermarks_map_round_trips_with_dotted_dollar_and_unicode_dataset_names() {
        let map = BTreeMap::from([
            ("products.v2".to_owned(), 42_u64),
            ("$special".to_owned(), 7_u64),
            ("日本語.items".to_owned(), 99_u64),
        ]);
        let mut wm_doc = Document::new();
        for (dataset, number) in &map {
            let key = encode_watermark_key(dataset);
            assert!(
                !key.contains('.'),
                "encoded key must not contain dot: {key}"
            );
            assert!(
                !key.starts_with('$'),
                "encoded key must not start with $: {key}"
            );
            assert_eq!(
                decode_watermark_key(&key).as_deref(),
                Some(dataset.as_str())
            );
            wm_doc.insert(key, i64::try_from(*number).unwrap());
        }
        let holder = doc! { "watermarks": wm_doc };
        assert_eq!(read_watermarks_from_doc(&holder), map);
    }

    #[test]
    fn supersession_check_is_strictly_scoped_to_same_run_id() {
        let doc_run1_e2 = doc! {
            "_goodfetch_run_id": "run-1",
            "_goodfetch_run_epoch": 2_i64,
        };
        // Same run at lower epoch is superseded.
        assert_eq!(is_superseded_by_doc(&doc_run1_e2, "run-1", 1), Some(2));
        // Same run at equal or higher epoch is not superseded.
        assert_eq!(is_superseded_by_doc(&doc_run1_e2, "run-1", 2), None);
        assert_eq!(is_superseded_by_doc(&doc_run1_e2, "run-1", 3), None);
        // Different run starting at epoch 1 is NEVER superseded by run-1's epoch 2.
        assert_eq!(is_superseded_by_doc(&doc_run1_e2, "run-2", 1), None);
    }

    #[test]
    fn delivery_id_and_history_indexes_use_partial_unique_filters() {
        let deliv_idx = delivery_id_index_model();
        let deliv_opts = deliv_idx.options.expect("delivery_id options");
        assert_eq!(deliv_opts.unique, Some(true));
        assert_eq!(
            deliv_opts.partial_filter_expression,
            Some(doc! { "_goodfetch_delivery_id": { "$type": "string" } })
        );

        let hist_models = mode_index_models(WriteMode::History);
        let open_idx = hist_models
            .iter()
            .find(|m| {
                m.options.as_ref().and_then(|o| o.name.as_deref())
                    == Some("goodfetch_history_open_unique")
            })
            .expect("history partial unique open-version index");
        let open_opts = open_idx.options.as_ref().unwrap();
        assert_eq!(open_opts.unique, Some(true));
        assert_eq!(
            open_opts.partial_filter_expression,
            Some(doc! {
                "_goodfetch_key": { "$type": "string" },
                "_goodfetch_open": true,
            })
        );
    }

    #[test]
    fn guarded_filters_scope_epoch_checks_to_run_id_and_guard_replace() {
        let upsert = upsert_guarded_filter("ds", "[\"A1\"]", "run-2", 1);
        assert_eq!(
            upsert,
            doc! {
                "_goodfetch_dataset": "ds",
                "_goodfetch_key": "[\"A1\"]",
                "$or": [
                    { "_goodfetch_run_id": { "$ne": "run-2" } },
                    { "_goodfetch_run_epoch": { "$lte": 1_i64 } },
                    { "_goodfetch_run_epoch": { "$exists": false } },
                ],
            }
        );

        let replace = replace_guarded_key_filter("run-1", "ds", "[\"A1\"]", 1);
        assert_eq!(
            replace,
            doc! {
                "_goodfetch_run_id": "run-1",
                "_goodfetch_dataset": "ds",
                "_goodfetch_key": "[\"A1\"]",
                "_goodfetch_run_epoch": { "$lte": 1_i64 },
            }
        );

        let history = history_close_filter("ds", "[\"A1\"]", "run-2", 1);
        assert_eq!(
            history,
            doc! {
                "_goodfetch_dataset": "ds",
                "_goodfetch_key": "[\"A1\"]",
                "_goodfetch_valid_to": Bson::Null,
                "$or": [
                    { "_goodfetch_run_id": { "$ne": "run-2" } },
                    { "_goodfetch_run_epoch": { "$lte": 1_i64 } },
                    { "_goodfetch_run_epoch": { "$exists": false } },
                ],
            }
        );
    }

    #[test]
    fn history_reopen_helpers_encode_pending_keys_and_open_order() {
        let keys = BTreeSet::from([
            ("products".to_owned(), "[\"k1\"]".to_owned()),
            ("reviews".to_owned(), "[\"r1\"]".to_owned()),
        ]);
        let encoded = encode_history_reopen_pending(&keys);
        let holder = doc! { "history_reopen_pending": encoded };
        assert_eq!(
            read_history_reopen_pending(&holder),
            vec![
                ("products".to_owned(), "[\"k1\"]".to_owned()),
                ("reviews".to_owned(), "[\"r1\"]".to_owned()),
            ]
        );
        assert_eq!(
            history_reopen_open_filter("products", "[\"k1\"]"),
            doc! {
                "_goodfetch_dataset": "products",
                "_goodfetch_key": "[\"k1\"]",
                "$or": [
                    { "_goodfetch_open": true },
                    { "_goodfetch_valid_to": Bson::Null },
                ],
            }
        );
        assert_eq!(
            history_reopen_sort_doc(),
            doc! {
                "_goodfetch_valid_to": -1,
                "_goodfetch_valid_from": -1,
                "_goodfetch_record_number": -1,
                "_goodfetch_delivery_id": -1,
            }
        );
    }
}
