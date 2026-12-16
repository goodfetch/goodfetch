//! `xtask`: Goodfetch's release and CI tool, one deep module behind a small
//! command line (spec #130). The workflows and `just` call it; it is never a
//! test-setup tool (ADR 0062). Every command works on the workspace in the
//! current folder. A check exits with 0 when it passes, 1 with its findings,
//! and 2 when it could not reach a verdict.
//!
//! Each command's arguments and dispatch live in its module; this file names
//! the commands and reads the environment. The `results` commands span the
//! store's readers (`allure`, `ceiling`, `scan`), so their dispatch is here.
//!
//! Size: single CLI entry point listing every `xtask` subcommand and delegating
//! all behavior to dedicated per-command modules.

#![expect(
    clippy::cast_precision_loss,
    reason = "xtask counters, timings, and byte sizes are small telemetry integers well below 2^52"
)]

mod acceptance;
mod advisories;
mod affected;
mod agents_drift;
mod all_green;
mod allure;
mod api_baseline;
mod api_check;
mod artifacts;
mod bisect;
mod browser_releases;
mod budgets;
mod ceiling;
mod check;
mod child_cargo;
mod child_cargo_guard;
mod chromium;
mod clients;
mod codegen;
mod commit_messages;
mod compat;
mod container_rm;
mod containment;
mod counts;
mod dco;
mod dependency_direction;
mod deploy_templates;
mod docs_samples;
mod docs_site;
mod egress;
mod environment;
mod evict_caches;
mod existing_code;
mod expect_invariant;
mod features;
mod fixture_size;
mod flake_check;
mod floor_guard;
mod foxhound_module;
mod foxhound_side;
mod gate;
mod gate_key;
mod gate_narrowed;
mod git;
mod github;
mod http;
mod image_pins;
mod interrupted_locks;
mod issues;
mod journeys;
mod judged_commits;
mod junit;
mod junit_summary;
mod justfile;
mod kennel;
mod known_failures;
mod lazyfs;
mod license_allowlist;
mod lint;
mod live_checks;
mod load_proofs;
mod markdown;
mod mask_writers;
mod mcp;
mod metadata;
mod mocking_lockfile;
mod models;
mod modules;
mod nextest_parity;
mod no_retry;
mod notices;
mod os_services;
mod output;
mod output_scans;
mod owners;
mod package_dependencies;
mod perf;
mod pgo;
mod phase_env;
mod pinned;
mod probes;
mod product_version;
mod products;
mod quarantine;
mod quiet_host;
mod rate;
mod received_requests;
mod recordings;
mod register;
mod release;
mod release_suite;
mod repeat;
mod results;
mod rss;
mod runners;
mod runtimes;
mod rust_source;
mod scan;
mod scorecard;
mod screenshots;
mod sdk_api;
mod sdk_manifests;
mod seccomp;
mod semver_checks;
mod size;
mod soak;
mod static_pie;
mod stress;
mod sweep_target;
mod targets;
mod telemetry;
mod test_facts;
mod test_seams;
mod test_slice;
mod test_tiers;
mod test_tools;
mod tlc;
mod tree;
mod watchlist;
mod wording;
mod workflow;
mod workflow_policy;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory as _, Parser, Subcommand};

use environment::Environment;

