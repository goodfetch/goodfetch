//! Foxhound's own commands (ADRs 0087, 0090 and 0099): the commands its
//! executable writes by hand among those Collie's executable generates from
//! Foxhound's catalog, which [`COMMANDS`] passes to Collie's executable
//! entry. `crawl start <url>…` builds the code-free crawl's `extraction` and
//! seeds from its flags and follows its Run under `--follow`
//! ([`crawl_start`]); `run export <run> <dataset> --out <path|->` writes the
//! Export's file ([`run_export`]); `dataset erase --run-id <run> --dataset
//! <dataset>` asks a person before it erases a Dataset, the only command of
//! an operation the catalog keeps off every generated surface
//! ([`dataset_erase`]). They live
//! in Foxhound's crate, so the crate both Products link names no Foxhound
//! type for them (ADR 0087).

use clap::Command;
use goodfetch_collie::executable::catalog_commands::{
    self, OwnCommand, OwnCommands, StandaloneCommand,
};
use goodfetch_collie::executable::{
    DeployFile, DeployTemplates, EmbeddedPluginSuite, PluginSuites, SkillFile, Skills, Starters,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::deploy::DeployTarget;

mod auth;
mod batch;
mod crawl_start;
mod dataset_erase;
mod erase;
mod input;
mod map;
mod read;
mod run_erase;
mod run_export;
mod sink_deliver;
mod standalone;

/// Foxhound's executable's own commands, which its `main` passes to
/// Collie's executable entry.
pub const COMMANDS: OwnCommands = OwnCommands {
    commands: OWN,
    standalone: STANDALONE,
    members,
    answers: &[],
};

/// The agent skills Foxhound's executable carries, its renderings of
/// `skills/`, which its `main` passes to Collie's executable entry for
/// `skill install`.
pub const SKILLS: Skills = Skills::new(&include!("../generated/skills.rs"));

/// The starters Foxhound's executable carries, which its `main` passes to
/// Collie's executable entry for `init`: Collie's, which Foxhound offers
/// unchanged; its own `crawl` and `extract` join with issue 1520.
pub const STARTERS: Starters = Starters::COLLIE;

/// The deployment templates Foxhound's executable carries, which its `main`
/// passes to Collie's executable entry for `init --deploy`.
pub const DEPLOY_TEMPLATES: DeployTemplates = include!("../generated/deploy.rs");

/// The zstd-compressed Plugin conformance suites Foxhound's executable carries,
/// which its `main` passes to Collie's executable entry for `plugin test`
/// (ADRs 0033, 0057, 0087 and 0094; issue 212).
pub const PLUGIN_SUITES: PluginSuites = include!("../generated/plugin_suites.rs");

/// The commands Foxhound's executable writes by hand.
const OWN: &[OwnCommand] = &[
    batch::COMMAND,
    crawl_start::COMMAND,
    map::COMMAND,
    read::COMMAND,
    run_export::COMMAND,
    run_export::STATIC_COMMAND,
    dataset_erase::COMMAND,
    run_erase::COMMAND,
    sink_deliver::COMMAND,
];

/// Top-level hand-written commands that only Foxhound carries.
const STANDALONE: &[StandaloneCommand] = &[auth::COMMAND, map::STANDALONE, read::STANDALONE];

/// The commands of the generated group `group` of Foxhound's executable.
fn members(group: Command) -> Command {
    catalog_commands::members(group, Product::Foxhound, OWN)
}

#[cfg(test)]
mod tests;
