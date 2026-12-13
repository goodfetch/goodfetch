//! Library surface of `goodfetch-plugin-sink-mongodb`, exposing its BSON
//! document preparation and ADR 0033 JSON-RPC protocol loop for its executable
//! and benchmark suites (ADR 0026; Spec #4663 / Ticket #4705).

pub mod error;
pub mod mongo;
pub mod protocol;