#[derive(Parser)]
#[command(name = "xtask", about = "Goodfetch's release and CI tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The pinned advisory snapshot the gate's `just audit` reads offline
    /// (ADR 0064).
    Advisories {
        #[command(subcommand)]
        command: advisories::Command,
    },
    /// Prints which jobs of the pull-request tier a change needs and what
    /// each test runner selects, as `key=value` lines (ADRs 0032 and 0061).
    Affected(affected::Arguments),
    /// Fails on stale `just` recipe references, broken local Markdown links,
    /// or missing `.agents/skills/` pointers in repository agent instructions
    /// (`AGENTS.md` and `docs/agents/*.md`; spec #4542 / #4547).
    AgentsDrift,
    /// The "all green" check: every needed job succeeded, and no earlier
    /// attempt of the run had a failed test step (ADR 0064).
    AllGreen(all_green::Arguments),
    /// The API breakage check (ADR 0030): fails on a break of a stable
    /// catalog entry or `--json` output type since the previous release's
    /// commit that `compat/api.toml` names, unless the file announces it.
    ApiCheck,
    /// The released artifacts of `compat/releases.toml`, both Products'
    /// files of each release, kept by digest with their verified attestation
    /// for the skew and upgrade tests (ADR 0066).
    Artifacts {
        #[command(subcommand)]
        command: artifacts::Command,
    },
    /// Writes the release table the version check grades browser builds
    /// against, from Chromium Dash's milestone schedule and Mozilla's release
    /// calendar (ADR 0035).
    BrowserReleases(browser_releases::Arguments),
    /// The budget check (ADR 0061): opens or updates one `needs-triage`
    /// issue per suite or job whose median of its last 20 runs in its own
    /// tier, read from the results store, is past its budget in TESTING.md;
    /// never fails.
    Budgets(budgets::Arguments),
    /// The Goodfetch Chromium's gate tooling (ADR 0074).
    Chromium {
        #[command(subcommand)]
        command: chromium::Command,
    },
    /// The Client conformance case list under `conformance/clients/` (ADR
    /// 0069).
    Clients {
        #[command(subcommand)]
        command: clients::Command,
    },
    /// Regenerates every file generated from `goodfetch-protocol`'s types:
    /// the JSON Schema bundle and catalog file, each Product's projection,
    /// the names only Foxhound carries, the namespaces of the commands
    /// Collie's executable generates, the cargo-deny `wrappers` list and each
    /// SDK package's `generated/` layer (ADR 0038).
    Codegen(codegen::Arguments),
    /// The floor guard (ADR 0140): fails on what the change from the merge base
    /// of `--base` and `--head` to `--head` does to the Quality register's Floor,
    /// unless a `Quality-change:` trailer names it.
    FloorGuard {
        /// The branch the change merges into.
        #[arg(long)]
        base: String,
        /// The change's head commit.
        #[arg(long)]
        head: String,
    },
    /// Fails on a commit from `--base` to `--head`, merges and the ancestors
    /// of `--since` aside, whose subject is not a Conventional Commit
    /// (CONTRIBUTING.md).
    CommitMessages {
        /// The pull request's base commit.
        #[arg(long)]
        base: String,
        /// The pull request's head commit.
        #[arg(long)]
        head: String,
        /// The recorded starting point: it and its ancestors are not judged.
        #[arg(long)]
        since: String,
        /// The gate's records (`ci/gate-records.sh`): the commits judged
        /// green there before are not judged again, and those judged green
        /// now are recorded there.
        #[arg(long)]
        records: Option<std::path::PathBuf>,
    },
    /// The Compatibility corpus under `compat/` (ADR 0066).
    Compat {
        #[command(subcommand)]
        command: compat::Command,
    },
    /// Fails unless every generated contract of Collie's is in Foxhound's,
    /// unchanged (ADR 0094).
    Containment,
    /// Fails on any Rust container `rm` invocation that omits `--volumes` or
    /// `-v`, preventing anonymous Podman volume leaks (spec #4542 / #4543).
    ContainerRm,
    /// The Counted work of each row of the Quality register, on its
    /// benchmark, against its limit (ADR 0140).
    Counts(counts::Arguments),
    /// Fails on a commit from `--base` to `--head`, merges aside, without a
    /// Developer Certificate of Origin sign-off by its author (ADR 0018).
    Dco {
        /// The pull request's base commit.
        #[arg(long)]
        base: String,
        /// The pull request's head commit.
        #[arg(long)]
        head: String,
        /// The gate's records (`ci/gate-records.sh`): the commits judged
        /// green there before are not judged again, and those judged green
        /// now are recorded there.
        #[arg(long)]
        records: Option<std::path::PathBuf>,
    },
    /// Fails on raw `Command::new` Cargo spawns in test suites or `xtask/src/`
    /// outside the sanctioned `child_cargo` launcher modules (spec #4301 / #4305).
    ChildCargo,
    /// Enforces strictly non-growing per-crate debt ratchets from
    /// `ci/debt-ratchets.toml` for module-level `clippy::disallowed_*`
    /// expectations, `Size:` header files, and non-module `#[cfg(test)]` items
    /// in production `src/` (`OD-21`).
    DebtRatchets,
    /// Fails on a dependency against the workspace's enforced directions.
    DependencyDirection,
    /// Fast 5x isolated replay of a single failing test under locked zero-retry
    /// (`just flake-check`; spec #4186, #4204): reports pass/fail split and
    /// exact seeds without modifying any gate verdict or record.
    FlakeCheck(flake_check::Arguments),
    /// Renders deployment templates from `packaging/deploy/` through the same
    /// function `init --deploy` calls, for docs guides and smoke runs
    /// (spec #583, issue 1262; ADR 0049).
    DeployTemplates {
        #[command(subcommand)]
        command: deploy_templates::Command,
    },
    /// Fails on any production file carrying an unratcheted blanket
    /// `#![allow|expect(clippy::disallowed_methods)]` waiver or any stale
    /// ratchet entry (`OD-02` / `OD-03` / `OD-11`).
    DisallowedMethods,
    /// The docs code samples (ADRs 0068 and 0097): `extract` writes each
    /// sample of each Product's rendering of the docs pages, and of each
    /// package's README, under `target/docs-samples/`, with a manifest, and
    /// fails on a code block that carries the other Product's names.
    DocsSamples {
        #[command(subcommand)]
        command: docs_samples::Command,
    },
    /// The docs site (ADR 0097): `render` writes the source tree Docusaurus
    /// builds in `website/` under `target/docs-site/source/`, each Product's
    /// section rendered with its names and the root's pages beside them.
    DocsSite {
        #[command(subcommand)]
        command: docs_site::Command,
    },
    /// ADR 0043's outbound-traffic deny in CI and its Egress canary.
    Egress {
        #[command(subcommand)]
        command: egress::Command,
    },
    /// Once the repository's caches pass 9 GB, deletes the least recently
    /// used ones that are not the pull-request tier's Linux caches until they
    /// fit (ADR 0061).
    EvictCaches(evict_caches::Arguments),
    /// An issue's `Existing code` list checked against `main`, and the sweep
    /// that sets aside a `ready-for-agent` issue whose evidence moved (ADR
    /// 0144).
    ExistingCode {
        #[command(subcommand)]
        command: existing_code::Command,
    },
    /// Fails on any production `.expect("...")` string literal under `crates/`
    /// that does not start with `"invariant: "` (STYLE.md), and also runs the
    /// production SQLite / `RunState` `Result` drop check (`CD-04`) and the
    /// positional tuple-packing check (`OD-03`).
    ExpectInvariant,
    /// The incremental local gate (ADR 0135): which steps of `just
    /// pre-merge all` a run on a descendant of a gated head reruns, and
    /// each step's recorded result.
    Gate {
        #[command(subcommand)]
        command: gate::Command,
    },
    /// The Feature inventory's declarations and its Feature check (ADRs 0072
    /// and 0075).
    Features {
        #[command(subcommand)]
        command: features::Command,
    },
    /// Fails on any file over 256 KiB under a `fixtures/` folder (ADR 0062).
    FixtureSize,
    /// Fails on a container image a workflow runs that is not pinned by
    /// digest: in a workflow, an action, a Containerfile, a pin file or a
    /// script (ADR 0067).
    ImagePins,
    /// The Journey catalog under `journeys/` (ADR 0063).
    Journeys {
        #[command(subcommand)]
        command: journeys::Command,
    },
    /// Appends the failed tests of a job's JUnit files to its summary page,
    /// each with its failure's first lines and its seeds; fails on a JUnit
    /// file it cannot read (ADR 0061).
    JunitSummary(junit_summary::Arguments),
    /// Fails when the Kennel's workspace manifest drifts from the root's: its
    /// `[workspace.lints]`, the version of a dependency both declare, or its
    /// `rust-version` (ADR 0141).
    KennelManifest,
    /// The Known-failure ratchet (`ci/known-failures.toml`, ADR 0135): validates
    /// the manifest and fails if any recorded known failure unexpectedly passes.
    KnownFailures {
        #[command(subcommand)]
        command: known_failures::Command,
    },
    /// LazyFS, built from pinned source archives, which power-cuts a real
    /// executable on Linux (ADR 0060).
    Lazyfs {
        #[command(subcommand)]
        command: lazyfs::Command,
    },
    /// An issue's acceptance criteria checked for proofs under artificial
    /// load (`stress-ng`, busy loops, runs in a row), which TESTING.md never
    /// asks of a flaky or timing fix.
    LoadProofs {
        #[command(subcommand)]
        command: load_proofs::Command,
    },
    /// Fails on a writer in a Product's crates that the Mask's list of writers
    /// does not hold as it is found (spec #564).
    MaskWriters,
    /// Fails on any production Rust code that reads past an interrupted lock
    /// or bypasses a crate's `sync` module (ADR 0148).
    InterruptedLocks,
    /// MCP conformance expected-failures and client matrix checks (ADR 0070).
    Mcp {
        #[command(subcommand)]
        command: mcp::Command,
    },
    /// Declarative parallel lint runner across all lint profiles (`all`,
    /// `documents`, `drift`, `types`, `fmt`; spec #4334, #4335).
    Lint(lint::Arguments),
    /// Fails when `uv.lock` holds a mocking library such as pytest-mock (ADR 0062).
    MockingLockfile,
    /// Checks the model manifest, `test-support/fixtures/models.toml`, for
    /// models that retire within 30 days (ADR 0065).
    Models {
        #[command(subcommand)]
        command: models::Command,
    },
    /// Fails on an import between top-level modules that a crate's
    /// `modules.toml` does not allow, and on a long file that does not say
    /// why it is one concern (ADR 0126).
    Modules {
        /// The Cargo workspace to check, from the repository's root: the
        /// root's own by default, `kennel` for the Kennel's (ADR 0141).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Fails when `.config/nextest.toml` (`leak-timeout` and Quick
    /// `slow-timeout`) drifts from `docs/testing/` (#4234).
    NextestParity,
    /// Fails on any setting, flag, variable or workflow pattern that retries a
    /// test (ADRs 0064 and 0074).
    NoRetry,
    /// Builds the third-party notice inventory: every dependency of Cargo,
    /// npm and Python, and every input each `third-party.toml` declares,
    /// with its license and where its source is; fails on a license ADR
    /// 0018's allowlist refuses for its use (ADRs 0018, 0043 and 0047).
    Notices(notices::Arguments),
    /// Fails on an upload of a job's outputs that does not follow a passing
    /// `gitleaks` scan of what it uploads (ADR 0067).
    OutputScans,
    /// The real OS services the tests meet: the extra loopback addresses and
    /// the Secret Service (ADR 0059).
    OsServices {
        #[command(subcommand)]
        command: os_services::Command,
    },
    /// Fails when an npm or PyPI package under `sdks/`, `adapters/` or
    /// `integrations/` depends on a package of the other Product, or on a
    /// Product's package when it is the Collie client package (ADR 0095).
    PackageDependencies,
    /// The Performance budget of a change (ADR 0071): counted figures against
    /// the base, measured in one job.
    Perf {
        #[command(subcommand)]
        command: perf::Command,
    },
    /// The profile-guided release build of the Linux musl executables
    /// (ADR 0057's note of 2026-11-14): its committed profile and order
    /// file, made again, checked and timed.
    Pgo {
        #[command(subcommand)]
        command: pgo::Command,
    },
    /// Runs the consolidated fast static checks for `.githooks/pre-push` in one
    /// invocation (`modules`, `dependency-direction`, `received-requests`,
    /// `mask-writers`, `interrupted-locks`, `wording`, `register check`,
    /// `no-retry`, `test-tiers --rust-only`, `debt-ratchets`, and
    /// `test-seams`), reporting every failure.
    PrePushStatic,
    /// Confinement and browser-sandbox probe generation and checking (ADR 0067).
    Probes {
        #[command(subcommand)]
        command: probes::Command,
    },
    /// The test quarantine list, `quarantine.toml` (ADR 0064).
    Quarantine {
        #[command(subcommand)]
        command: quarantine::Command,
    },
    /// The Quality register of `TESTING.md` (ADR 0140).
    Register {
        #[command(subcommand)]
        command: register::Command,
    },
    /// Fails on a test that reads the Proving ground's requests other than
    /// through `ReceivedRequests`, which says whether a count keeps the
    /// engine's robots.txt reads and the browser's icons (ADRs 0064 and 0086).
    ReceivedRequests,
    /// The committed Model recordings and their matrix (ADR 0065).
    Recordings {
        #[command(subcommand)]
        command: recordings::Command,
    },
    /// A release's preparation (spec #130): the Product version in every
    /// released manifest of both Products.
    Release {
        #[command(subcommand)]
        command: release::Command,
    },
    /// The Release suite's manual-dispatch runs while the repository is
    /// private (ADR 0108).
    ReleaseSuite {
        #[command(subcommand)]
        command: release_suite::Command,
    },
    /// Prints, as a JSON object of each runner's commands, the arguments that
    /// make each runner run the chosen tests `--count` times, whatever each run's
    /// result (ADR 0064): the diagnostic runs and the daily test-health job.
    Repeat(repeat::Arguments),
    /// The results store, `test-results` (ADR 0064).
    Results {
        #[command(subcommand)]
        command: ResultsCommand,
    },
    /// The resident-memory check (ADRs 0071, 0094 and 0134): each
    /// scenario's peak on each Product's executable, held to its ceiling.
    Rss {
        #[command(subcommand)]
        command: rss::Command,
    },
    /// Fails on a member of an SDK's manifest that serves no catalog
    /// operation, or one only a person may call, such as `usage.raise`
    /// (ADRs 0041, 0080), two members of one receiver for one entry, a
    /// member with no entry not spelled from its words and form, a line
    /// naming a member the generator writes, and a member another SDK lacks
    /// on a receiver both list unless its line says why (ADR 0099).
    SdkManifests,
    /// The TypeScript and Python SDK packages' API breakage check (ADRs
    /// 0030, 0069): API Extractor on each TypeScript package's entry points
    /// and Griffe on each Python package's modules, testing ones included,
    /// against the previous release's commit `compat/api.toml` names; fails
    /// on a break the file does not announce as `typescript <entry> <name>`
    /// or `python <module> <name>`.
    SdkApi,
    /// Fails on a public hand-written member an SDK exports that its
    /// manifest does not list, and on a line naming no hand-written member
    /// the SDK exports (ADRs 0069, 0099).
    SdkExports,
    /// The container seccomp profile generator and drift check (ADR 0049;
    /// issue 1260): Docker's default profile at the pinned moby version plus
    /// Chromium's three user-namespace rules.
    Seccomp {
        #[command(subcommand)]
        command: seccomp::Command,
    },
    /// The Rust crates' API breakage check (ADRs 0030, 0069, 0095):
    /// cargo-semver-checks on `goodfetch-collie-client`, `goodfetch-collie`
    /// and `goodfetch-foxhound`, their testing kits included, against the
    /// previous release's commit `compat/api.toml` names; fails on a break
    /// the file does not announce as `rust <crate> <lint>`.
    SemverChecks,
    /// Reference screenshots (ADR 0073).
    Screenshots {
        #[command(subcommand)]
        command: screenshots::Command,
    },
    /// Fails when `ci/runtimes.toml`, the SDKs' runtime matrix, misses a
    /// runtime ADR 0069 lists or places one in a suite the ADR does not run
    /// it in, or when a job step names no set of it or installs none of its
    /// runtimes. `xtask runtimes export` reads the matrix for `ci/host/runtimes.sh`.
    Runtimes {
        #[command(subcommand)]
        command: Option<runtimes::Command>,
    },
    /// Each Product's Size budget (ADRs 0057 and 0087): measures built files
    /// and writes one table of their sizes.
    Size {
        #[command(subcommand)]
        mode: size::Command,
    },
    /// On-demand multi-hour soaks and endurance/scaling benchmarks (`Spec #4668`).
    Soak {
        #[command(subcommand)]
        command: soak::Command,
    },
    /// Fails on bare `let _ =` discarding the `Result` of `rusqlite`
    /// `execute`/`execute_batch`/`commit`/`transaction` or `run.state().write`
    /// calls in production Rust code (CD-04).
    SqliteResultDrops,
    /// Fails on a Product's executable built for a static musl target that is
    /// no static-PIE with packed relative relocations (ADR 0024).
    StaticPie {
        /// The Rust target the cell built for; nothing is read for one that
        /// is no `*-linux-musl` target.
        #[arg(long)]
        target: String,
        /// The TOML manifest naming each built file's Product, target, kind
        /// and path, as `xtask size` reads it.
        #[arg(long)]
        files: PathBuf,
    },
    /// The stress run before merge (ADR 0064): each new
    /// or changed test runs 20 times, and a test taken off the quarantine
    /// list 200 times.
    Stress {
        #[command(subcommand)]
        command: stress::Command,
    },
    /// Removes the dead build units of a Cargo target folder, those whose
    /// fingerprint no build has read for `--unused-hours` or since the day
    /// before `--read-since`, and keeps whole every unit a build read, which
    /// the next build reuses. With `--free-gb`, it removes the least recently
    /// read units of the folders given, none read in the last `--keep-hours`,
    /// only while their file systems have less free space than that line.
    SweepTarget(sweep_target::Arguments),
    /// Automated `T3` red-run triage (`just t3-triage <runner> <test-id>`;
    /// ADR 0064 & ADR 0135, `#4217`): 5x isolated flake filter followed by
    /// single-test `git bisect --first-parent` for deterministic regressions.
    T3Triage(bisect::T3TriageArguments),
    /// Automatically triages failing test cases from `T3` JUnit XML outputs.
    TriageFromJunit(bisect::TriageFromJunitArguments),
    /// The Performance targets report (ADR 0134): each target's figure on
    /// this machine, met or missed, never published and gating nothing.
    Targets {
        #[command(subcommand)]
        command: targets::Command,
    },
    /// Fails on a setting that could turn telemetry on and on an analytics
    /// client in `Cargo.lock`, `uv.lock` or `pnpm-lock.yaml` (ADR 0043).
    Telemetry,
    /// Fails on any unlisted `*_for_test` production seam or any retired
    /// `ScriptedBrowsers` / `Launcher::scripted` reference across the
    /// workspace (`docs/testing/dependencies-in-tests.md`, spec #4190).
    TestSeams,
    /// Multi-axis test slicing across cargo nextest, Vitest, pytest, and
    /// Playwright by product, surface, cost tier, module/area, milestone, or
    /// single test (#4208).
    TestSlice(test_slice::Arguments),
    /// Fails when any workspace `tests/it/` integration module lacks a cost
    /// tier classification (`hermetic`, `browser`, `container`, `heavy`) or
    /// belongs to more than one tier in `.config/nextest.toml`, or when any
    /// required suite profile (`t2`, `smoke`, `t3`) is missing (#4207).
    TestTiers {
        /// Check only Rust nextest/doctest tiers, skipping Vitest workspace listing.
        #[arg(long)]
        rust_only: bool,
        /// Print the canonical `.config/nextest.toml` `default-filter` expression
        /// for a Rust cost tier (`hermetic`, `browser`, `container`, `heavy`)
        /// or the workspace `proptest` filterset instead of running the completeness check.
        #[arg(long, value_enum)]
        print_filter: Option<test_tiers::PrintFilterKind>,
    },
    /// Builds the commit's executables that tests run with the tests' own
    /// Cargo profile and writes the test tool manifest of their paths, which
    /// `just test` puts in `GOODFETCH_TEST_TOOLS` (ADRs 0062 and 0094), and
    /// reads a tool's path in one.
    TestTools {
        #[command(subcommand)]
        command: test_tools::Command,
    },
    /// The TLA+ models' model checking with TLC, on the pinned pair of TLA+
    /// tools (ADR 0060).
    Tlc {
        #[command(subcommand)]
        command: tlc::Command,
    },
    /// Fails on non-test production functions or methods that pack positional
    /// tuples in their parameter list outside the shrink-only baseline ratchet
    /// (`OD-03`).
    TuplePacking,
    /// The watchlist job (story 61): opens one `watchlist` issue for each
    /// vendor webappanalyzer or Scrapfly's Antibot-Detector lists that no
    /// block-detection rule covers, reading their names only (ADR 0035).
    Watchlist(watchlist::Arguments),
    /// Fails on a term of `wording.toml` in the prose of any text published
    /// about either Product (ADRs 0035 and 0097).
    Wording,
    /// Fails on a job off GitHub's standard hosted runners, on
    /// `pull_request_target` or a `workflow_run` job that checks out a pull
    /// request's code, on a workflow whose top-level `permissions:` is not
    /// `{}`, and on a `uses:` not pinned by commit or digest (ADR 0108).
    WorkflowPolicy,
}

