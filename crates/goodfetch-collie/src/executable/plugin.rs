//! `plugin add` (ADRs 0033 and 0099): installing a Plugin and pinning it in
//! the Plugin lockfile is a person's answer, so the CLI offers it as a
//! prompt only, never as a command generated from the catalog. It asks at
//! the terminal and calls `plugin.add` only when the person answers yes,
//! with the project configuration found from the working folder upward,
//! beside which the lockfile goes. It then prints, once, each permission
//! the Plugin's manifest declares with its limits, and asks the person to
//! approve the Plugin and those permissions; a yes calls `plugin.add` again
//! with `approve`, which writes them in the Operator policy, or prints the
//! entry to add to a policy managed elsewhere (issue 900). Under `--json`, or when stdin is no
//! terminal, as under a script, an agent or CI, it is refused with
//! `person_required` before any engine call.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use goodfetch_engine::run::local_settings_error;
use goodfetch_engine::settings::{SettingsError, find_project, project_settings};
use goodfetch_engine::{CallError, Dependencies, Engine};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::plugin::add::{PLUGIN_ADD, PluginAddParams, PluginAdded, PluginApproval};
use goodfetch_protocol::plugin::index::{
    PLUGIN_INDEX_IMPORT, PluginIndex, PluginIndexImportParams, PluginIndexImported, SignedBundle,
};
use goodfetch_protocol::plugin::manage::{
    PLUGIN_REMOVE, PluginApprovalsRemoval, PluginRemoveParams, PluginRemoved,
};
use goodfetch_protocol::plugin::setup::{
    PLUGIN_SETUP, PluginSetupComponent, PluginSetupParams, PluginSetupResult,
};
use goodfetch_protocol::plugin::update::{PLUGIN_UPDATE, PluginUpdateParams, PluginUpdated};
use goodfetch_protocol::settings::ProjectSettings;

use super::catalog_commands::{Joined, Joining};
use super::certs::forked;
use super::daemon::Machine;
use super::engine_choice::{EngineChoice, EngineFlags};
use super::exit_codes;
use super::operation::run_operation;
use super::output::{self, Human};
use super::plugin_test;
use super::prompts::Prompt;
use crate::plugin_suites::PluginSuites;

/// The prompt that installs and pins a Plugin.
const ADD: Prompt = Prompt {
    operation: &PLUGIN_ADD,
    elsewhere: None,
};

/// The prompt that imports a signed Plugin index offline.
const INDEX_IMPORT: Prompt = Prompt {
    operation: &PLUGIN_INDEX_IMPORT,
    elsewhere: None,
};

/// The prompt that removes an installed Plugin.
const REMOVE: Prompt = Prompt {
    operation: &PLUGIN_REMOVE,
    elsewhere: None,
};

/// The prompt that updates an installed Plugin after showing its digest,
/// signer and permission diff.
const UPDATE: Prompt = Prompt {
    operation: &PLUGIN_UPDATE,
    elsewhere: None,
};

/// The prompt that verifies and installs the Linux `goodfetch-sandbox` helper
/// and its AppArmor profile (ADRs 0033, 0039 and 0099; issue 884).
const SETUP: Prompt = Prompt {
    operation: &PLUGIN_SETUP,
    elsewhere: None,
};

// The `plugin` group's commands: the catalog's `plugin` commands (such as
// `plugin search`), listed first, then its hand-written person-only commands.
// No doc comment: clap would make it the group's help.
#[derive(Subcommand)]
pub(super) enum PluginCommand {
    #[command(flatten)]
    Generated(Joining<OwnPluginCommand>),
    #[command(flatten)]
    Own(OwnPluginCommand),
}

