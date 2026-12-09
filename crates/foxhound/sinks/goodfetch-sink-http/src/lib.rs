//! `goodfetch-sink-http`: shared runtime for first-party HTTP/SaaS Sink
//! processes (`google_drive`, `google_sheets`, `dropbox`, `onedrive`, `box`,
//! `airtable`, `notion`; ADRs 0026, 0033, 0067, 0087, 0127; issue 1187).
//!
//! Provides:
//! - [`error`]: single ADR 0127 HTTP/provider failure translation boundary with
//!   secret redaction, `Retry-After` parsing, and `Unrecognized` warn logging.
//! - [`config`]: boundary parsing for JSON/OAuth and URI destination configs,
//!   Files-mode and schema env vars, and rustls `reqwest::Client` construction.
//! - [`protocol`]: ADR 0033 newline-delimited JSON-RPC 2.0 server over stdio
//!   with `GOODFETCH_PLUGIN_COOKIE` verification, `MAX_LINE_BYTES` framing, and
//!   concurrent `$/ping` + active `$/cancel` handling.
//! - [`files`]: shared Files-mode Export part buffering, rolling, deterministic
//!   part keys, and epoch-fencing orchestration for file-holding destinations.
//! - [`table`]: shared system-column, key serialization, and schema-contract
//!   helpers for table and notes destinations.

pub mod config;
pub mod error;
pub mod files;
pub mod protocol;
pub mod table;
