//! Independent comparison witness evaluators for Spec `#4745` (`#4775`-`#4779`, `#4883`).
//!
//! Each submodule owns one independent witness boundary so extraction snapshot
//! drains, raw visit logs, TypeScript handler records, rendered lifetime
//! evidence, Collie action outcomes, and Proving ground site-ledger reports
//! stay isolated and independently testable.

pub mod action;
pub mod antibot_w8;
pub(crate) mod browser;
pub mod handled;
pub mod raw_visit;
pub mod rendered;
pub mod site_ledger;
pub mod snapshot;
pub(crate) mod traffic;