// The `plugin` group's hand-written commands; no doc comment either.
#[derive(Subcommand)]
pub(super) enum OwnPluginCommand {
    /// Installs a Plugin from its OCI reference,
    /// `<registry>/<repository>@sha256:<hex>`, and pins its digest in the
    /// Plugin lockfile beside the project's configuration: a person's
    /// answer, asked at the terminal, and refused with `person_required`
    /// under `--json` or when stdin is no terminal.
    Add {
        /// The Plugin's OCI reference, pinned by its image index's digest.
        reference: String,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
    /// Manages the local signed Plugin index (for air-gapped hosts).
    Index {
        #[command(subcommand)]
        command: PluginIndexCommand,
    },
    /// Removes an installed Plugin from the Plugin store, its lockfile entry
    /// and its approvals in the Operator policy: a person's answer, asked at
    /// the terminal, and refused with `person_required` under `--json` or when
    /// stdin is no terminal.
    Remove {
        /// The name of the Plugin to remove.
        name: String,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
    /// Updates an installed Plugin to a new digest-pinned release after
    /// printing the new digest, signer and permission diff once: a person's
    /// answer, asked at the terminal, and refused with `person_required` under
    /// `--json` or when stdin is no terminal.
    Update {
        /// The target OCI reference (`<registry>/<repository>@sha256:<hex>`)
        /// or Plugin name listed in the Plugin index.
        reference: String,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
    /// Installs the host's attested confinement helper (`goodfetch-sandbox`
    /// and its AppArmor profile on Ubuntu 23.10+, or `goodfetch-filter-broker`
    /// and its Windows service on Windows) after verifying its Sigstore
    /// provenance attestation: a person's answer, asked at the terminal, and
    /// refused with `person_required` under `--json` or when stdin is no
    /// terminal.
    Setup {
        /// Path to the confinement helper executable (`goodfetch-sandbox` on
        /// Linux or `goodfetch-filter-broker.exe` on Windows) to verify and
        /// install.
        #[arg(long)]
        helper: PathBuf,
        /// Path to the Sigstore provenance attestation JSON for `--helper`.
        #[arg(long)]
        attestation: PathBuf,
        /// Optional path to a Linux AppArmor profile to verify and install
        /// alongside `goodfetch-sandbox`.
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Path to the Sigstore provenance attestation JSON for `--profile`.
        #[arg(long, requires = "profile")]
        profile_attestation: Option<PathBuf>,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
    /// Runs a Plugin kind's embedded conformance suite against a process Plugin
    /// and prints the conformance result document (ADRs 0033, 0043 and 0094).
    Test {
        /// Installed Plugin name in the Plugin store, or path to a local Plugin
        /// bundle folder or `goodfetch-plugin.json` manifest file.
        target: String,
        /// Plugin kind whose suite to run (inferred when the manifest declares
        /// a single kind).
        #[arg(long)]
        kind: Option<String>,
        /// Optional path where the conformance result document JSON is written.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Prints the conformance result document as JSON.
        #[arg(long)]
        json: bool,
        /// Optional extra arguments passed to the Plugin executable.
        #[arg(last = true)]
        arguments: Vec<String>,
    },
}

// The `plugin index` subcommands; no doc comment either.
#[derive(Subcommand)]
pub(super) enum PluginIndexCommand {
    /// Imports a fresh signed Plugin index verified offline against the
    /// bundled trust root: a person's answer, asked at the terminal, and
    /// refused with `person_required` under `--json` or when stdin is no
    /// terminal.
    Import {
        /// Path to the signed Plugin index JSON file.
        file: PathBuf,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
}

impl Joined for OwnPluginCommand {
    const NAMESPACE: &'static str = "plugin";
}

/// Runs the `plugin` command `command`.
pub(super) fn run(
    command: PluginCommand,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    suites: PluginSuites,
    human: &Human,
) -> ExitCode {
    match command {
        PluginCommand::Generated(joining) => {
            joining.call().run(engine, dependencies, machine, human)
        }
        PluginCommand::Own(OwnPluginCommand::Test {
            target,
            kind,
            out,
            json,
            arguments,
        }) => plugin_test::run(
            plugin_test::Options {
                target,
                kind,
                out,
                json,
                arguments,
            },
            dependencies,
            machine,
            suites,
            human,
        ),
        PluginCommand::Own(OwnPluginCommand::Add {
            reference,
            json,
            engine: flags,
        }) => {
            let warn = |text: &str| human.warning(text);
            let reach = EngineChoice::passing(flags.choice(), machine, &warn);
            add(engine, dependencies, &reach, reference, json, human)
        }
        PluginCommand::Own(OwnPluginCommand::Index {
            command:
                PluginIndexCommand::Import {
                    file,
                    json,
                    engine: flags,
                },
        }) => {
            let warn = |text: &str| human.warning(text);
            let reach = EngineChoice::passing(flags.choice(), machine, &warn);
            index_import(engine, dependencies, &reach, &file, json, human)
        }
        PluginCommand::Own(OwnPluginCommand::Remove {
            name,
            json,
            engine: flags,
        }) => {
            let warn = |text: &str| human.warning(text);
            let reach = EngineChoice::passing(flags.choice(), machine, &warn);
            remove(engine, dependencies, &reach, name, json, human)
        }
        PluginCommand::Own(OwnPluginCommand::Update {
            reference,
            json,
            engine: flags,
        }) => {
            let warn = |text: &str| human.warning(text);
            let reach = EngineChoice::passing(flags.choice(), machine, &warn);
            update(engine, dependencies, &reach, reference, json, human)
        }
        PluginCommand::Own(OwnPluginCommand::Setup {
            helper,
            attestation,
            profile,
            profile_attestation,
            json,
            engine: flags,
        }) => {
            let warn = |text: &str| human.warning(text);
            let reach = EngineChoice::passing(flags.choice(), machine, &warn);
            setup(
                engine,
                dependencies,
                &reach,
                &PluginSetupParams {
                    component: None,
                    helper: helper.display().to_string(),
                    attestation: attestation.display().to_string(),
                    profile: profile.map(|path| path.display().to_string()),
                    profile_attestation: profile_attestation.map(|path| path.display().to_string()),
                },
                json,
                human,
            )
        }
    }
}

/// Verifies and installs the host's attested confinement helper
/// (`goodfetch-sandbox` + AppArmor profile on Linux, or
/// `goodfetch-filter-broker` + `GoodfetchFilterBroker` Windows service on
/// Windows) after asking the person once at the terminal (ADRs 0033, 0039 and
/// 0099; issues 879 and 884).
fn setup(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    params: &PluginSetupParams,
    json: bool,
    human: &Human,
) -> ExitCode {
    if let Err(exit) = SETUP.person_present(json, human) {
        return exit;
    }
    let component = params
        .component
        .unwrap_or_else(goodfetch_engine::plugin_setup::default_component);
    let (warning, question) = match component {
        PluginSetupComponent::SandboxHelper => (
            "This verifies the Sigstore attestation of `goodfetch-sandbox` against the bundled trust root, then installs a non-setuid copy and loads its AppArmor profile granting `userns` only to that path.",
            format!(
                "Verify and install the `goodfetch-sandbox` helper from {}?",
                params.helper
            ),
        ),
        PluginSetupComponent::FilterBroker => (
            "This verifies the Sigstore attestation of `goodfetch-filter-broker` against the bundled trust root, then installs it and registers and starts the `GoodfetchFilterBroker` Windows service.",
            format!(
                "Verify and install `goodfetch-filter-broker` from {}?",
                params.helper
            ),
        ),
    };
    let yes = match SETUP.ask(&question, Some(warning), human) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line("Nothing installed.");
        return ExitCode::from(exit_codes::SUCCESS);
    }
    let params = serde_json::to_value(params).expect("invariant: the params serialize");
    let result = match run_operation(
        engine,
        dependencies,
        reach,
        &PLUGIN_SETUP,
        params,
        false,
        human,
    ) {
        Ok(result) => result,
        Err(exit) => return exit,
    };
    let installed: PluginSetupResult = match serde_json::from_value(result) {
        Ok(installed) => installed,
        Err(error) => {
            tracing::error!(%error, "the engine's `plugin.setup` answer does not read");
            return ExitCode::FAILURE;
        }
    };
    match installed.component {
        PluginSetupComponent::SandboxHelper => {
            let loaded = if installed.profile_loaded {
                " and loaded"
            } else {
                ""
            };
            output::line(&format!(
                "Installed `goodfetch-sandbox` ({}) at {} and AppArmor profile{loaded} at {}.",
                installed.helper_digest, installed.helper_path, installed.profile_path
            ));
        }
        PluginSetupComponent::FilterBroker => {
            let service = installed
                .service_name
                .as_deref()
                .unwrap_or("GoodfetchFilterBroker");
            let state = if installed.service_installed {
                "registered and started"
            } else {
                "installed"
            };
            output::line(&format!(
                "Installed `goodfetch-filter-broker` ({}) at {} (Windows service `{service}` {state}).",
                installed.helper_digest, installed.helper_path
            ));
        }
    }
    ExitCode::from(exit_codes::SUCCESS)
}

/// Previews an update to the Plugin `reference` names, prints the new digest,
/// signer identity and permission diff once, and asks the person at the
/// terminal (with no confirmation loop) before applying it.
fn update(
    engine: &Engine,
    mut dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    reference: String,
    json: bool,
    human: &Human,
) -> ExitCode {
    if let Err(exit) = UPDATE.person_present(json, human) {
        return exit;
    }
    let Ok(folder) = std::env::current_dir() else {
        tracing::error!("the working folder cannot be read");
        return ExitCode::FAILURE;
    };
    let project = match project(&folder) {
        Ok(project) => project,
        Err(error) => {
            return output::fail(
                local_settings_error(&error, engine.identity()).to_error_object(),
                None,
                false,
                human,
            );
        }
    };
    let mut params = PluginUpdateParams {
        reference,
        project,
        preview: true,
        approve: false,
        approve_signer_change: false,
    };
    let preview = match plugin_update(engine, forked(&mut dependencies), reach, &params, human) {
        Ok(preview) => preview,
        Err(exit) => return exit,
    };
    let summary = format_update_summary(&preview);
    let question = update_question(&preview);
    let yes = match UPDATE.ask(&question, Some(&summary), human) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line("Nothing was updated.");
        return ExitCode::from(exit_codes::SUCCESS);
    }
    params.preview = false;
    params.approve = true;
    params.approve_signer_change = preview.signer_changed;
    let applied = match plugin_update(engine, dependencies, reach, &params, human) {
        Ok(applied) => applied,
        Err(exit) => return exit,
    };
    output::line(&format!(
        "Updated the Plugin {} from {} to {}, pinned at {} in {}.",
        applied.name, applied.previous_version, applied.version, applied.digest, applied.lockfile
    ));
    match applied.approval {
        Some(PluginApproval::Written { policy }) => output::line(&format!(
            "Updated approvals for the Plugin {} in the Operator policy {policy}.",
            applied.name
        )),
        Some(PluginApproval::Managed { entry }) => {
            human.warning(
                "The Operator policy is managed elsewhere, so nothing was written: update this entry there.",
            );
            output::line(&entry);
        }
        None => {}
    }
    ExitCode::from(exit_codes::SUCCESS)
}

fn plugin_update(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    params: &PluginUpdateParams,
    human: &Human,
) -> Result<PluginUpdated, ExitCode> {
    let params = serde_json::to_value(params).expect("invariant: plugin.update params serialize");
    let result = run_operation(
        engine,
        dependencies,
        reach,
        &PLUGIN_UPDATE,
        params,
        false,
        human,
    )?;
    serde_json::from_value(result).map_err(|error| {
        tracing::error!(%error, "the engine's `plugin.update` answer does not read");
        ExitCode::FAILURE
    })
}

fn update_question(preview: &PluginUpdated) -> String {
    let mut extras = Vec::new();
    if preview.signer_changed {
        extras.push("the changed signer");
    }
    if preview.diff.requires_approval {
        extras.push("the added or widened permissions above");
    }
    if extras.is_empty() {
        format!(
            "Update the Plugin {} to {} at {}?",
            preview.name, preview.version, preview.digest
        )
    } else {
        format!(
            "Update the Plugin {} to {} at {} and approve {}?",
            preview.name,
            preview.version,
            preview.digest,
            extras.join(" and ")
        )
    }
}

fn format_update_summary(preview: &PluginUpdated) -> String {
    let mut text = format!(
        "Update Plugin {}: {} -> {}\n  New digest: {}",
        preview.name, preview.previous_version, preview.version, preview.digest
    );
    match &preview.signer {
        Some(signer) => writeln!(text, "\n  Signer: {signer}"),
        None => writeln!(text, "\n  Signer: unattested"),
    }
    .expect("invariant: writing into a String");
    if preview.signer_changed {
        let previous = preview.previous_signer.as_deref().unwrap_or("unknown");
        writeln!(text, "  WARNING: Signer changed from {previous}")
            .expect("invariant: writing into a String");
    }
    if preview.diff.is_empty() {
        write!(text, "  Permission diff: unchanged").expect("invariant: writing into a String");
        return text;
    }
    writeln!(text, "  Permission diff:").expect("invariant: writing into a String");
    if !preview.diff.added.is_empty() {
        writeln!(text, "    Added ({}):", preview.diff.added.len())
            .expect("invariant: writing into a String");
        for item in &preview.diff.added {
            writeln!(
                text,
                "      + it may {}.\n        The engine cannot check {}.",
                item.lets, item.cannot_check
            )
            .expect("invariant: writing into a String");
        }
    }
    if !preview.diff.widened.is_empty() {
        writeln!(text, "    Widened ({}):", preview.diff.widened.len())
            .expect("invariant: writing into a String");
        for item in &preview.diff.widened {
            writeln!(text, "      ~ {}: {} -> {}", item.kind, item.from, item.to)
                .expect("invariant: writing into a String");
            if let Some(statement) = &item.statement {
                writeln!(
                    text,
                    "        it may {}.\n        The engine cannot check {}.",
                    statement.lets, statement.cannot_check
                )
                .expect("invariant: writing into a String");
            }
        }
    }
    if !preview.diff.removed.is_empty() {
        writeln!(text, "    Removed ({}):", preview.diff.removed.len())
            .expect("invariant: writing into a String");
        for item in &preview.diff.removed {
            writeln!(text, "      - it may {}.", item.lets)
                .expect("invariant: writing into a String");
        }
    }
    text.trim_end().to_owned()
}

/// Asks the person at the terminal to remove the Plugin `name` and calls
/// `plugin.remove` when they answer yes.
fn remove(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    name: String,
    json: bool,
    human: &Human,
) -> ExitCode {
    if let Err(exit) = REMOVE.person_present(json, human) {
        return exit;
    }
    let Ok(folder) = std::env::current_dir() else {
        tracing::error!("the working folder cannot be read");
        return ExitCode::FAILURE;
    };
    let project = match project(&folder) {
        Ok(project) => project,
        Err(error) => {
            return output::fail(
                local_settings_error(&error, engine.identity()).to_error_object(),
                None,
                false,
                human,
            );
        }
    };
    let question = format!(
        "Remove the Plugin {name} from the Plugin store, its lockfile entry and its approvals?"
    );
    let yes = match REMOVE.ask(&question, None, human) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line("Nothing was removed.");
        return ExitCode::from(exit_codes::SUCCESS);
    }
    let params = serde_json::to_value(PluginRemoveParams { name, project })
        .expect("invariant: plugin.remove params serialize");
    let result = match run_operation(
        engine,
        dependencies,
        reach,
        &PLUGIN_REMOVE,
        params,
        false,
        human,
    ) {
        Ok(result) => result,
        Err(exit) => return exit,
    };
    let Ok(removed) = serde_json::from_value::<PluginRemoved>(result) else {
        tracing::error!("the engine's `plugin.remove` answer does not read");
        return ExitCode::FAILURE;
    };
    output::line(&format!(
        "Removed the Plugin {} (store: {}, lockfile: {}).",
        removed.name, removed.removed_from_store, removed.removed_from_lockfile
    ));
    if let PluginApprovalsRemoval::Managed { key } = removed.approvals {
        human.warning(&format!(
            "The Operator policy is managed elsewhere, so `{key}` was left alone: remove it there."
        ));
    }
    ExitCode::from(exit_codes::SUCCESS)
}

/// Asks the person at the terminal to import the signed Plugin index at `file`
/// and calls `plugin.index_import` when they answer yes.
fn index_import(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    file: &Path,
    json: bool,
    human: &Human,
) -> ExitCode {
    if let Err(exit) = INDEX_IMPORT.person_present_for("plugin index import", json, human) {
        return exit;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous CLI command reads the operator-supplied index file before starting the engine runtime"
    )]
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) => {
            return output::fail(
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Cannot read Plugin index file `{}`: {error}",
                        file.display()
                    ),
                )
                .to_error_object(),
                None,
                false,
                human,
            );
        }
    };
    let bundle: SignedBundle<PluginIndex> = match serde_json::from_slice(&bytes) {
        Ok(bundle) => bundle,
        Err(error) => {
            return output::fail(
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Plugin index file `{}` is not a signed Plugin index JSON bundle: {error}",
                        file.display()
                    ),
                )
                .to_error_object(),
                None,
                false,
                human,
            );
        }
    };
    let question = format!(
        "Import signed Plugin index version {} (expires {}, {} Plugins, {} revocations) from {}?",
        bundle.payload.version,
        bundle.payload.expires_at,
        bundle.payload.plugins.len(),
        bundle.payload.revocations.len(),
        file.display()
    );
    let yes = match INDEX_IMPORT.ask_for("plugin index import", &question, None, human) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line("Nothing was imported.");
        return ExitCode::from(exit_codes::SUCCESS);
    }
    let params = serde_json::to_value(PluginIndexImportParams { bundle })
        .expect("invariant: plugin.index_import params serialize");
    let result = match run_operation(
        engine,
        dependencies,
        reach,
        &PLUGIN_INDEX_IMPORT,
        params,
        false,
        human,
    ) {
        Ok(result) => result,
        Err(exit) => return exit,
    };
    let Ok(imported) = serde_json::from_value::<PluginIndexImported>(result) else {
        tracing::error!("the engine's `plugin.index_import` answer does not read");
        return ExitCode::FAILURE;
    };
    output::line(&format!(
        "Imported Plugin index version {} (expires {}, {} Plugins, {} revocations).",
        imported.version, imported.expires_at, imported.plugins, imported.revocations
    ));
    ExitCode::from(exit_codes::SUCCESS)
}