#[derive(Subcommand)]
enum ResultsCommand {
    /// Writes the inputs of the Allure Report 3 build from the store: each
    /// test's latest result, one history point per run attempt and the
    /// report's configuration (ADR 0064).
    Allure {
        /// A checkout of the results store.
        #[arg(long)]
        store: PathBuf,
        /// The folder to write, emptied first; run `allure generate results
        /// --config allurerc.json` in it.
        #[arg(long)]
        out: PathBuf,
    },
    /// Prints `minutes=<n>` (the month's Linux-equivalent minutes of the
    /// test-health ceiling) and `admitted=<true|false>` for a run about to
    /// start, and writes a skip to `--summary` (ADRs 0064, 0072 and 0108).
    Ceiling {
        /// A checkout of the results store.
        #[arg(long)]
        store: PathBuf,
        #[arg(long, value_enum)]
        run: ceiling::Run,
        /// The hosted jobs the run would start, each held to its timeout.
        #[arg(long, default_value_t = 1)]
        jobs: u64,
        /// Today's date in UTC, `YYYY-MM-DD`, whose month is counted.
        #[arg(long)]
        today: jiff::civil::Date,
        /// The job summary, `$GITHUB_STEP_SUMMARY`.
        #[arg(long)]
        summary: Option<PathBuf>,
        /// The repository, and GitHub's API, whose visibility decides which
        /// minutes bill.
        #[command(flatten)]
        github: github::Arguments,
        /// The asking run, `$GITHUB_RUN_ID`, on which GitHub gives the
        /// repository's visibility.
        #[arg(long)]
        run_id: u64,
    },
    /// Prints the tests that failed in a run attempt, for its diagnostic
    /// runs (ADR 0064): `matrix=<JSON>`, one entry each, at most 20, and
    /// `left_out=<n>`, the failed tests past those.
    Failed {
        #[command(flatten)]
        attempt: AttemptArguments,
        /// Only the tests that failed on this OS.
        #[arg(long, value_enum)]
        os: Option<results::Os>,
        /// Only the tests that failed on this architecture.
        #[arg(long, value_enum)]
        arch: Option<results::Arch>,
    },
    /// Writes one run attempt into the store: its JUnit files as written,
    /// one record per test run and one per job. With `--local`, ingests local
    /// `T1`/`T2` gate JUnit XML outputs directly into `GOODFETCH_RESULTS_DIR`
    /// (defaulting to `<git-common-dir>/goodfetch-test-results`) without
    /// calling GitHub Actions (#4203).
    Ingest(Box<IngestArguments>),
    /// Prints indexed local JUnit outcomes (`(test_id, tree_hash, config, order_seed)`)
    /// stored in `GOODFETCH_RESULTS_DIR` (#4203).
    Index {
        /// Persistent local results store (defaults to `GOODFETCH_RESULTS_DIR`
        /// or `<git-common-dir>/goodfetch-test-results`).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Optional test ID substring filter.
        #[arg(long)]
        test: Option<String>,
        /// Optional tree hash filter.
        #[arg(long)]
        tree: Option<String>,
    },
    /// Writes each conformance document's Live check result as one test
    /// case of a JUnit file, `conformance <suite> <target>[ gate]`: failed,
    /// skipped (inconclusive) or passed (ADR 0064).
    LiveCheck {
        /// A conformance document from a run against the online Proving
        /// ground.
        #[arg(long = "document", required = true)]
        documents: Vec<PathBuf>,
        /// The JUnit file to write, in the job's `live` tier artifact.
        #[arg(long)]
        junit: PathBuf,
    },
    /// Runs each Live check `ci/live-checks.toml` gives the job and writes
    /// one JUnit test case per check, named by its ID: passed on exit 0,
    /// skipped (inconclusive) on exit 75, failed otherwise; exits 1 when any
    /// failed (ADR 0064).
    LiveRun {
        /// The job, `<workflow file>#<job>`.
        #[arg(long)]
        job: String,
        /// The JUnit file to write, in the job's `live` tier artifact.
        #[arg(long)]
        junit: PathBuf,
    },
    /// Holds Scorecard's JSON results to the floors in
    /// `ci/scorecard.toml`: exits 1 when a check is under its floor, 75
    /// when one could not run or the results are missing, 0 otherwise.
    Scorecard {
        /// The results the Scorecard action wrote.
        #[arg(long)]
        results: PathBuf,
    },
    /// Prints `<run> <attempt>` for every attempt of the finished runs the
    /// store lacks, for the daily ingest (ADR 0135).
    Pending {
        /// A checkout of the results store.
        #[arg(long)]
        store: PathBuf,
        /// The first day, UTC, `YYYY-MM-DD`; by default the day before the
        /// first of the store's newest month.
        #[arg(long)]
        since: Option<jiff::civil::Date>,
        #[command(flatten)]
        github: github::Arguments,
    },
    /// Prints `commit=<sha>`, the one commit a downloaded run's JUnit
    /// artifacts name as tested; fails when they name none or several.
    TestedCommit {
        /// The folder the run's artifacts were downloaded into, one folder each.
        #[arg(long)]
        artifacts: PathBuf,
    },
    /// Opens or reopens one `flaky-test` issue per test that passed and
    /// failed on one tree hash and configuration, and opens or updates one
    /// `live-check` issue per Live check that failed or was inconclusive
    /// three times in a row.
    Scan {
        /// Results store directory; defaults to `GOODFETCH_RESULTS_DIR` or
        /// `<git-common-dir>/goodfetch-test-results`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Optional path to write a local Markdown health and quarantine summary.
        #[arg(long)]
        summary: Option<PathBuf>,
        /// Scan locally and emit the quarantine report without calling GitHub's API.
        #[arg(long)]
        local_only: bool,
        /// Read the entire results store instead of only the current and previous UTC month.
        #[arg(long)]
        all: bool,
        /// The repository whose issues the scan keeps, and GitHub's API.
        #[command(flatten)]
        github: github::Arguments,
    },
}

