//! Foxhound's Sinks: how a crawl's committed Records reach a system outside
//! the engine (ADR 0026). The delivery contract says what every Sink is
//! given and answers, the delivery driver holds what every Sink shares
//! (ADR 0129: order by record number per Dataset, the delivery ID and run
//! epoch of ADR 0008, the retry schedule and what each failure leads to),
//! and each Sink fills only the primitives `probe`, `write`, and `finish`,
//! returning [`Failure`] directly (ADR 0127); the driver also gives each Record
//! its key under a keyed write mode (ADR 0103). The in-binary SQLite Sink is
//! the first, in every
//! write mode. [`Sinks`] is the crate's composition value, which the
//! crawl's Run asks to check its `sinks` at the start, to probe them
//! against its `crawl.min_sink_guarantee`, to deliver to them while it goes
//! and to finish them at its end; [`contribution`] answers `sink.probe`.

mod bridge;
mod contract;
pub mod dead_letters;
mod driver;
mod duckdb_sink;
mod files;
mod ftp;
mod guarantee;
mod mysql;
mod object_store_sink;
mod plugin_sink;
mod postgres;
pub mod report;
mod row_store;
mod run;
mod schedule;
pub mod schema;
mod sftp;
mod sink_process;
mod smtp_sink;
mod sqlite;
mod sync;
mod throughput;
mod webhook;

pub use bridge::{
    BridgeProtocol, BridgeSink, BridgeSinkConfig, BridgeSinkError, ContainerRuntime, HostOs,
    ImageRef, PartyText, RuntimeFailure, RuntimeKind, admit_bridge_sink, fuzz_bridge_messages,
    parse_bridge_image, release_bridge_config,
};
pub use contract::{
    Batch, Delivered, DeliveryId, Failure, FailureKind, GuaranteeClass, Primitives, Probe,
    ProbeOutcome, RunCopy, Written,
};
pub use driver::{DeliverySideEffects, Driver, RedeliverOutcome, RetryOutcome, Status};
pub use duckdb_sink::{
    DEFAULT_DUCKDB_TARGET, DuckDbDialect, DuckDbError, DuckDbSink, map_duckdb_error,
};
pub use files::{
    CONTINUOUS_DEFAULT_ROTATE_AFTER, CONTINUOUS_DEFAULT_ROTATE_SIZE, DEFAULT_MAX_AGE,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_RECORDS, FileDestination, FileProbe, FilesConfig, FilesError,
    FilesSink, ParsedPartKey, PutOutcome, format_part_key, parse_part_key, part_extension,
};
pub use ftp::{FtpDestination, FtpSinkError, map_ftp_error};
pub use guarantee::{meets, require};
pub use mysql::{DEFAULT_MYSQL_TARGET, MySqlDialect, MySqlError, MySqlSink, map_mysql_error};
pub use object_store_sink::{ObjectStoreBackend, ObjectStoreDestination, ObjectStoreError};
pub use plugin_sink::{PluginSink, PluginSinkError, SinkAccounts, map_plugin_failure};
pub use postgres::{
    DEFAULT_POSTGRES_TARGET, PostgresDialect, PostgresError, PostgresSink, map_postgres_error,
};
pub use report::{SinkReportPart, SinkStateRow};
pub use row_store::{
    ReplaceOutcome, RowStoreConfig, RowStoreDialect, RowStoreSink, conflict_key_digest,
};
pub use run::{Delivery, DeliveryHost, ProbedDelivery, Sinks, contribution};
pub use schedule::{
    PAUSE_AFTER, PauseReason, RetryDecision, RetryState, SCHEDULE, SinkNotification,
    SinkNotificationEvent, next_retry,
};
pub use sftp::{SftpDestination, SftpError, map_sftp_error};
pub use sink_process::{
    CachedSinkProcess, ENGINE_VERSION, ENV_DATABASE, ENV_DESTINATION, ENV_PROCESS_DIR, ENV_TARGET,
    Sha256Digest, SinkProcessCache, SinkProcessError, SinkProcessLaunch, SinkProcessSink,
    SinkProcessSpec, default_search_dirs, first_party_sink_process, map_sink_process_failure,
};
pub use smtp_sink::{SmtpError, SmtpSink, map_smtp_error};
pub use sqlite::{SqliteDialect, SqliteError, SqliteSink};
pub use throughput::{
    AdaptiveConcurrency, BatchPolicy, DEFAULT_WRITE_TIMEOUT, Preset, RateLimit, Throughput,
    TokenBucket, write_bounded,
};
pub use webhook::{DEFAULT_MAX_BATCH_BYTES, WebhookConfig, WebhookError, WebhookSink};