/// Asks the person at the terminal to install the Plugin `reference` names
/// and pin it, and calls `plugin.add` on `engine` when they answer yes;
/// then states each permission the Plugin's manifest declares, with its
/// limits, once, and asks the person to approve the Plugin and those
/// permissions, which a second `plugin.add` writes in the Operator policy.
fn add(
    engine: &Engine,
    mut dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    reference: String,
    json: bool,
    human: &Human,
) -> ExitCode {
    if let Err(exit) = ADD.person_present(json, human) {
        return exit;
    }
    let Ok(folder) = std::env::current_dir() else {
        tracing::error!("the working folder cannot be read");
        return ExitCode::FAILURE;
    };
    let project = match project(&folder) {
        Ok(project) => project,
        Err(error) => {
            return output::fail(
                local_settings_error(&error, engine.identity()).to_error_object(),
                None,
                false,
                human,
            );
        }
    };
    let yes = match ADD.ask(
        &question(&reference, project.as_ref()),
        Some("A Plugin runs as its own process when a Run uses it."),
        human,
    ) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line("Nothing was installed.");
        return ExitCode::from(exit_codes::SUCCESS);
    }
    let mut params = PluginAddParams {
        reference,
        project,
        approve: false,
    };
    let added = match plugin_add(engine, forked(&mut dependencies), reach, &params, human) {
        Ok(added) => added,
        Err(exit) => return exit,
    };
    output::line(&format!(
        "Installed the Plugin {} {}, pinned in {}.",
        added.name, added.version, added.lockfile
    ));
    let yes = match ADD.ask(&approval_question(&added), Some(&stated(&added)), human) {
        Ok(yes) => yes,
        Err(exit) => return exit,
    };
    if !yes {
        output::line(&format!(
            "The Plugin {} was not approved: a Run refuses it with `plugin_not_allowed` until it is.",
            added.name
        ));
        return ExitCode::from(exit_codes::SUCCESS);
    }
    params.approve = true;
    let approved = match plugin_add(engine, dependencies, reach, &params, human) {
        Ok(approved) => approved,
        Err(exit) => return exit,
    };
    match approved.approval {
        Some(PluginApproval::Written { policy }) => output::line(&format!(
            "Approved the Plugin {} in the Operator policy {policy}.",
            approved.name
        )),
        Some(PluginApproval::Managed { entry }) => {
            human.warning(
                "The Operator policy is managed elsewhere, so nothing was written: add this entry there.",
            );
            output::line(&entry);
        }
        None => {}
    }
    ExitCode::from(exit_codes::SUCCESS)
}

