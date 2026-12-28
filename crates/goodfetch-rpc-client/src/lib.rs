//! Shared bounded JSON-RPC client transport primitives, local deadline horizon,
//! and single-hop `run_moved` redirect orchestrator for `goodfetch-collie-client`
//! and `goodfetch-mcp` (ADRs 0038, 0055, and 0080).

pub mod call_bounds;
pub mod deadline;
pub mod error;
pub mod in_flight;
pub mod redirect;
mod sync;
pub mod wire;
pub mod write_queue;