/// Arguments for `xtask results ingest` (GitHub Actions or `--local` mode).
#[derive(clap::Args)]
struct IngestArguments {
    /// Ingest local gate JUnit XML outputs directly without GitHub API.
    #[arg(long)]
    local: bool,
    #[command(flatten)]
    github: github::Arguments,
    #[arg(long, required_unless_present = "local")]
    run_id: Option<u64>,
    #[arg(long, required_unless_present = "local")]
    attempt: Option<u32>,
    /// The folder the run's artifacts were downloaded into, one folder each.
    #[arg(long, required_unless_present = "local")]
    artifacts: Option<PathBuf>,
    /// A checkout of the results store (defaults to `GOODFETCH_RESULTS_DIR`
    /// or `<git-common-dir>/goodfetch-test-results` in `--local` mode).
    #[arg(long, required_unless_present = "local")]
    store: Option<PathBuf>,
    /// Local gate form (`quick`, `all`, `batch`, `preflight`).
    #[arg(long, default_value = "all")]
    form: String,
    /// Suite name recorded for `--local` runs (`quick` or `pre-merge`).
    #[arg(long)]
    suite: Option<String>,
    /// Tier name recorded for `--local` runs.
    #[arg(long, default_value = "local-gate")]
    tier: String,
    /// Overall local gate outcome (`pass` or `fail`).
    #[arg(long, value_enum, default_value_t = results::LocalGateStatus::Pass)]
    status: results::LocalGateStatus,
    /// Commit SHA override for `--local` runs (defaults to `HEAD`).
    #[arg(long)]
    commit: Option<String>,
    /// Tree hash override for `--local` runs (defaults to `HEAD^{tree}`).
    #[arg(long)]
    tree: Option<String>,
    /// Branch name override for `--local` runs.
    #[arg(long)]
    branch: Option<String>,
    /// Order seed override for `--local` runs.
    #[arg(long)]
    order_seed: Option<String>,
    /// Entropy seed override for `--local` runs.
    #[arg(long)]
    entropy_seed: Option<String>,
    /// Explicit JUnit XML files or directories to ingest in `--local` mode
    /// (defaults to `target/nextest/*/junit.xml`, `target/junit/`, and
    /// `target/t2-junit/`).
    #[arg(long = "junit")]
    junit_paths: Vec<PathBuf>,
}