/// Calls `plugin.add` with `params` and reads its answer. A person-only
/// command takes no `--json`: its failure prints on stderr, as every
/// command's does.
fn plugin_add(
    engine: &Engine,
    dependencies: Dependencies,
    reach: &EngineChoice<'_>,
    params: &PluginAddParams,
    human: &Human,
) -> Result<PluginAdded, ExitCode> {
    let params = serde_json::to_value(params).expect("invariant: the params serialize");
    let result = run_operation(
        engine,
        dependencies,
        reach,
        &PLUGIN_ADD,
        params,
        false,
        human,
    )?;
    serde_json::from_value(result).map_err(|error| {
        tracing::error!(%error, "the engine's `plugin.add` answer does not read");
        ExitCode::FAILURE
    })
}

/// The question that approves the Plugin `added` in the Operator policy.
fn approval_question(added: &PluginAdded) -> String {
    let permissions = if added.permissions.is_empty() {
        String::new()
    } else {
        " and each permission above".to_owned()
    };
    format!(
        "Approve the Plugin {} at {}{permissions} in the Operator policy?",
        added.name, added.digest
    )
}

/// Everything the Plugin `added` grants — its kinds, network level,
/// environment variables, files, processes, browsers and each permission
/// its manifest declares with what it lets the Plugin do and what the
/// engine cannot check — as the prompt's warning prints them once before
/// its approval question (ADR 0033, issues 900 and 907).
fn stated(added: &PluginAdded) -> String {
    let mut text = format!("The Plugin {} {} grants:", added.name, added.version);
    if let Some(signer) = &added.signer {
        writeln!(text, "\n  Signer: {signer}").expect("invariant: writing into a String");
    }
    let kinds: Vec<&str> = added
        .kinds
        .iter()
        .map(goodfetch_protocol::plugin::PluginKindName::as_str)
        .collect();
    let sep = if added.signer.is_some() { "" } else { "\n" };
    writeln!(text, "{sep}  Kinds: {}", joined(&kinds)).expect("invariant: writing into a String");
    writeln!(text, "  Network level: {}", added.network_level.as_str())
        .expect("invariant: writing into a String");
    let env: Vec<String> = added
        .env
        .iter()
        .map(|(variable, setting)| format!("{variable} <- {setting}"))
        .collect();
    writeln!(text, "  Environment variables: {}", joined(&env))
        .expect("invariant: writing into a String");
    writeln!(text, "  Files: {}", joined(&added.files)).expect("invariant: writing into a String");
    writeln!(text, "  Processes: {}", joined(&added.processes))
        .expect("invariant: writing into a String");
    if added.browsers.is_empty() {
        writeln!(text, "  Browsers: none").expect("invariant: writing into a String");
    } else {
        writeln!(text, "  Browsers:").expect("invariant: writing into a String");
        for browser in &added.browsers {
            let platforms: Vec<String> = browser
                .platforms
                .iter()
                .map(|(platform, download)| format!("{platform}: {}", download.digest))
                .collect();
            writeln!(text, "    - {} ({})", browser.name, joined(&platforms))
                .expect("invariant: writing into a String");
        }
    }
    if added.spend.is_empty() {
        writeln!(text, "  Spend: none").expect("invariant: writing into a String");
    } else {
        writeln!(text, "  Spend:").expect("invariant: writing into a String");
        for (unit, spend) in &added.spend {
            let price = spend.price.as_deref().unwrap_or("unbounded");
            writeln!(
                text,
                "    - {unit}: max {} per call, price: {price}",
                spend.max_per_call
            )
            .expect("invariant: writing into a String");
        }
    }
    if added.permissions.is_empty() {
        write!(text, "  Permissions: none (it may run, and nothing more)")
            .expect("invariant: writing into a String");
    } else {
        write!(
            text,
            "  Permissions ({}, each approved on its own):",
            added.permissions.len()
        )
        .expect("invariant: writing into a String");
        for stated in &added.permissions {
            write!(
                text,
                "\n    - it may {}.\n      The engine cannot check {}.",
                stated.lets, stated.cannot_check
            )
            .expect("invariant: writing into a String");
        }
    }
    text
}

/// The items of `items` separated by `, `, or `none` when empty.
fn joined<S: AsRef<str>>(items: &[S]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The project configuration found from `folder` upward, none outside a
/// project.
fn project(folder: &Path) -> Result<Option<ProjectSettings>, SettingsError> {
    let Some(path) = find_project(folder) else {
        return Ok(None);
    };
    Ok(project_settings(&path)?.map(|settings| ProjectSettings {
        settings,
        path: path.display().to_string(),
    }))
}

/// The question that installs the Plugin `reference` names and pins it in
/// the lockfile beside `project`, or in the Goodfetch home's when none.
fn question(reference: &str, project: Option<&ProjectSettings>) -> String {
    let beside = project.map_or_else(
        || "the Goodfetch home's configuration".to_owned(),
        |project| project.path.clone(),
    );
    format!(
        "Install the Plugin {reference} and pin its digest in the Plugin lockfile beside {beside}?"
    )
}
