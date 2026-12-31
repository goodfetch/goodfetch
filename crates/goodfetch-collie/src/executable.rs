//! The entry of both Products' executables (ADRs 0087 and 0090): one command
//! line, which Foxhound's executable keeps with its names, flags and exit
//! codes, and one start, from the composition and Product its `main` passes.
//! Today the command line holds `--version`, the hidden Attached-engine
//! entry, which an SDK starts, the hidden `command-line`, which prints the
//! command line for `xtask codegen` (ADR 0072), `browser install`, `browser
//! clean`, `config explain`,
//! `daemon start|stop|restart|status|health|install|uninstall|rotate-token|http-listener-token|run`,
//! with the hidden `daemon launched` a start or the installed service
//! runs, `init`, `needs-you answer`, `runs reindex`, `skill install` and `upgrade-files`, beside the
//! commands the `catalog_commands` module generates from the catalog for
//! every other namespace, such as `run start` and `engine info`, and `--color
//! auto|always|never` on every command. Every command but `daemon launched` and `command-line` first records the
//! executable in the list of installed executables (ADR 0098);
//! `command-line` runs before any of the executable's set-up.
//!
//! Run as `plugin-shim`, outside the command line, it is a process
//! Plugin's launcher, which the engine's Plugin host starts (ADR 0033,
//! `goodfetch_confinement::launch`): before any other set-up, it reads its
//! launch from its one variable, confines itself and becomes the Plugin.
//!
//! Size: one concern, the executables' entry: the command line both
//! Products share, the set-up every command runs first and each command's
//! dispatch to the module that serves it.
//!
//! An executable more than three months past its release date prints the
//! age notice on stderr before its command, once a day, unless
//! `version.age_notice` is `false` (ADR 0030); a Daemon a start launched
//! has no terminal and prints none.
//!
//! `main` reads the environment once and passes the map (ADR 0059); every
//! `GOODFETCH_` variable in it must be a deployment variable, or the
//! executable stops with `setting_unknown` or `setting_invalid` before any
//! command runs (ADR 0083), its exit code its Error code's row (ADR 0069);
//! Collie's refuses what only Foxhound carries (the `identity` module).
//!
//! Logs go to stderr through the `tracing` subscriber (the `logs` module),
//! filtered by `log.level` (`info` when unset), as text unless `log.format`
//! says `json`; stdout is the protocol's alone (STYLE.md), but in `daemon
//! run`, the foreground Daemon, whose logs are JSON lines on stdout unless
//! `log.format` says `text` (ADR 0049). Where `log.output` is `file`, as it
//! is by default for a Daemon a start launched, they also go, as JSON
//! lines, to files of its own in the Goodfetch home's log folder, rotated
//! by size, which test support turns on for ADR 0072's exercise audit (ADR
//! 0122). Each Connection receives the logs as `$/log` at its own level,
//! and the spans go to the OTLP collector `otlp.traces_endpoint` names, and
//! nowhere without it. A panic writes a crash report into the home's
//! `crashes` folder, which nothing sends (ADR 0043).
//!
//! The engine runs on the system versions of its handles (ADR 0059): the
//! OS's clock, entropy seeded by the OS, blocking work on tracked threads,
//! and the Goodfetch home that `GOODFETCH_HOME` names, or else the
//! `goodfetch` folder of the OS's usual data folder.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::process::ExitCode;
use std::sync::Arc;

