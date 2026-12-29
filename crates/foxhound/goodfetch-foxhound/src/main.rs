//! Foxhound's executable, `goodfetch-foxhound` (ADR 0090): Collie's
//! executable entry, given Foxhound's composition, a list that starts from
//! Collie's (ADR 0087).

use std::process::ExitCode;

// Foxhound's executable entry intentionally mirrors Collie's `main.rs` bootstrap
// with Foxhound's own composition and command tables (ADRs 0087 and 0090).
// jscpd:ignore-start
use goodfetch_collie::executable::{BuildInfo, Start, main_with_inherited_environment as start};
use goodfetch_engine::heap::Counting;
use goodfetch_protocol::catalog::Product;

// mimalloc, counted, so that `daemon.status` answers the live heap (#1734).
#[global_allocator]
static ALLOCATOR: Counting<mimalloc::MiMalloc> = Counting::new(mimalloc::MiMalloc);

/// Compile-time `BuildInfo` JSON payload emitted by `build.rs` (spec #4660).
const BUILD_INFO: BuildInfo =
    BuildInfo::from_json(include_str!(concat!(env!("OUT_DIR"), "/build_info.json")));

#[expect(
    clippy::disallowed_methods,
    reason = "main is the one place that reads the environment (ADR 0059)"
)]
fn main() -> ExitCode {
    start(&Start {
        product: Product::Foxhound,
        version: env!("CARGO_PKG_VERSION"),
        // A release build records its release date; any other build has
        // none, and never prints the age notice (ADR 0030).
        release_date: option_env!("GOODFETCH_RELEASE_DATE"),
        build_info: BUILD_INFO,
        composition: goodfetch_foxhound::executable_composition,
        commands: goodfetch_foxhound::executable::COMMANDS,
        skills: goodfetch_foxhound::executable::SKILLS,
        starters: goodfetch_foxhound::executable::STARTERS,
        deploy_templates: goodfetch_foxhound::executable::DEPLOY_TEMPLATES,
        plugin_suites: goodfetch_foxhound::executable::PLUGIN_SUITES,
        arguments: std::env::args_os().collect(),
        environment: std::env::vars_os().collect(),
    })
}
// jscpd:ignore-end