/// One run attempt of the repository and the folder of its downloaded
/// artifacts.
#[derive(clap::Args)]
struct AttemptArguments {
    /// The repository of the run, and GitHub's API.
    #[command(flatten)]
    github: github::Arguments,
    #[arg(long)]
    run_id: u64,
    #[arg(long)]
    attempt: u32,
    /// The folder the run's artifacts were downloaded into, one folder each.
    #[arg(long)]
    artifacts: PathBuf,
}

impl AttemptArguments {
    fn source<'a>(
        &'a self,
        environment: &'a Environment,
        artifacts: &'a PathBuf,
    ) -> results::Source<'a> {
        results::Source {
            api: self.github.api(environment.token()),
            repository: &self.github.repository,
            run: self.run_id,
            attempt: self.attempt,
            artifacts,
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "top-level dispatch table across every xtask subcommand"
)]
fn run(command: Command, environment: &Environment) -> anyhow::Result<ExitCode> {
    let root = environment.root.as_path();
    let cargo = environment.cargo.as_os_str();
    match command {
        Command::Advisories { command } => advisories::run(&command, environment),
        Command::Affected(arguments) => affected::run(arguments, environment),
        Command::AgentsDrift => Ok(check::report(&agents_drift::check(root)?)),
        Command::AllGreen(arguments) => all_green::run(&arguments, environment),
        Command::ApiCheck => api_check::run(root),
        Command::Artifacts { command } => artifacts::run(&command, environment),
        Command::BrowserReleases(arguments) => browser_releases::run(&arguments, environment),
        Command::Budgets(arguments) => budgets::run(&arguments, environment),
        Command::Chromium { command } => chromium::run(&command, environment),
        Command::ChildCargo => Ok(check::report(&child_cargo_guard::check(root)?)),
        Command::Clients { command } => clients::run(&command, environment),
        Command::Codegen(arguments) if arguments.folders => {
            for folder in codegen::owned_folders() {
                output::line(folder);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Codegen(arguments) if arguments.matching_inputs => {
            for path in codegen::matching_stdin()? {
                output::line(&path);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Codegen(arguments) => codegen::run(arguments, environment),
        Command::CommitMessages {
            base,
            head,
            since,
            records,
        } => Ok(commit_messages::check(root, &base, &head, &since, records.as_deref())?.report()),
        Command::FloorGuard { base, head } => floor_guard::run(root, &base, &head),
        Command::Compat { command } => compat::run(command, environment),
        Command::Containment => Ok(check::report(&containment::check(root)?)),
        Command::ContainerRm => Ok(check::report(&container_rm::check(root)?)),
        Command::Counts(arguments) => counts::run(&arguments, environment),
        Command::Dco {
            base,
            head,
            records,
        } => Ok(dco::check(root, &base, &head, records.as_deref())?.report()),
        Command::DebtRatchets => Ok(check::report(&expect_invariant::debt_ratchets::check(
            root,
        )?)),
        Command::DependencyDirection => {
            Ok(check::report(&dependency_direction::check(cargo, root)?))
        }
        Command::DeployTemplates { command } => deploy_templates::run(command, root),
        Command::DisallowedMethods => Ok(check::report(
            &expect_invariant::disallowed_methods::check(root)?,
        )),
        Command::DocsSamples { command } => docs_samples::run(&command, environment),
        Command::DocsSite { command } => docs_site::run(&command, environment),
        Command::Egress { command } => egress::run(command, environment),
        Command::EvictCaches(arguments) => evict_caches::run(&arguments, environment),
        Command::ExistingCode { command } => existing_code::run(command, environment),
        Command::ExpectInvariant => Ok(check::report(&expect_invariant::check(root)?)),
        Command::Features { command } => features::run(command, environment),
        Command::FlakeCheck(arguments) => flake_check::run(&arguments, environment),
        Command::LoadProofs { command } => load_proofs::run(command, environment),
        Command::Gate { command } => gate::run(command, environment),
        Command::FixtureSize => Ok(check::report(&fixture_size::check(root)?)),
        Command::ImagePins => Ok(check::report(&image_pins::check(root)?)),
        Command::InterruptedLocks => Ok(check::report(&interrupted_locks::check(root)?)),
        Command::Journeys { command } => {
            journeys::run(&command, environment, features::manual_exceptions)
        }
        Command::JunitSummary(arguments) => junit_summary::run(&arguments, environment),
        Command::KennelManifest => Ok(check::report(&kennel::check(root)?)),
        Command::KnownFailures { command } => known_failures::run(&command, root),
        Command::Lazyfs { command } => lazyfs::run(&command, environment),
        Command::Lint(arguments) => lint::run(&arguments, environment),
        Command::MaskWriters => Ok(check::report(&mask_writers::check(root)?)),
        Command::Mcp { command } => mcp::run(&command, environment),
        Command::MockingLockfile => Ok(check::report(&mocking_lockfile::check(root)?)),
        Command::Models { command } => models::run(&command, environment),
        Command::Modules { workspace } => {
            let workspace =
                workspace.map_or_else(|| root.to_path_buf(), |folder| root.join(folder));
            Ok(check::report(&modules::check(cargo, &workspace)?))
        }
        Command::NextestParity => Ok(check::report(&nextest_parity::check(root)?)),
        Command::NoRetry => Ok(check::report(&no_retry::check(root)?)),
        Command::Notices(arguments) => notices::run(&arguments, environment),
        Command::OsServices { command } => os_services::run(command, environment),
        Command::OutputScans => Ok(check::report(&output_scans::check(root)?)),
        Command::PackageDependencies => Ok(check::report(&package_dependencies::check(root)?)),
        Command::Perf { command } => perf::run(command, environment),
        Command::Pgo { command } => pgo::run(command, environment),
        Command::PrePushStatic => Ok(run_pre_push_static(environment)),
        Command::Probes { command } => probes::run(&command, environment),
        Command::Quarantine { command } => quarantine::run(command, environment),
        Command::ReceivedRequests => Ok(check::report(&received_requests::check(root)?)),
        Command::Recordings { command } => recordings::run(&command, root),
        Command::Register { command } => register::run(&command, environment, &Cli::command()),
        Command::Release { command } => release::run(command, environment),
        Command::ReleaseSuite { command } => release_suite::run(command, environment),
        Command::Repeat(arguments) => repeat::run(arguments, environment),
        Command::Results { command } => run_results(command, environment),
        Command::Rss { command } => rss::run(command, environment),
        Command::SdkApi => sdk_api::run(root),
        Command::SdkManifests => Ok(check::report(&sdk_manifests::check(root)?)),
        Command::SdkExports => Ok(check::report(&sdk_manifests::exports::check(root)?)),
        Command::Seccomp { command } => seccomp::run(command, root),
        Command::SemverChecks => semver_checks::run(root, cargo),
        Command::Screenshots { command } => screenshots::run(command, environment),
        Command::Runtimes { command } => runtimes::run(command.as_ref(), root),
        Command::Size { mode } => size::run(&mode, environment),
        Command::Soak { command } => soak::run(&command, environment),
        Command::SqliteResultDrops => Ok(check::report(
            &expect_invariant::sqlite_result_drops::check(root)?,
        )),
        Command::StaticPie { target, files } => {
            Ok(check::report(&static_pie::check(root, &files, &target)?))
        }
        Command::Stress { command } => stress::run(command, environment),
        Command::SweepTarget(arguments) => sweep_target::run(&arguments, environment),
        Command::T3Triage(arguments) => bisect::run(&arguments, environment),
        Command::TriageFromJunit(arguments) => bisect::run_from_junit(&arguments, environment),
        Command::Targets { command } => targets::run(command, environment),
        Command::Telemetry => Ok(check::report(&telemetry::check(root)?)),
        Command::TestSeams => Ok(check::report(&test_seams::check(root)?)),
        Command::TestSlice(arguments) => test_slice::run(&arguments, environment),
        Command::TestTiers {
            rust_only,
            print_filter,
        } => {
            if let Some(kind) = print_filter {
                let expr = test_tiers::print_filter_expr(root, kind)?;
                output::line(&expr);
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(check::report(&test_tiers::check(root, cargo, rust_only)?))
            }
        }
        Command::TestTools { command } => test_tools::run(command, environment),
        Command::Tlc { command } => tlc::run(command, environment),
        Command::TuplePacking => Ok(check::report(&expect_invariant::tuple_packing::check(
            root,
        )?)),
        Command::Watchlist(arguments) => watchlist::run(&arguments, environment),
        Command::Wording => {
            let checked = wording::check(root)?;
            check::note(&checked.notes);
            Ok(check::report(&checked.findings))
        }
        Command::WorkflowPolicy => Ok(check::report(&workflow_policy::check(root)?)),
    }
}

/// Runs the consolidated fast static checks for `.githooks/pre-push` in one
/// process, reporting every failure before exiting non-zero.
fn run_pre_push_static(environment: &Environment) -> ExitCode {
    let root = environment.root.as_path();
    let cargo = environment.cargo.as_os_str();
    let mut failed = false;

    let checks: [(&str, anyhow::Result<Vec<check::Finding>>); 10] = [
        ("modules", modules::check(cargo, root)),
        (
            "dependency-direction",
            dependency_direction::check(cargo, root),
        ),
        ("received-requests", received_requests::check(root)),
        ("mask-writers", mask_writers::check(root)),
        ("interrupted-locks", interrupted_locks::check(root)),
        (
            "wording",
            wording::check(root).map(|checked| {
                check::note(&checked.notes);
                checked.findings
            }),
        ),
        ("no-retry", no_retry::check(root)),
        (
            "test-tiers --rust-only",
            test_tiers::check(root, cargo, true),
        ),
        (
            "debt-ratchets",
            expect_invariant::debt_ratchets::check(root),
        ),
        ("test-seams", test_seams::check(root)),
    ];
    for (name, result) in checks {
        match result {
            Ok(findings) => {
                if check::report(&findings) != ExitCode::SUCCESS {
                    failed = true;
                }
            }
            Err(err) => {
                output::error(&format!("error[pre-push-static] {name}: {err:#}"));
                failed = true;
            }
        }
    }
    match register::run(
        &register::Command::Check { today: None },
        environment,
        &Cli::command(),
    ) {
        Ok(code) if code == ExitCode::SUCCESS => {}
        Ok(_) => failed = true,
        Err(err) => {
            output::error(&format!("error[pre-push-static] register check: {err:#}"));
            failed = true;
        }
    }

    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// The `results` commands (ADR 0064).
fn run_results(command: ResultsCommand, environment: &Environment) -> anyhow::Result<ExitCode> {
    let path = |path: &PathBuf| environment.path(path);
    match command {
        ResultsCommand::Allure { store, out } => {
            allure::write(&path(&store), &path(&out))?;
            Ok(ExitCode::SUCCESS)
        }
        ResultsCommand::Ceiling {
            store,
            run,
            jobs,
            today,
            summary,
            github,
            run_id,
        } => {
            let summary = summary.as_ref().map(path);
            let visibility = release_suite::visibility(
                github.api(environment.token()),
                &github.repository,
                run_id,
            )?;
            ceiling::check(
                &path(&store),
                run,
                jobs,
                today,
                visibility,
                summary.as_deref(),
            )?;
            Ok(ExitCode::SUCCESS)
        }
        ResultsCommand::Failed { attempt, os, arch } => {
            let artifacts = path(&attempt.artifacts);
            let platform = results::Platform { os, arch };
            print_failed(&attempt.source(environment, &artifacts), &platform)
        }
        ResultsCommand::Ingest(arguments) => run_results_ingest(*arguments, environment),
        ResultsCommand::Index { store, test, tree } => run_results_index(
            store.as_deref(),
            test.as_deref(),
            tree.as_deref(),
            environment,
        ),
        ResultsCommand::LiveCheck { documents, junit } => {
            let documents: Vec<PathBuf> = documents.iter().map(path).collect();
            results::write_live_checks(&documents, &path(&junit))?;
            Ok(ExitCode::SUCCESS)
        }
        ResultsCommand::LiveRun { job, junit } => {
            let checks = live_checks::LiveChecks::read(&environment.root)?;
            let failed = checks.run(&environment.root, &job, &path(&junit))?;
            Ok(ExitCode::from(u8::from(failed)))
        }
        ResultsCommand::Scorecard { results } => Ok(
            match scorecard::judge(&environment.root, &path(&results))? {
                scorecard::Verdict::Passed => ExitCode::SUCCESS,
                scorecard::Verdict::Inconclusive => ExitCode::from(live_checks::INCONCLUSIVE),
                scorecard::Verdict::Failed => ExitCode::from(1),
            },
        ),
        ResultsCommand::Pending {
            store,
            since,
            github,
        } => {
            let api = github.api(environment.token());
            for (run, attempt) in results::pending(&api, &github.repository, &path(&store), since)?
            {
                output::line(&format!("{run} {attempt}"));
            }
            Ok(ExitCode::SUCCESS)
        }
        ResultsCommand::TestedCommit { artifacts } => {
            let commit = results::tested_commit(&path(&artifacts))?;
            output::line(&format!("commit={commit}"));
            Ok(ExitCode::SUCCESS)
        }
        ResultsCommand::Scan {
            store,
            summary,
            local_only,
            all,
            github,
        } => run_results_scan(
            store.as_deref(),
            summary.as_deref(),
            local_only,
            all,
            &github,
            environment,
        ),
    }
}

fn run_results_index(
    store: Option<&std::path::Path>,
    test: Option<&str>,
    tree: Option<&str>,
    environment: &Environment,
) -> anyhow::Result<ExitCode> {
    let store_dir =
        results::resolve_store_dir(&environment.root, store, environment.results_dir.as_deref());
    results::stream_index(&store_dir, results::IndexWindow::All, |row| {
        if let Some(filter) = test
            && !row.key.test_id.contains(filter)
        {
            return Ok(());
        }
        if let Some(filter) = tree
            && row.key.tree_hash != filter
        {
            return Ok(());
        }
        output::line(&serde_json::to_string(&row)?);
        Ok(())
    })?;
    Ok(ExitCode::SUCCESS)
}

fn run_results_scan(
    store: Option<&std::path::Path>,
    summary: Option<&std::path::Path>,
    local_only: bool,
    all: bool,
    github: &github::Arguments,
    environment: &Environment,
) -> anyhow::Result<ExitCode> {
    let store_dir =
        results::resolve_store_dir(&environment.root, store, environment.results_dir.as_deref());
    let summary_path = summary.map(|file| environment.path(file));
    let window = if all {
        scan::ScanWindow::All
    } else {
        scan::ScanWindow::current_two_months()
    };
    if local_only {
        let report = scan::scan_local(&store_dir, summary_path.as_deref(), window)?;
        output::line(report.render_markdown_summary().trim_end());
        return Ok(ExitCode::SUCCESS);
    }
    Ok(check::report(&scan::scan(
        &environment.root,
        &store_dir,
        &github.api(environment.token()),
        &github.repository,
        summary_path.as_deref(),
        window,
    )?))
}

/// Prints a failed attempt's tests as a diagnostic job matrix (ADR 0064).
fn run_results_ingest(
    args: IngestArguments,
    environment: &Environment,
) -> anyhow::Result<ExitCode> {
    if args.local {
        let store_dir = results::resolve_store_dir(
            &environment.root,
            args.store.as_deref(),
            environment.results_dir.as_deref(),
        );
        let report = results::ingest_local(&results::LocalIngest {
            root: &environment.root,
            store: store_dir,
            form: args.form,
            suite: args.suite,
            tier: args.tier,
            status: args.status,
            commit: args.commit,
            tree: args.tree,
            branch: args.branch,
            order_seed: args.order_seed.or_else(|| environment.order_seed.clone()),
            entropy_seed: args.entropy_seed.or_else(|| environment.test_seed.clone()),
            junit_paths: args.junit_paths,
        })?;
        if let Some(archive) = report.archive {
            output::line(&format!(
                "wrote {} ({} files, {} test runs)",
                archive.display(),
                report.files_ingested,
                report.test_runs_ingested
            ));
        } else {
            output::line("no local JUnit files found to ingest");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let attempt_args = AttemptArguments {
        github: args.github,
        run_id: args
            .run_id
            .expect("invariant: clap required_unless_present=local"),
        attempt: args
            .attempt
            .expect("invariant: clap required_unless_present=local"),
        artifacts: args
            .artifacts
            .expect("invariant: clap required_unless_present=local"),
    };
    let store = args
        .store
        .expect("invariant: clap required_unless_present=local");
    let artifacts_path = environment.path(&attempt_args.artifacts);
    let written = results::ingest(
        &attempt_args.source(environment, &artifacts_path),
        &environment.path(&store),
    )?;
    output::line(&format!("wrote {}", written.display()));
    Ok(ExitCode::SUCCESS)
}

fn print_failed(
    source: &results::Source<'_>,
    platform: &results::Platform,
) -> anyhow::Result<ExitCode> {
    // A run with more failures than this is broken, not flaky; the rest are
    // only counted, for the job summary.
    const DIAGNOSED_AT_MOST: usize = 20;
    let mut failed = results::failed(source, platform)?;
    let left_out = failed.split_off(failed.len().min(DIAGNOSED_AT_MOST));
    output::line(&format!("count={}", failed.len()));
    output::line(&format!(
        "matrix={}",
        serde_json::json!({ "include": failed })
    ));
    output::line(&format!("left_out={}", left_out.len()));
    Ok(ExitCode::SUCCESS)
}

#[expect(
    clippy::disallowed_methods,
    reason = "main is the one place that reads the environment (ADR 0059)"
)]
fn read_environment() -> Environment {
    let variables: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    Environment::of(&variables)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command, &read_environment()) {
        Ok(code) => code,
        Err(error) => {
            output::error(&format!("error: {error:#}"));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    #[test]
    fn every_command_definition_is_consistent() {
        super::Cli::command().debug_assert();
    }
}