use catalog_commands::{Call, Generated, Joined, Joining};
pub use catalog_commands::{
    Confirmation, ItemAnswer, ItemPrompt, OwnCall, OwnCommand, OwnCommands, StandaloneCall,
    StandaloneCommand,
};
use clap::{CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
pub use daemon::Machine;
use daemon_command::{DaemonCommand, daemon_command};
use engine_choice::{Choice, EngineFlags};
use goodfetch_confinement::launch;
use goodfetch_engine::age_notice::AgeNotice;
use goodfetch_engine::audit::{AuditEvents, AuditLog};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::crash_report;
use goodfetch_engine::entropy::{Entropy, NoSeed};
use goodfetch_engine::governor::System;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::log::LogEvents;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::{Carried, DriverSlot, Secrets};
use goodfetch_engine::settings::{Resolved, SettingsError, SettingsFiles, get_or_default};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Composition, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::cli::{ATTACHED_ENGINE, BROWSER_HOST};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DRAIN_GRACE;
use goodfetch_protocol::governor::HUGE_PAGES;
use identity::{Refused, identity, refuse};
use output::{ColourChoice, ColourFlag, Human};
pub use settings_flags::SettingsFlags;

pub use crate::deploy_templates::{DeployFile, DeployTemplateError, DeployTemplates};
pub use crate::plugin_suites::{EmbeddedPluginSuite, PluginSuiteLoadError, PluginSuites};
pub use command_line::printed_command_line;
pub use init::{StarterFile, Starters};
pub use skills::{SkillFile, Skills};

use crate::linked::{EnvironmentSource, home_in};
use crate::runtime;

mod allocator;
mod attached_ops;
mod audit;
mod audit_events;
mod browser_host;
mod browsers;
pub mod catalog_commands;
mod certs;
mod command_line;
mod config;
mod convert;
mod daemon;
mod daemon_command;
mod doctor;
pub mod engine_choice;
pub mod exit_codes;
mod identity;
mod init;
mod limit_flags;
mod link;
mod log_file;
mod logs;
mod mcp;
mod metrics;
mod needs_you;
pub mod operation;
mod other_product;
mod otlp;
pub mod output;
mod plugin;
mod plugin_test;
pub mod prompts;
mod recipe;
pub mod run_timeline;
mod runs;
mod saved_identities;
mod service;
mod session_live;
mod settings_flags;
mod skills;
mod upgrade;
mod usage;
mod wire_record;

/// The commands Collie's executable writes by hand among its generated ones.
const COLLIE_OWN: &[OwnCommand] = &[run_timeline::COMMAND];

/// The commands of the group `group` of Collie's executable.
fn collies_members(group: clap::Command) -> clap::Command {
    catalog_commands::members(group, Product::Collie, COLLIE_OWN)
}

impl OwnCommands {
    /// Collie's executable's own commands.
    pub const COLLIE: Self = Self {
        commands: COLLIE_OWN,
        inherited: &[],
        standalone: &[],
        members: collies_members,
        answers: &[],
    };

    /// Builds a Product's [`OwnCommands`] inheriting [`OwnCommands::COLLIE`]'s
    /// hand-written commands alongside its own (ADR 0095).
    pub const fn extending_collie(
        commands: &'static [OwnCommand],
        standalone: &'static [StandaloneCommand],
        members: fn(clap::Command) -> clap::Command,
        answers: &'static [ItemPrompt],
    ) -> Self {
        Self {
            commands,
            inherited: COLLIE_OWN,
            standalone,
            members,
            answers,
        }
    }
}

/// The Goodfetch home's folder of crash reports, which stay on the machine
/// (ADR 0043).
const CRASH_FOLDER: &str = "crashes";

/// The command line both executables share.
#[derive(Parser)]
#[command(disable_help_subcommand = true)]
struct CommandLine {
    #[command(subcommand)]
    command: Command,
    // Read from the parse by its id, so that a generated command's colour
    // reads the same way; each command group takes it too (`ColourFlag`).
    #[command(flatten)]
    _colour: ColourFlag,
}

/// The id of the `--color` flag in a parse.
const COLOR: &str = ColourFlag::ID;

// Each command's own flags and subcommands are built only when it is the
// one parsed or its help is shown, so `--version` and every other command
// skip building the rest of the tree (ADR 0071's startup figure).
#[derive(Subcommand)]
#[command(defer = true)]
enum Command {
    /// Runs as an Attached engine over stdio, which stops at the end of its
    /// input: what an SDK starts.
    #[command(hide = true, name = ATTACHED_ENGINE)]
    AttachedEngine {
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Prints this executable's command line as JSON, hidden commands
    /// included, with the namespaces of the generated commands: what `xtask
    /// codegen` commits (ADR 0072). It starts no engine and reads no
    /// setting.
    #[command(hide = true, name = "command-line")]
    PrintedCommandLine {
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Manages the browser builds this version pins in the Browser cache.
    Browser {
        #[command(subcommand)]
        command: BrowserCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// `browser-host`, whose help is its arguments' doc comment.
    #[command(name = BROWSER_HOST)]
    BrowserHost(browser_host::Arguments),
    /// Exports and verifies the user's Audit log.
    Audit {
        #[command(subcommand)]
        command: audit::AuditCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Lists, accepts and forgets the certificate pins of the user's
    /// known-certificates store.
    Certs {
        #[command(subcommand)]
        command: certs::CertsCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Lists, imports, deletes and exports Saved identities in this Product
    /// major's encrypted store.
    Identity {
        #[command(subcommand)]
        command: saved_identities::IdentityCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Installs Plugins into the Plugin store and pins them in the Plugin
    /// lockfile.
    Plugin {
        #[command(subcommand)]
        command: plugin::PluginCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Shows the settings and where each value comes from.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Converts a local file or stdin offline through the selected engine.
    Convert(convert::Arguments),
    /// Checks the installation: Goodfetch home, the installed executables,
    /// the Daemon, the version it runs and the browser build a Run
    /// launches, with a fix for each finding not in order, and writes a
    /// bug-report file to attach to an issue, which it sends nowhere. Exits
    /// 0 whatever it finds.
    Doctor {
        /// Prints the findings as JSON.
        #[arg(long)]
        json: bool,
        /// Keeps each URL in the bug-report file whole, but its
        /// credentials; without it, each is reduced to its scheme and host.
        #[arg(long)]
        include_urls: bool,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// `init`, whose help is its arguments' doc comment, which clap reads
    /// in place of this one.
    Init(init::Arguments),
    /// Starts, stops and shows the Daemon of this executable's major, which
    /// both Products share.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Runs the Model Context Protocol server over stdio.
    Mcp {
        #[command(flatten)]
        arguments: mcp::Arguments,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Lists what waits for a person, and takes them through it.
    NeedsYou {
        #[command(subcommand)]
        command: needs_you::NeedsYouCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Starts a Recipe and prints the digest that names a version of one.
    Recipe {
        #[command(subcommand)]
        command: recipe::RecipeCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Works on the runs of this executable's major, of both Products.
    Runs {
        #[command(subcommand)]
        command: RunsCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Works on Sessions, including issuing interactive Live view grants.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Installs the agent skills this executable carries for a coding
    /// agent.
    Skill {
        #[command(subcommand)]
        command: skills::SkillCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Shows, sets and raises the Limits of the user's Usage ledger, which
    /// hold every engine of the user.
    Usage {
        #[command(subcommand)]
        command: UsageCommand,
        #[command(flatten)]
        _colour: ColourFlag,
    },
    /// Gives this executable's major its own copy of an older major's
    /// settings, Operator policy, Run index and runs in Goodfetch home,
    /// never changing the older major's files.
    UpgradeFiles {
        /// The older major to upgrade from, such as `1` or `0.4`; the
        /// newest older major Goodfetch home holds when not given.
        #[arg(long, value_name = "MAJOR")]
        from: Option<String>,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        _colour: ColourFlag,
    },
}

// The `usage` group's commands: the catalog's `usage` commands, listed
// first, then its own. No doc comment: clap would make it the group's help.
#[derive(Subcommand)]
enum UsageCommand {
    #[command(flatten)]
    Generated(Joining<OwnUsageCommand>),
    #[command(flatten)]
    Own(OwnUsageCommand),
}

// The `usage` group's hand-written commands; no doc comment either.
#[derive(Subcommand)]
enum OwnUsageCommand {
    /// Raises a Limit, in place of the ones of its scope, Usage kind,
    /// currency and period but a managed Operator policy's: a person's
    /// answer, asked at the terminal, and refused with `person_required`
    /// under `--json` or when stdin is no terminal.
    Raise {
        /// The scope's kind.
        #[arg(long)]
        scope: String,
        /// Which one of its kind; the person's own when absent.
        #[arg(long)]
        scope_id: Option<String>,
        /// The Usage kind it caps.
        #[arg(long)]
        usage_kind: String,
        /// The currency it caps the price in, an ISO 4217 code.
        #[arg(long)]
        currency: Option<String>,
        /// The period it counts over, as JSON such as
        /// `{"every":"month","time_zone":"UTC"}`; none for a Limit that
        /// never starts again.
        #[arg(long, value_parser = usage::period)]
        period: Option<goodfetch_protocol::run::Period>,
        /// How much it allows per period from now on: a count of the
        /// Usage kind, or millionths of the currency.
        #[arg(long)]
        amount: u64,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
}

impl Joined for OwnUsageCommand {
    const NAMESPACE: &'static str = "usage";
}

// The `session` group's commands: the catalog's `session` commands, listed
// first, then its own. No doc comment: clap would make it the group's help.
#[derive(Subcommand)]
enum SessionCommand {
    #[command(flatten)]
    Generated(Joining<OwnSessionCommand>),
    #[command(flatten)]
    Own(OwnSessionCommand),
}

// The `session` group's hand-written commands; no doc comment either.
#[derive(Subcommand)]
enum OwnSessionCommand {
    /// Issues a short-lived, single-use Live view grant for an open Session on
    /// the running Daemon so a person can open the documented sample page
    /// themselves. Runs at a terminal only; refused with `person_required`
    /// under `--json`, in a pipe, or from a script. Serves nothing.
    Live {
        /// The Session ID to grant Live view access to.
        session: String,
        /// Allowed `Origin` header(s) on the Live view channel handshake
        /// (repeatable). When omitted, only a viewer sending no `Origin` is
        /// admitted.
        #[arg(long = "origin", value_name = "ORIGIN")]
        origins: Vec<String>,
        /// Grant access mode: `view` (engine drops input) or `control`.
        #[arg(long, value_enum, default_value_t = session_live::ModeArg::Control)]
        mode: session_live::ModeArg,
        /// Grant lifetime in milliseconds (at most `live_view.grant.max_ttl`).
        #[arg(long, default_value_t = session_live::DEFAULT_TTL_MS)]
        ttl: u64,
        /// Refused: a person answers at a terminal, never under `--json`.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        engine: EngineFlags,
    },
}

impl Joined for OwnSessionCommand {
    const NAMESPACE: &'static str = "session";
}

#[derive(Subcommand)]
enum RunsCommand {
    /// Rebuilds the Run index from the run folders: the configured
    /// locations and the given paths. A run it does not find stays listed
    /// as missing; a run discarded on purpose stays erased.
    Reindex {
        /// Run folders, or folders of run folders, to look in as well.
        paths: Vec<std::path::PathBuf>,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Brings checkpointed Runs from a removed Group member's kept volume
    /// into another Group member of the Daemon group (ADR 0055).
    Adopt {
        /// Kept Run folders, or folders of Run folders, to adopt.
        paths: Vec<std::path::PathBuf>,
        /// Group member name the kept volume belonged to, when known.
        #[arg(long)]
        from_member: Option<String>,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Shows each effective setting, the layer that set it and the layer
    /// that locked it: the built-in default, the Operator policy, user
    /// configuration, the project configuration or these flags.
    Explain {
        /// Keys, or prefixes of keys such as `timeout`, to show; every key
        /// when none.
        keys: Vec<String>,
        #[command(flatten)]
        settings: SettingsFlags,
        /// Reads this project configuration instead of the `goodfetch.toml`
        /// found from the working folder upward.
        #[arg(long)]
        project: Option<std::path::PathBuf>,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
        /// Asks the Daemon of the major, starting it if none runs, instead
        /// of resolving in this process.
        #[arg(long)]
        daemon: bool,
        /// Resolves in this process, as it does unless `--daemon` is given.
        #[arg(long, conflicts_with = "daemon")]
        attached: bool,
    },
}

#[derive(Subcommand)]
enum BrowserCommand {
    /// Downloads the builds this version pins into the Browser cache
    /// (`GOODFETCH_BROWSERS_PATH`, else Goodfetch home), for CI and images:
    /// those named, else every one a Run launches by default, all but
    /// `chrome-headless-shell` (`browser.headless_shell`).
    Install {
        /// The builds to download, by the name they are pinned under.
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(browsers::INSTALLABLE))]
        names: Vec<String>,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Deletes the builds nothing installed pins, unused for
    /// `browser_cache.max_unused_age` and held by no running browser.
    Clean {
        /// Lists what it would delete, and deletes nothing.
        #[arg(long)]
        dry_run: bool,
        /// Prints the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// The hidden early-exit flag that prints the executable's compile-time
/// [`BuildInfo`] JSON payload before command-line construction (spec #4660).
const BUILD_INFO_FLAG: &str = "--build-info-json";

/// Compile-time metadata describing how a Product executable was built
/// (spec #4660, ticket #4716), emitted by the executable's build script and
/// printed verbatim by the hidden `--build-info-json` startup fast path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildInfo {
    /// Single-line JSON object containing `allocator`, `profile`,
    /// `pgo_corpus_sha256`, `symbol_ordering`, `target_triple`, `commit_sha`,
    /// and `tree_dirty`.
    json: &'static str,
}

impl BuildInfo {
    /// Wraps a compile-time `BuildInfo` JSON payload emitted by a Product
    /// crate's build script.
    ///
    /// # Examples
    ///
    /// ```
    /// use goodfetch_collie::executable::BuildInfo;
    ///
    /// let info = BuildInfo::from_json(r#"{"allocator":"mimalloc"}"#);
    /// assert_eq!(info.as_json(), r#"{"allocator":"mimalloc"}"#);
    /// ```
    #[must_use]
    pub const fn from_json(json: &'static str) -> Self {
        Self { json }
    }

    /// Returns the compile-time `BuildInfo` JSON payload.
    ///
    /// # Examples
    ///
    /// ```
    /// use goodfetch_collie::executable::BuildInfo;
    ///
    /// let info = BuildInfo::from_json(r#"{"profile":"release"}"#);
    /// assert_eq!(info.as_json(), r#"{"profile":"release"}"#);
    /// ```
    #[must_use]
    pub const fn as_json(self) -> &'static str {
        self.json
    }
}

/// What a Product's `main` passes to [`main`].
pub struct Start {
    /// The Product the executable is.
    pub product: Product,
    /// Its Product version, its crate's `CARGO_PKG_VERSION`.
    pub version: &'static str,
    /// Its release date, `YYYY-MM-DD`, which a release build records in
    /// `GOODFETCH_RELEASE_DATE`; none for any other build, which then never
    /// prints the age notice (ADR 0030).
    pub release_date: Option<&'static str>,
    /// Compile-time build metadata printed by the hidden `--build-info-json`
    /// early-exit fast path (spec #4660).
    pub build_info: BuildInfo,
    /// Builds its composition, which [`main`] calls only once a command
    /// starts the engine, so `--version` and the help never build it.
    pub composition: fn() -> Composition,
    /// The commands it writes by hand among those generated from its
    /// Product's catalog: [`OwnCommands::COLLIE`] for Collie's, Foxhound's
    /// own from Foxhound's crate (ADR 0087).
    pub commands: OwnCommands,
    /// The agent skills it carries, which `skill install` writes:
    /// [`Skills::COLLIE`] for Collie's, Foxhound's own from Foxhound's
    /// crate.
    pub skills: Skills,
    /// The starters it carries, which `init` writes: [`Starters::COLLIE`]
    /// for Collie's.
    pub starters: Starters,
    /// The deployment templates it carries, which `init --deploy` writes:
    /// [`DeployTemplates::COLLIE`] for Collie's.
    pub deploy_templates: DeployTemplates,
    /// The zstd-compressed Plugin conformance suites it embeds, which
    /// `plugin test` runs: [`PluginSuites::COLLIE`] for Collie's, Foxhound's
    /// own (including Foxhound-only kinds) from Foxhound's crate (ADR 0087).
    pub plugin_suites: PluginSuites,
    /// Its command line, as the OS gave it.
    pub arguments: Vec<OsString>,
    /// Its environment, which `main` reads once (ADR 0059).
    pub environment: BTreeMap<OsString, OsString>,
}

/// Runs the executable `start` describes, resolving its Goodfetch home
/// strictly from `start.environment` without consulting host `std::env` or OS
/// user-database / Known Folder fallbacks, and returns its exit code.
///
/// Real binary entry points whose `start.environment` was inherited from the
/// process (`std::env::vars_os`) should call
/// [`main_with_inherited_environment`].
///
/// # Examples
///
/// ```no_run
/// use goodfetch_collie::executable::{
///     BuildInfo, DeployTemplates, OwnCommands, PluginSuites, Skills, Start, Starters, main,
/// };
/// use goodfetch_protocol::catalog::Product;
///
/// let exit_code = main(&Start {
///     product: Product::Collie,
///     version: env!("CARGO_PKG_VERSION"),
///     release_date: None,
///     build_info: BuildInfo::from_json(
///         r#"{"allocator":"mimalloc","profile":"release","pgo_corpus_sha256":null,"symbol_ordering":false,"target_triple":"x86_64-unknown-linux-musl","commit_sha":"0000000000000000000000000000000000000000","tree_dirty":false}"#,
///     ),
///     composition: goodfetch_collie::composition,
///     commands: OwnCommands::COLLIE,
///     skills: Skills::COLLIE,
///     starters: Starters::COLLIE,
///     deploy_templates: DeployTemplates::COLLIE,
///     plugin_suites: PluginSuites::COLLIE,
///     arguments: vec!["goodfetch-collie".into(), "--version".into()],
///     environment: Default::default(),
/// });
/// ```
///
/// # Panics
///
/// If Tokio cannot build its runtime.
pub fn main(start: &Start) -> ExitCode {
    main_in(start, EnvironmentSource::Explicit)
}

/// Runs the executable `start` describes for a real process invocation whose
/// `start.environment` was inherited from the OS (`std::env::vars_os`), so
/// Goodfetch home resolution checks `start.environment` first and falls back
/// to the OS data folder (`SHGetKnownFolderPath` on Windows, `getpwuid_r` on
/// Unix/macOS) when `GOODFETCH_HOME` and platform variables are absent.
///
/// # Panics
///
/// If Tokio cannot build its runtime.
pub fn main_with_inherited_environment(start: &Start) -> ExitCode {
    main_in(start, EnvironmentSource::Inherited)
}

fn main_in(start: &Start, source: EnvironmentSource) -> ExitCode {
    if let Some(exit) = early_exit(start) {
        return exit;
    }
    allocator::purge_at_once();
    let (binary, parsed, colour) = match parse(start) {
        Ok(parsed) => parsed,
        Err(exit) => return exit,
    };
    if let Parsed::HandWritten(Command::PrintedCommandLine { .. }) = parsed {
        return command_line::print(start.product, start.commands);
    }
    let environment = with_passed_variables(&start.environment, &parsed);
    let human = Human::new(colour, &environment);
    let home = home_in(&environment, source);
    // Read once, before any command builds its runtime (#2200).
    let settings = machine_settings(start, home.as_ref());
    // Before anything starts a thread: mimalloc's options are not set
    // thread-safely. Settings that cannot be read keep the default, off.
    let read = settings.as_ref().and_then(|read| read.as_ref().ok());
    if read.is_some_and(|read| read.get::<bool>(&HUGE_PAGES)) {
        allocator::huge_pages_on();
    }
    let clock = Clock::system();
    let log_events = LogEvents::new();
    let masks = Masks::new();
    let keys = DriverSlot::default();
    let launched = logs::Process::of(&parsed) == logs::Process::DaemonLaunched;
    let (logs, entropy) = match observe(
        start,
        &binary,
        &parsed,
        clock,
        &log_events,
        ObserveConfig {
            home: home.as_ref(),
            settings: read,
            masks: &masks,
            keys: &keys,
        },
    ) {
        Ok(installed) => installed,
        Err(exit) => return exit,
    };
    let identity = match resolve_identity(start, &environment, &human) {
        Ok(identity) => identity,
        Err(exit) => return exit,
    };
    let Ok(engine) = build_engine(
        start,
        &parsed,
        identity,
        read,
        log_events,
        logs.audit_events(),
        masks,
        keys,
    ) else {
        return ExitCode::FAILURE;
    };
    let Some((home, settings)) = home.zip(settings) else {
        tracing::error!("no Goodfetch home: set GOODFETCH_HOME, or a home folder the OS knows");
        return ExitCode::FAILURE;
    };
    let engine = attach_daemon_and_age_notice(
        engine,
        start.release_date,
        &parsed,
        launched,
        &home,
        &environment,
        clock,
        &settings,
    );
    let Ok(entropy) = entropy.inspect_err(|error| {
        tracing::error!(%error, "the engine has no seed for its random choices");
    }) else {
        return ExitCode::FAILURE;
    };
    let dependencies = Dependencies {
        environment: environment.clone(),
        keychain: goodfetch_engine::secrets::Keychain::os(),
        home,
        clock,
        entropy,
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    };
    run(
        parsed,
        (&engine, dependencies),
        &settings,
        start,
        &environment,
        &human,
    )
}

fn resolve_identity(
    start: &Start,
    environment: &BTreeMap<OsString, OsString>,
    human: &Human,
) -> Result<Identity, ExitCode> {
    match identity(start, environment) {
        Ok(identity) => Ok(identity),
        Err(Refused::Setting(error)) => Err(identity::refused_setting(start, &error, human)),
        Err(Refused::Version) => {
            tracing::error!(
                version = start.version,
                "the executable's version is no Product version"
            );
            Err(ExitCode::FAILURE)
        }
    }
}

/// Builds the process's [`Engine`], choosing the minimal Browser host
/// composition (as Collie) for `browser-host` and the executable's full
/// composition for every other command.
#[expect(
    clippy::too_many_arguments,
    reason = "assembles Engine from main's already-initialized handles"
)]
fn build_engine(
    start: &Start,
    parsed: &Parsed,
    identity: Identity,
    read: Option<&Resolved>,
    log_events: LogEvents,
    audit_events: Option<AuditEvents>,
    masks: Masks,
    keys: DriverSlot,
) -> Result<Engine, ()> {
    let (engine_identity, composition) = match parsed {
        Parsed::HandWritten(Command::BrowserHost(arguments)) => (
            identity,
            crate::composition::browser_host_composition(
                arguments.listen.is_some(),
                arguments.allow_raw_cdp,
            ),
        ),
        _ => (identity, (start.composition)()),
    };
    match Engine::new(engine_identity, &composition) {
        Ok(engine) => Ok(instrumented(engine, log_events, audit_events)
            .with_masks(masks)
            .with_driver_slot(keys)
            .with_drain_grace(get_or_default(read, &DRAIN_GRACE))),
        Err(error) => {
            tracing::error!(%error, "the composition cannot start an engine");
            Err(())
        }
    }
}

/// Attaches the major's Daemon reach and prints any release-age notice for
/// normal commands, omitting both on a Browser host.
#[expect(
    clippy::too_many_arguments,
    reason = "passes main's already-initialized home, environment, clock and settings"
)]
fn attach_daemon_and_age_notice(
    engine: Engine,
    release_date: Option<&'static str>,
    parsed: &Parsed,
    launched: bool,
    home: &Home,
    environment: &BTreeMap<OsString, OsString>,
    clock: Clock,
    settings: &Result<Resolved, SettingsError>,
) -> Engine {
    if matches!(parsed, Parsed::HandWritten(Command::BrowserHost(_))) {
        return engine;
    }
    let reach = daemon::DaemonOfTheMajor {
        machine: daemon::OwnedMachine {
            identity: engine.identity().clone(),
            home: home.clone(),
            environment: environment.clone(),
            executable: std::env::current_exe().ok(),
            clock,
            settings: settings.clone(),
        },
    };
    let engine = engine.with_daemon_reach(Arc::new(reach));
    if !launched && !matches!(parsed, Parsed::HandWritten(Command::Mcp { .. })) {
        age_notice(release_date, home, engine.identity(), clock);
    }
    engine
}

/// Early-exit fast paths (`plugin-shim` and `--build-info-json`) that run
/// before allocator tuning, command-line construction, settings validation, or
/// engine set-up.
fn early_exit(start: &Start) -> Option<ExitCode> {
    plugin_shim(start).or_else(|| build_info(start))
}

/// The hidden `plugin-shim` mode, a Plugin's launcher (ADR 0033), which
/// runs before anything else: it reads one variable, confines its one
/// thread and becomes the Plugin, or ends with a status the engine reads.
/// None when the executable runs any other command.
fn plugin_shim(start: &Start) -> Option<ExitCode> {
    if start
        .arguments
        .get(1)
        .is_none_or(|first| first != launch::SHIM_COMMAND)
    {
        return None;
    }
    let request = start.environment.get(OsStr::new(launch::LAUNCH_VARIABLE));
    Some(ExitCode::from(
        launch::shim(request.map(OsString::as_os_str)).status(),
    ))
}

/// The hidden `--build-info-json` early-exit fast path (spec #4660, ticket
/// #4716): writes the compile-time [`BuildInfo`] JSON payload through the CLI
/// output writer and exits `0` before command-line construction, settings
/// validation, or engine initialization. None for any other invocation.
fn build_info(start: &Start) -> Option<ExitCode> {
    if !is_build_info_request(&start.arguments) {
        return None;
    }
    output::line(start.build_info.as_json().trim_end());
    Some(ExitCode::SUCCESS)
}

/// Whether `arguments` is an exact single-flag `--build-info-json` request.
fn is_build_info_request(arguments: &[OsString]) -> bool {
    matches!(arguments, [_, flag] if flag == BUILD_INFO_FLAG)
}

/// The machine's settings, the Operator policy and user configuration of
/// `start`'s major in `home`, as the engine resolves them before any Run,
/// or why they cannot be read; none without a Goodfetch home or a Product
/// version.
fn machine_settings(start: &Start, home: Option<&Home>) -> Option<Result<Resolved, SettingsError>> {
    let version = ProductVersion::parse(start.version).ok()?;
    Some(SettingsFiles::of(home?, &version).machine_settings(start.product))
}

/// The executable's name, the command `start`'s command line asks for and
/// its colour; or, when the command line cannot be read, its exit code: a
/// usage error's, or `not_in_product`'s when it names what only Foxhound
/// carries and the executable is not Foxhound's (ADR 0087).
fn parse(start: &Start) -> Result<(String, Parsed, ColourChoice), ExitCode> {
    if let Some(color) = attached_engine(&start.arguments) {
        let command = Command::AttachedEngine {
            _colour: ColourFlag { color },
        };
        return Ok((
            start.product.executable_name().to_owned(),
            Parsed::HandWritten(command),
            color,
        ));
    }
    let (command_line, generated) = command_line(start.product, start.commands);
    let mut command_line = command_line.version(start.version);
    let binary = command_line.get_name().to_owned();
    let parsed = command_line
        .try_get_matches_from_mut(&start.arguments)
        .and_then(|matches| {
            let colour = matches
                .get_one::<ColourChoice>(COLOR)
                .copied()
                .unwrap_or_default();
            let parsed = if let Some(call) = generated.call(&matches) {
                Parsed::Generated(call)
            } else if let Some(call) = generated.standalone(&matches) {
                Parsed::Standalone(call)
            } else {
                Parsed::HandWritten(CommandLine::from_arg_matches(&matches)?.command)
            };
            Ok((binary, parsed, colour))
        });
    parsed.map_err(|error| {
        refuse(start, &command_line, &error).unwrap_or_else(|| {
            let _ = error.print();
            ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2))
        })
    })
}

/// The colour of an Attached engine started as an SDK starts it, `attached-
/// engine` alone or with `--color`, read without building the command line
/// (issue 2204): what the command line would parse from those arguments.
/// None for anything else, which the command line parses, refuses or
/// helps with.
fn attached_engine(arguments: &[OsString]) -> Option<ColourChoice> {
    let [_, command, flag @ ..] = arguments else {
        return None;
    };
    if command.to_str()? != ATTACHED_ENGINE {
        return None;
    }
    let value = match flag {
        [] => return Some(ColourChoice::default()),
        [name, value] if name == "--color" => value.to_str()?,
        [joined] => joined.to_str()?.strip_prefix("--color=")?,
        _ => return None,
    };
    <ColourChoice as clap::ValueEnum>::from_str(value, false).ok()
}

/// `engine`, its Connections receiving `log_events`, its Resource governor
/// reading the OS it runs on (ADR 0040) and its Audit log also sending each
/// new entry to `audit_events`, if anywhere.
fn instrumented(
    engine: Engine,
    log_events: LogEvents,
    audit_events: Option<AuditEvents>,
) -> Engine {
    let engine = engine
        .with_log_events(log_events)
        .with_governor(System::os());
    match audit_events {
        Some(events) => engine.with_audit_events(events),
        None => engine,
    }
}

/// Resolved paths, settings, and redaction/key sinks passed to [`observe`].
#[derive(Clone, Copy)]
struct ObserveConfig<'a> {
    home: Option<&'a Home>,
    settings: Option<&'a Resolved>,
    masks: &'a Masks,
    keys: &'a DriverSlot,
}

/// Installs the `tracing` subscriber of `parsed`'s process, with
/// `log_events` and every writer masking with `config.masks`, under the
/// `log.*` settings of the machine's `config.settings`, their defaults when
/// they cannot be read, so that the command can log why, and its crash
/// reports, and answers it with the process's `Entropy` from the OS, a fork
/// of which draws its export's trace and span IDs; its exports' collector
/// reads its client certificate's key through the driver the engine fills
/// `config.keys` with. Fails once it has logged why the logs cannot go where
/// the `log.*` settings say, with the Error code (ADR 0122).
fn observe(
    start: &Start,
    binary: &str,
    parsed: &Parsed,
    clock: Clock,
    log_events: &LogEvents,
    config: ObserveConfig<'_>,
) -> Result<(logs::Installed, Result<Entropy, NoSeed>), ExitCode> {
    let ObserveConfig {
        home,
        settings,
        masks,
        keys,
    } = config;
    let mut entropy = Entropy::from_os();
    let handles = logs::Handles {
        clock,
        trace_ids: entropy.as_mut().ok().map(Entropy::fork),
    };
    let version = ProductVersion::parse(start.version).ok();
    let process = logs::Process::of(parsed);
    let filter = logs::filter_of(settings);
    let file = version.as_ref().map_or(Ok(None), |version| {
        logs::file_of(binary, process, version, home, settings, clock)
    });
    let refused = filter.as_ref().err().or(file.as_ref().err()).cloned();
    let installed = logs::install(logs::Logs {
        filter: filter.unwrap_or_else(|_| "info".to_owned()),
        file: file.ok().flatten(),
        to: process.to(),
        settings,
        events: log_events,
        masks,
        keys,
        product: start.product,
        handles,
    });
    if let Some(refused) = refused {
        tracing::error!(code = refused.code, "{}", refused.message);
        return Err(ExitCode::FAILURE);
    }
    if let Some(home) = home {
        crash_report::record_panics(
            home.root().join(CRASH_FOLDER),
            format!("{binary} {}", start.version),
            clock,
            masks.clone(),
        );
    }
    Ok((installed, entropy))
}

/// What the command line asks for: a hand-written command, a standalone
/// Product command, or one generated from the catalog.
enum Parsed {
    HandWritten(Command),
    Standalone(Box<dyn StandaloneCall>),
    Generated(Call),
}

/// `start`'s environment with the deployment variables a service passes
/// to `daemon launched` as arguments, since a logon task sets none; only
/// those a service passes are taken.
fn with_passed_variables(
    environment: &BTreeMap<OsString, OsString>,
    parsed: &Parsed,
) -> BTreeMap<OsString, OsString> {
    let mut environment = environment.clone();
    if let Parsed::HandWritten(Command::Daemon {
        command: DaemonCommand::Launched {
            environment: passed,
            ..
        },
        ..
    }) = parsed
    {
        for pair in passed {
            if let Some((name, value)) = pair.split_once('=')
                && goodfetch_engine::daemon::service::PASSED_VARIABLES.contains(&name)
            {
                environment.insert(name.into(), value.into());
            }
        }
    }
    environment
}

/// Whether `parsed` records the executable in the list of installed
/// executables: every command but `daemon launched`.
fn records_the_executable(parsed: &Parsed) -> bool {
    !matches!(
        parsed,
        Parsed::HandWritten(
            Command::Daemon {
                command: DaemonCommand::Launched { .. },
                ..
            } | Command::BrowserHost(_)
        )
    )
}

/// Builds a [`DriverSlot`] filled with the carried Secret providers (`env:`,
/// `keychain:`, `secretfile:`) for a standalone CLI command that downloads
/// artifacts without starting an [`Engine`], so `browser.mirror` can resolve
/// `tls.client_certificates` keys (ADR 0042, issue 3787).
pub(super) fn carried_driver_slot(dependencies: Dependencies, owner: Arc<TaskOwner>) -> DriverSlot {
    let audit = Arc::new(AuditLog::of(&dependencies.home, None, Arc::clone(&owner)));
    let secrets = Secrets::new(
        Carried {
            environment: dependencies.environment,
            keychain: dependencies.keychain,
            home: dependencies.home,
            entropy: dependencies.entropy,
        },
        audit,
        owner,
        dependencies.clock,
    );
    let slot = DriverSlot::default();
    slot.fill(&secrets);
    slot
}

/// Runs the command `parsed` asks for on `engine`, once the executable is
/// set up, among `own` commands, with the `skills` and `starters` it
/// carries.
fn run(
    parsed: Parsed,
    (engine, dependencies): (&Engine, Dependencies),
    settings: &Result<Resolved, SettingsError>,
    start: &Start,
    environment: &BTreeMap<OsString, OsString>,
    human: &Human,
) -> ExitCode {
    let home = dependencies.home.clone();
    let machine = daemon::Machine::new(
        engine.identity(),
        &home,
        environment,
        std::env::current_exe().ok(),
        dependencies.clock,
        settings,
    );
    if records_the_executable(&parsed) {
        machine.record();
    }
    let command = match parsed {
        Parsed::Generated(call) => return call.run(engine, dependencies, &machine, human),
        Parsed::Standalone(call) => return call.run(engine, dependencies, &machine, human),
        Parsed::HandWritten(command) => command,
    };
    match command {
        // Printed before the executable is set up (`main`).
        Command::PrintedCommandLine { .. } => {
            command_line::print(engine.identity().product, start.commands)
        }
        Command::AttachedEngine { .. } => run_attached(engine, dependencies, &machine),
        Command::Browser { command, .. } => match command {
            BrowserCommand::Install { names, json } => {
                browsers::install(&machine, dependencies, (&names, json), human)
            }
            BrowserCommand::Clean { dry_run, json } => {
                browsers::clean(&machine, (dry_run, json), human)
            }
        },
        Command::BrowserHost(arguments) => {
            browser_host::run(&arguments, engine, dependencies, &machine)
        }
        Command::Config { command, .. } => {
            config_command(command, (engine, dependencies), &machine, human)
        }
        Command::Convert(arguments) => {
            convert::run(arguments, engine, dependencies, &machine, human)
        }
        Command::Doctor {
            json, include_urls, ..
        } => doctor::doctor(&machine, json, include_urls),
        Command::Init(arguments) => init::init(
            start.starters,
            start.deploy_templates,
            arguments,
            engine.identity(),
            human,
        ),
        Command::Daemon { command, .. } => {
            daemon_command(command, engine, dependencies, &machine, human)
        }
        Command::Mcp { arguments, .. } => {
            mcp::run(&arguments, engine, dependencies, &machine, start.skills)
        }
        Command::Runs { command, .. } => runs_command(command, &machine, engine, human),
        Command::Usage { command, .. } => {
            warn_of_a_temporary_ledger(&home, human);
            usage_command(command, engine, dependencies, &machine, human)
        }
        Command::Audit { command, .. } => {
            audit::run(command, engine, dependencies, &machine, human)
        }
        Command::Certs { command, .. } => {
            certs::run(command, engine, dependencies, &machine, human)
        }
        Command::Identity { command, .. } => {
            saved_identities::run(command, engine, dependencies, &machine, human)
        }
        Command::Plugin { command, .. } => plugin::run(
            command,
            engine,
            dependencies,
            &machine,
            start.plugin_suites,
            human,
        ),
        Command::NeedsYou { command, .. } => needs_you::run(
            command,
            (engine, dependencies),
            &machine,
            start.commands.answers,
            human,
        ),
        Command::Recipe { command, .. } => {
            recipe::run(command, engine, dependencies, &machine, human)
        }
        Command::Session { command, .. } => {
            session_command(command, engine, dependencies, &machine, human)
        }
        Command::Skill { command, .. } => command.run(start.skills, environment, human),
        Command::UpgradeFiles { from, json, .. } => {
            upgrade::upgrade(engine.identity(), &home, from.as_deref(), json, human)
        }
    }
}

fn config_command(
    command: ConfigCommand,
    engine_deps: (&Engine, Dependencies),
    machine: &daemon::Machine<'_>,
    human: &Human,
) -> ExitCode {
    let ConfigCommand::Explain {
        keys,
        settings,
        project,
        json,
        daemon,
        attached: _,
    } = command;
    let choice = if daemon {
        Choice::Daemon
    } else {
        Choice::Attached
    };
    config::explain(
        engine_deps,
        machine,
        choice,
        &config::Explain {
            keys,
            settings: settings.run_layer(),
            project,
            json,
        },
        human,
    )
}

/// Runs the `usage` command `command`.
fn usage_command(
    command: UsageCommand,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &daemon::Machine<'_>,
    human: &Human,
) -> ExitCode {
    let command = match command {
        UsageCommand::Generated(joining) => {
            return joining.call().run(engine, dependencies, machine, human);
        }
        UsageCommand::Own(command) => command,
    };
    let OwnUsageCommand::Raise {
        scope,
        scope_id,
        usage_kind,
        currency,
        period,
        amount,
        json,
        engine: flags,
    } = command;
    let params = goodfetch_protocol::usage::UsageRaiseParams {
        scope,
        scope_id,
        usage_kind,
        currency,
        period,
        amount,
    };
    usage::raise(
        engine,
        dependencies,
        (machine, flags.choice()),
        (&params, json),
        human,
    )
}

/// Runs the `session` command `command`.
fn session_command(
    command: SessionCommand,
    engine: &Engine,
    dependencies: Dependencies,
    machine: &daemon::Machine<'_>,
    human: &Human,
) -> ExitCode {
    let command = match command {
        SessionCommand::Generated(joining) => {
            return joining.call().run(engine, dependencies, machine, human);
        }
        SessionCommand::Own(command) => command,
    };
    let OwnSessionCommand::Live {
        session,
        origins,
        mode,
        ttl,
        json,
        engine: flags,
    } = command;
    session_live::live(
        engine,
        dependencies,
        (machine, flags.choice()),
        session,
        origins,
        mode,
        ttl,
        json,
        human,
    )
}

fn runs_command(
    command: RunsCommand,
    machine: &Machine,
    engine: &Engine,
    human: &Human,
) -> ExitCode {
    let Ok(folder) = std::env::current_dir() else {
        tracing::error!("the working folder cannot be read");
        return ExitCode::FAILURE;
    };
    match command {
        RunsCommand::Reindex { paths, json } => runs::reindex(machine, &folder, paths, json, human),
        RunsCommand::Adopt {
            paths,
            from_member,
            json,
        } => runs::adopt(
            machine,
            &folder,
            paths,
            from_member.as_deref(),
            engine,
            json,
            human,
        ),
    }
}

/// Warns when the Usage ledger sits on a temporary filesystem, where it is
/// lost on each restart and period Limits start again silently, as in a
/// container without a persistent volume (ADR 0041).
fn warn_of_a_temporary_ledger(home: &Home, human: &Human) {
    let ledger = home.usage_ledger();
    if let Some(kind) = goodfetch_engine::ledger::temporary_filesystem(&ledger) {
        human.warning(&format!(
            "the Usage ledger `{}` is on a temporary filesystem ({kind}): it is lost when the machine or container restarts, and period Limits start again; keep Goodfetch home on a persistent volume, or set GOODFETCH_HOME to one",
            ledger.display()
        ));
    }
}

/// Prints the age notice on stderr when it is due for an executable
/// released on `release_date` (ADR 0030), at the time `clock` reads.
fn age_notice(release_date: Option<&str>, home: &Home, identity: &Identity, clock: Clock) {
    let Some(released) = release_date.and_then(|date| date.parse::<jiff::civil::Date>().ok())
    else {
        return;
    };
    match AgeNotice::new(home, identity.clone()).due(released, clock.wall()) {
        Ok(Some(line)) => output::note(&line),
        Ok(None) => {}
        Err(error) => tracing::debug!(%error, "the age notice was not recorded"),
    }
}

/// The command line of `product`'s executable, whose own commands are
/// `own`, without its version: its commands, flags and help, from which the
/// Feature inventory generates its `command:` Features (ADR 0072). Every
/// command in it is built, so reading its subcommands reads them all.
///
/// # Examples
///
/// ```
/// use goodfetch_collie::executable::{OwnCommands, command};
/// use goodfetch_protocol::catalog::Product;
///
/// assert_eq!(
///     command(Product::Collie, OwnCommands::COLLIE).get_name(),
///     "goodfetch-collie"
/// );
/// ```
#[must_use]
pub fn command(product: Product, own: OwnCommands) -> clap::Command {
    let (mut command, _) = command_line(product, own);
    command.build();
    command
}

/// The command line [`main`] parses, whose commands clap builds as it
/// reaches them: the hand-written commands, and those generated from the
/// catalog for every namespace no hand-written group takes, `own` among
/// them written by hand.
fn command_line(product: Product, own: OwnCommands) -> (clap::Command, Generated) {
    let binary = product.executable_name();
    let about = match product {
        Product::Collie => "Collie, Goodfetch's Product for browser automation.",
        Product::Foxhound => "Foxhound, Goodfetch's Product for crawling, which contains Collie.",
    };
    // `--color` stays the root's own: global at the root, clap would copy it
    // into every command group on each parse (see `ColourFlag`).
    let hand_written = CommandLine::command()
        .mut_arg(COLOR, |colour| colour.global(false))
        .name(binary)
        .bin_name(binary)
        .about(about);
    let generated = Generated::beside(product, own, &hand_written);
    (generated.add_to(hand_written), generated)
}

fn run_attached(
    engine: &Engine,
    dependencies: Dependencies,
    machine: &daemon::Machine<'_>,
) -> ExitCode {
    // Settings it cannot read leave their defaults here: the engine refuses
    // its Client's calls with their Error code, on the Connection.
    let settings = machine.settings().ok();
    // In the per-install layout the Daemon alone writes run state: the
    // Attached engine hands its Runs to it (ADR 0002).
    let daemon = if daemon::per_install(settings) {
        match machine.reach_for_relay() {
            Ok(reach) => Some(reach),
            Err(failure) => return failure.report(),
        }
    } else {
        None
    };
    // An Attached engine that runs its Runs itself serves the ops listener
    // `ops.attached_address` asks for; one that hands them to the Daemon
    // opens none.
    let ops = if daemon.is_none() {
        match attached_ops::AttachedOps::asked(settings, machine) {
            Ok(ops) => ops,
            Err(exit) => return exit,
        }
    } else {
        None
    };
    let runtime = runtime::multi_thread(runtime::Threads::of(settings));
    let served = runtime.block_on(async {
        if let Some((endpoint, token)) = daemon {
            return match transport::connect_daemon(&endpoint).await {
                Ok(connection) => {
                    Engine::relay_attached(Network::Os, connection, token.expose().to_owned())
                        .await
                        .map_err(|error| error.to_string())
                }
                Err(error) => Err(format!("the Daemon at {endpoint} does not answer: {error}")),
            };
        }
        match &ops {
            Some(ops) => {
                let listening = ops.listen().await?;
                ops.engine(engine)
                    .run_attached_with_ops(Network::Os, dependencies, listening)
                    .await
            }
            None => engine.run_attached(Network::Os, dependencies).await,
        }
        .map_err(|error| error.to_string())
    });
    // Tokio's stdin reads on a blocking thread that only new input wakes, so
    // the runtime is not waited for once the Connection has closed.
    runtime.shutdown_background();
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "the Attached engine failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
