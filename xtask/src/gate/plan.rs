//! Size: one concern, the pure incremental gate planner (inputs, `Touched`,
//! `Head`, `Action`, coverage, and reuse judgment), with no I/O or CLI parsing.
//!
//! The incremental gate's choice (ADR 0135): for each step of `just
//! pre-merge all`, whether this run reruns it in full, reruns it over some
//! packages only, or reuses the green result that a gate run on an ancestor
//! head recorded. The choice reads what `xtask affected` selects for the
//! change since the head each green result was produced on, never a guess.
//!
//! Size: one cohesive concern — the incremental gate's reuse and narrowing
//! rules over prior gate runs, touched inputs, and earned stress passes.

use std::collections::{BTreeMap, BTreeSet};

use super::steps::{self, Form, Owner, Reach, Step};
use crate::affected::{Job, RepoPath, Selection};
use crate::{gate_narrowed, products};

/// The paths whose change reruns every step in full, but those [`NARROWED`]
/// names: the gate's own commands and scripts, the tools' versions and
/// settings, the lockfiles and the build profiles. `xtask` is among them,
/// since it runs most steps and `xtask/src/` makes this very choice. So are
/// the files tests of several members read at run time, which no evidence
/// shows (ADR 0135): the Proving ground's pages and fixtures, the shared
/// fixtures and the browser pins.
const GATE_INPUTS: [&str; 18] = [
    "justfile",
    "ci",
    ".config",
    ".cargo",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "package.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "uv.lock",
    "pyproject.toml",
    "xtask",
    "proving-ground/pages",
    "proving-ground/fixtures",
    "test-support/fixtures",
    "chromium",
    concat!(products::collie_folder!(), "/src/pins.json"),
];

/// The workspace member whose tests are the gate's own: no crate depends on
/// it, and it holds no benchmark, so what reaches it reaches only its tests.
pub(crate) const XTASK: &str = "xtask";

/// A file or folder of the gate's inputs that reaches only what reads it
/// (#2090's F4; ADR 0135). `steps` are those that run or read it, of the
/// steps a run on another tree may reuse: one only a check every such run
/// reruns reads needs none, and neither does one no gate step runs. The evidence of what each member
/// read still applies to it, so a test naming a `ci/` file reruns that test's
/// member.
pub(crate) struct Narrowed {
    path: &'static str,
    pub(crate) steps: &'static [Step],
    /// The member whose tests it is.
    pub(super) member: Option<&'static str>,
}

const fn read_by(path: &'static str, steps: &'static [Step]) -> Narrowed {
    Narrowed {
        path,
        steps,
        member: None,
    }
}

/// Every gate step that is not [`Reach::Always`]: used for `ci/just/gate.just`,
/// which holds the bootstrap orchestration recipes reached by every gate step.
const ALL_REUSABLE_STEPS: [Step; 31] = [
    Step::CrossCompile,
    Step::Lint,
    Step::LintDocuments,
    Step::FeatureCombinations,
    Step::SemverChecks,
    Step::FuzzCheck,
    Step::Proofs,
    Step::Msrv,
    Step::Quick,
    Step::CountsFast,
    Step::JourneysTasks,
    Step::FeaturesTests,
    Step::CodegenTests,
    Step::Perf,
    Step::Counts,
    Step::Linux,
    Step::Visual,
    Step::Tlc,
    Step::Miri,
    Step::Loom,
    Step::Simulation,
    Step::DocsSiteBuild,
    Step::DocsSiteLinks,
    Step::DocsSiteAxe,
    Step::DocsSamplesChanged,
    Step::PreMerge,
    Step::T2Suite,
    Step::Stress,
    Step::SmokeJourneys,
    Step::Kennel,
    Step::Windows,
];

/// Shared [`Narrowed`] record returned for any path in
/// [`gate_narrowed::ZERO_STEP_NARROWED`]: zero mapped steps, no mapped member,
/// verified by Guard v2 across all gate forms.
const ZERO_STEP_ENTRY: Narrowed = Narrowed {
    path: "",
    steps: &[],
    member: None,
};

/// The paths of the gate's inputs that reach less than every step; the first
/// that holds a path names it. Any other path of the inputs reruns every step.
/// So a new file directly in `ci/` reruns every step until it is named here,
/// while a new file in a folder named here (`ci/proofs`, `ci/release`,
/// `ci/visual`, `ci/test-health` and the like) reaches what that folder's entry
/// says from the start: the guard test in `gate/tests.rs` fails when a step's
/// recipe or script names such a file with a root-relative path. A step that
/// reads one any other way, by a sibling's relative path or from xtask's code,
/// is out of the guard's sight, so naming a folder here rests on what it holds.
/// Paths reached by zero gate steps (`ci/just/dev.just`, `ci/just/release.just`,
/// and non-gate helper scripts) live canonically in
/// [`gate_narrowed::ZERO_STEP_NARROWED`] so `xtask affected` and the planner
/// share one Guard-v2-verified source of truth.
const NARROWED: [Narrowed; 53] = [
    // xtask's own tests, with their fixtures. `just linux` runs some of them
    // on a host that is not Linux (ci/linux.sh).
    Narrowed {
        path: "xtask/tests",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    // `xtask/modules.toml`: read by `xtask modules` inside `just lint`
    // (`Step::Lint`) and by `xtask` tests (including Linux-only `xtask`
    // tests under `Step::Linux`).
    Narrowed {
        path: "xtask/modules.toml",
        steps: &[Step::Lint, Step::Linux],
        member: Some(XTASK),
    },
    // Helper scripts executed directly by xtask tests (`xtask/src/gate/tests.rs`,
    // `xtask/tests/it/mutants.rs`).
    Narrowed {
        path: "ci/mutants.sh",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/t3-run.sh",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/fuzz-nightly.sh",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/fuzz-user.sh",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/preserved-target-dirs.txt",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/private-fuzz",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/scorecard.toml",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/live-checks.toml",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    Narrowed {
        path: "ci/pypi-quota.toml",
        steps: &[Step::Linux],
        member: Some(XTASK),
    },
    // Reader-audited policy/allowlist data files (`R6`, spec #4342 / #4348):
    // - `ci/egress/endpoints.toml`: read locally by `xtask egress check`
    //   inside `just lint` (`Step::Lint`) and by `xtask/tests/it/plugin_index_workflows.rs`
    //   (`xtask` tests, including Linux-only `xtask` tests under `Step::Linux`).
    //   Hosted workflow egress scripts (`ci/egress/egress.sh`, `ci/egress/windows.ps1`)
    //   run only in hosted CI workflows.
    Narrowed {
        path: "ci/egress/endpoints.toml",
        steps: &[Step::Lint, Step::Linux],
        member: Some(XTASK),
    },
    // - `ci/test-seams.toml`: read locally by `xtask test-seams` inside
    //   `just lint` (`Step::Lint`) and by `xtask` tests (including Linux-only
    //   `xtask` tests under `Step::Linux`).
    Narrowed {
        path: "ci/test-seams.toml",
        steps: &[Step::Lint, Step::Linux],
        member: Some(XTASK),
    },
    // - `ci/debt-ratchets.toml`: read locally by `xtask debt-ratchets` inside
    //   `just lint` (`Step::Lint`) and by `xtask` tests (including Linux-only
    //   `xtask` tests under `Step::Linux`).
    Narrowed {
        path: "ci/debt-ratchets.toml",
        steps: &[Step::Lint, Step::Linux],
        member: Some(XTASK),
    },
    // `ci/deslop-please.allow` and `ci/deslop-please.sh` are on-demand
    // advisory files (OD-01) listed in `gate_narrowed::ZERO_STEP_NARROWED`.
    read_by("ci/live", &[Step::Lint, Step::LintDocuments]),
    // Literally imported domain recipe files (`R4`, owner decision `P18`,
    // #4347): `ci/just/dev.just` and `ci/just/release.just` live in
    // `gate_narrowed::ZERO_STEP_NARROWED` (zero gate steps).
    read_by(
        "ci/just/lint.just",
        &[
            Step::Lint,
            Step::LintDocuments,
            Step::FeatureCombinations,
            Step::SemverChecks,
            Step::FuzzCheck,
            Step::Proofs,
            Step::JourneysTasks,
            Step::FeaturesTests,
        ],
    ),
    read_by(
        "ci/just/test.just",
        &[
            Step::Quick,
            Step::PreMerge,
            Step::T2Suite,
            Step::Stress,
            Step::SmokeJourneys,
            Step::CodegenTests,
            Step::Linux,
            Step::Visual,
            Step::Windows,
            Step::CrossCompile,
            Step::Msrv,
            Step::Kennel,
            Step::DocsSiteBuild,
            Step::DocsSiteLinks,
            Step::DocsSiteAxe,
            Step::DocsSamplesChanged,
            Step::JourneysTasks,
        ],
    ),
    read_by(
        "ci/just/formal.just",
        &[Step::Tlc, Step::Miri, Step::Loom, Step::Simulation],
    ),
    read_by(
        "ci/just/perf.just",
        &[Step::Perf, Step::Counts, Step::CountsFast],
    ),
    read_by("ci/just/gate.just", &ALL_REUSABLE_STEPS),
    // What one step of those a run on another tree may reuse runs or reads.
    read_by("ci/perf.sh", &[Step::Perf, Step::Counts, Step::CountsFast]),
    read_by("ci/perf-reference.toml", &[Step::Perf]),
    read_by(
        "ci/quality-register.toml",
        &[Step::Perf, Step::Counts, Step::CountsFast],
    ),
    read_by("ci/linux.sh", &[Step::Linux]),
    // ci/vm/common.sh, which ci/perf.sh and ci/linux.sh source, reads the pin,
    // and docs-site-axe hashes it into its audit config key.
    read_by(
        "ci/visual/image.toml",
        &[
            Step::Perf,
            Step::Counts,
            Step::Linux,
            Step::Visual,
            Step::DocsSiteAxe,
        ],
    ),
    read_by("ci/visual", &[Step::Visual]),
    read_by("ci/vm/visual.sh", &[Step::Visual]),
    read_by(
        "ci/container.sh",
        &[
            Step::CrossCompile,
            Step::Perf,
            Step::Counts,
            Step::Linux,
            Step::Visual,
            Step::Windows,
        ],
    ),
    read_by("ci/msrv.sh", &[Step::Msrv]),
    read_by("ci/miri.toml", &[Step::Miri]),
    read_by("ci/loom.toml", &[Step::Loom]),
    read_by("ci/windows.sh", &[Step::Windows]),
    read_by("ci/windows", &[Step::CrossCompile, Step::Windows]),
    read_by("ci/cross-compile.sh", &[Step::CrossCompile]),
    // What only the checks every run on another tree reruns read.
    read_by("ci/gitleaks.toml", &[]),
    read_by("ci/commit-leaks.sh", &[]),
    read_by("ci/commit-messages.toml", &[]),
    read_by(
        "ci/known-failures.toml",
        &[Step::T2Suite, Step::SmokeJourneys],
    ),
    read_by("ci/audit.sh", &[]),
    read_by("ci/advisories.toml", &[]),
    read_by("ci/feature-combinations.sh", &[]),
    read_by("ci/fuzz-check.sh", &[]),
    read_by("ci/proofs", &[]),
    read_by("ci/deny", &[]),
    read_by("ci/canary-rule.sh", &[]),
    read_by("ci/ignored-sources.sh", &[]),
    read_by("ci/workspace-hack.sh", &[]),
    read_by("ci/repository-files.sh", &[]),
    read_by("ci/keep-going.sh", &[]),
    read_by("ci/lint.sh", &[]),
    read_by("ci/release", &[]),
    read_by("ci/test-health", &[]),
    read_by(
        "ci/gate-build-env.sh",
        &[
            Step::Quick,
            Step::PreMerge,
            Step::T2Suite,
            Step::CrossCompile,
            Step::Perf,
            Step::Counts,
            Step::CountsFast,
            Step::Stress,
            Step::SmokeJourneys,
            Step::CodegenTests,
            Step::Kennel,
            Step::Msrv,
            Step::Simulation,
            Step::Linux,
            Step::Windows,
            Step::Visual,
            Step::Miri,
            Step::Loom,
        ],
    ),
];

/// Tracked `ci/` files and folders that intentionally remain global gate inputs
/// (not narrowed in [`NARROWED`] or [`gate_narrowed::ZERO_STEP_NARROWED`]),
/// causing full gate invalidation when modified. Every tracked path under `ci/`
/// must be classified here or in the narrowing maps; enforced by
/// `gate::tests::every_tracked_ci_file_is_classified_in_narrowing_or_global_map`
/// (`H5`, Spec H-C).
#[cfg(test)]
pub(crate) const GLOBAL_CI_FILES: &[&str] = &[
    "ci/alpine",
    "ci/apparmor",
    "ci/azurite",
    "ci/batch-check.sh",
    "ci/change-base.sh",
    "ci/chrome-for-testing-fetch.sh",
    "ci/claude-code-fetch.sh",
    "ci/clippy-excluded.sh",
    "ci/compiler-cache",
    "ci/compiler-cache.sh",
    "ci/compiler-launcher.sh",
    "ci/copies.json",
    "ci/copies.sh",
    "ci/doctest-env.sh",
    "ci/doctest-run.sh",
    "ci/egress/egress.sh",
    "ci/egress/host.sh",
    "ci/egress/under-deny.sh",
    "ci/egress/windows.ps1",
    "ci/evidence-manifest.sh",
    "ci/fake-gcs",
    "ci/fetch-assets.sh",
    "ci/ftp",
    "ci/gate-host.sh",
    "ci/gate-plan.sh",
    "ci/gate-records.sh",
    "ci/gate-variables.sh",
    "ci/gate-worktree.sh",
    "ci/host",
    "ci/hosted",
    "ci/hosted-records.sh",
    "ci/image",
    "ci/insta-nextest-wrapper.sh",
    "ci/integration-accounts.sh",
    "ci/integrations",
    "ci/junit-context.sh",
    "ci/leaks.sh",
    "ci/lightpanda-fetch.sh",
    "ci/local-models-fetch.sh",
    "ci/lychee-fetch.sh",
    "ci/mariadb",
    "ci/merge-pr.sh",
    "ci/musl",
    "ci/nextest-skips.sh",
    "ci/object-storage",
    "ci/order-arguments.sh",
    "ci/order-seed.sh",
    "ci/os-services.sh",
    "ci/output-value.sh",
    "ci/pgo",
    "ci/postgres",
    "ci/pre-merge.sh",
    "ci/protected-files.toml",
    "ci/pypiserver",
    "ci/quick-nextest.sh",
    "ci/quick-targets.sh",
    "ci/registry",
    "ci/results",
    "ci/runner",
    "ci/runtimes.toml",
    "ci/rustfs",
    "ci/sanitizer-toolchain.toml",
    "ci/secrets.toml",
    "ci/sftp",
    "ci/source-build",
    "ci/target-stamp.sh",
    "ci/tool-versions.sh",
    "ci/tool.sh",
    "ci/toxiproxy-fetch.sh",
    "ci/v8",
    "ci/valkey",
    "ci/vm/common.sh",
    "ci/vm/exec.sh",
    "ci/vm/in-container.sh",
    "ci/vm/lima.yaml",
    "ci/vm/rosetta-trial.sh",
    "ci/vm/start.sh",
    "ci/vm/stop.sh",
];

/// Whether `path` is explicitly classified as a global `ci/` gate input in
/// [`GLOBAL_CI_FILES`].
#[cfg(test)]
pub(crate) fn is_global_ci_file(path: &RepoPath) -> bool {
    GLOBAL_CI_FILES.iter().any(|entry| path.is_in(entry))
}

/// What the map says of `path`.
pub(crate) fn narrowed(path: &RepoPath) -> Option<&'static Narrowed> {
    NARROWED
        .iter()
        .find(|entry| path.is_in(entry.path))
        .or_else(|| gate_narrowed::is_zero_step(path.as_str()).then_some(&ZERO_STEP_ENTRY))
}

/// Whether `path` lies inside [`GATE_INPUTS`] (regardless of [`NARROWED`]).
pub(crate) fn is_gate_input_path(path: &RepoPath) -> bool {
    GATE_INPUTS.iter().any(|input| path.is_in(input))
}

/// Narrowed CI, domain recipe, and allowlist paths reaching `(step, member)`
/// according to [`NARROWED`] (canonical source of truth shared with `shadow`).
pub(crate) fn narrowed_paths_for(step: Step, member: Option<&str>) -> Vec<&'static str> {
    NARROWED
        .iter()
        .filter(|entry| {
            entry.steps.contains(&step)
                || (step.per_member() && member.is_some_and(|name| entry.member == Some(name)))
        })
        .map(|entry| entry.path)
        .collect()
}

/// The first changed path that is one of the gate's inputs and reruns every
/// step.
pub(crate) fn gate_input(paths: &[RepoPath]) -> Option<&RepoPath> {
    paths
        .iter()
        .find(|path| narrowed(path).is_none() && GATE_INPUTS.iter().any(|input| path.is_in(input)))
}

/// The changed paths `xtask affected`'s selection judges: it takes a path no
/// member owns for one that may change any test, which those [`NARROWED`]
/// names are not, and it would take an xtask test file for a change to a crate
/// the crate builds read.
pub(crate) fn selected(paths: &[RepoPath]) -> Vec<RepoPath> {
    paths
        .iter()
        .filter(|path| narrowed(path).is_none())
        .cloned()
        .collect()
}

/// The pseudo-member of the tests no workspace member owns: they rerun whenever a change reaches any
/// member, or when a runner's own listing since the head says so.
pub(crate) use crate::affected::UNOWNED;

/// How long a green result stays reusable, in seconds: a day, so a host's
/// own drift (packages, browsers, an expiring fixture) reaches the gate.
pub(crate) const MAX_AGE: u64 = 24 * 60 * 60;

/// Whether a result or earned pass of time `at` is past [`MAX_AGE`] at `now`.
pub(super) fn past_max_age(now: u64, at: u64) -> bool {
    now.saturating_sub(at) > MAX_AGE
}

/// What a change since a recorded head reaches, as the plan reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Touched {
    /// The first of the gate's inputs it changes, when it changes one.
    pub(crate) gate_input: Option<String>,
    /// The jobs of the pull-request tier its selection runs.
    pub(crate) jobs: BTreeSet<Job>,
    /// The steps that read a path of it [`NARROWED`] names, or the tests only
    /// Linux decides when the evidence reaches xtask's.
    pub(crate) steps: BTreeSet<Step>,
    /// Whether its selection reaches a crate.
    pub(crate) crates: bool,
    /// The members whose tests its selection runs, and those a path of it
    /// [`NARROWED`] names belongs to.
    pub(crate) members: BTreeSet<String>,
    /// The members the evidence of what each one read reaches, each with
    /// the evidence: Cargo's dep-info, the runners' own listings since the
    /// head, a string literal naming a changed file.
    pub(crate) evidence: BTreeMap<String, String>,
}

impl Touched {
    /// What `paths` reach, by `selection`, which judged their [`selected`]
    /// ones, and by the map.
    pub(crate) fn new(paths: &[RepoPath], selection: &Selection) -> Self {
        let named = || paths.iter().filter_map(narrowed);
        Self {
            gate_input: gate_input(paths).map(|path| path.as_str().to_owned()),
            jobs: [
                Job::PreMerge,
                Job::Perf,
                Job::Visual,
                Job::Docs,
                Job::Tlc,
                Job::Miri,
                Job::Loom,
                Job::Kennel,
            ]
            .into_iter()
            .filter(|job| selection.selects(*job))
            .collect(),
            steps: named()
                .flat_map(|entry| entry.steps.iter().copied())
                .collect(),
            crates: selection.reaches_a_crate(),
            members: selection
                .members()
                .into_iter()
                .chain(named().filter_map(|entry| entry.member).map(str::to_owned))
                .collect(),
            evidence: BTreeMap::new(),
        }
    }
}

/// The local layer that ran a unit, which every result of the shared record
/// names (ADR 0135's amendment of 2026-11-22): every layer plans with the
/// one planner over the one record, so a unit any of them ran green on a
/// tree runs on it no more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Layer {
    /// `just merge`'s gate, or `just pre-merge` run by hand.
    Merge,
    /// `just preflight`: the gate host's units of the full gate, alone.
    Preflight,
    /// The backstop's full run on `main`'s head.
    Backstop,
    /// The implementer's `just quick` (`quick_runs`).
    Quick,
    /// The pre-push hook's `just quick`.
    PrePush,
    /// A job of the hosted tier, the pull-request workflow on a batch, spec
    /// or fork pull request (ADR 0135's amendment of 2026-11-22). It runs
    /// only the hosted-owned units and leaves the others to their layers.
    Hosted,
    /// The Release suite's Linux x64 glibc cell (`ci/release/reuse.sh`,
    /// #3384): it plans the Pre-merge suite's units alone, reuses a hosted
    /// one green on the tree it tests whose tests the Release suite selects
    /// too, and records nothing.
    Release,
}

impl Layer {
    /// The layer's name in the record and on `gate record --by`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Preflight => "preflight",
            Self::Backstop => "backstop",
            Self::Quick => "quick",
            Self::PrePush => "pre-push",
            Self::Hosted => "hosted",
            Self::Release => "release",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        [
            Self::Merge,
            Self::Preflight,
            Self::Backstop,
            Self::Quick,
            Self::PrePush,
            Self::Hosted,
            Self::Release,
        ]
        .into_iter()
        .find(|layer| layer.name() == name)
    }
}

/// The recorded verdict of one gate unit (`E7`, ADR 0135 `P1`/`P2`; `R3`, `P19`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Status {
    Pass,
    Fail,
    Waived,
    /// Unit intentionally omitted by a gate form, covered by another step,
    /// left to another layer, or not reached (`R3`, owner decision `P19`).
    NotRun,
}

impl Status {
    pub(crate) const fn is_pass(self) -> bool {
        matches!(self, Self::Pass)
    }

    pub(crate) const fn is_not_run(self) -> bool {
        matches!(self, Self::NotRun)
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Waived => "waived",
            Self::NotRun => "not-run",
        }
    }
}

/// A recorded result of one unit: a whole step, or a step's tests of one
/// member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) status: Status,
    /// The head the unit ran on, and its tree.
    pub(crate) origin: String,
    pub(crate) tree: String,
    /// When it ran, in seconds since the Unix epoch; for a result that counted
    /// earned passes, when the first run that gave one began.
    pub(crate) at: u64,
    /// The layer that ran it; a result carried into a later record keeps it.
    pub(crate) by: Layer,
    /// The head the earliest passes ran on, for a stress result that counted
    /// [`EarnedPasses`]. The result rests on a run this head never saw, so the
    /// backstop stresses it again.
    pub(crate) earned_on: Option<String>,
    /// Whole-site SHA-256 content key for content-keyed `docs-site-axe` units
    /// (`N3`, `#4340`), validated against `docs-axe.tsv` before merge.
    pub(crate) content_key: Option<String>,
    /// Signed ancestor commit backing a scoped `cross-compile` or `lint` pass
    /// (`SC1`, spec `#4360` / `#4364`), validated by `xtask gate verify`.
    pub(crate) scoped_from: Option<String>,
}

/// The clean passes a member's selected tests have toward their counts, from
/// the stress runs that stopped at a red iteration before they had them all
/// (#2233; ADRs 0064, 0135). Only a crate's: nextest runs each test in its own
/// process, where the other runners order them by the head's seed. A member
/// with a red test has none. They hold as a green result does, while nothing
/// that bears on the member changes since `origin`, and within `MAX_AGE` of
/// `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EarnedPasses {
    /// The head the earliest of the passes ran on.
    pub(crate) origin: String,
    /// When the stress run that gave the earliest of them began, in seconds
    /// since the Unix epoch: no later than that pass, so never younger.
    pub(crate) at: u64,
    /// Each test's clean passes, by the ID the stress run's selection gives it.
    pub(crate) passes: BTreeMap<String, u32>,
}

/// What one gate run recorded: its head, the base its steps compared with,
/// each unit's result (run there, carried from an earlier run, or explicitly
/// marked `not-run`), and whether the run concluded cleanly (`closed`, `R3` / `P19`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GateRun {
    pub(crate) head: String,
    pub(crate) base: String,
    /// The fingerprint of the host and its tools the run ran with.
    pub(crate) host: String,
    pub(crate) units: BTreeMap<String, Outcome>,
    /// The clean passes of the members its stress run left short, by member.
    pub(crate) earned: BTreeMap<String, EarnedPasses>,
    /// Whether the signed run-closed marker (`closed\tcomplete`) was recorded
    /// at the normal conclusion of this gate run (`R3`, owner decision `P19`).
    pub(crate) closed: bool,
}

/// A unit's key: the step's name, then `:<member>` for a step that runs
/// each member's tests separately.
pub(crate) fn unit(step: Step, member: Option<&str>) -> String {
    match member {
        Some(member) => format!("{}:{member}", step.name()),
        None => step.name().to_owned(),
    }
}

/// The head this run gates.
pub(crate) struct Head<'a> {
    /// The change's base: the merge base with `origin/main`.
    pub(crate) base: &'a str,
    /// Every member of the head's workspaces, and [`UNOWNED`] when some
    /// test belongs to none.
    pub(crate) members: &'a BTreeSet<String>,
    /// The members whose tests Vitest, Playwright or pytest run, which order
    /// them by the head's seed, and [`UNOWNED`].
    pub(crate) shuffled: &'a BTreeSet<String>,
    /// The head's tree.
    pub(crate) tree: &'a str,
    /// The fingerprint of this host and its tools.
    pub(crate) host: &'a str,
    /// Now, in seconds since the Unix epoch.
    pub(crate) now: u64,
    /// What lint reads besides the tree and the host, read again now. Asked
    /// only for a green lint this run would otherwise reuse.
    pub(crate) lint: LintReads<'a>,
    /// The form of `just pre-merge` this run plans: a step another one's
    /// units cover is covered only where the form runs that one.
    pub(crate) form: Form,
    /// The layer that plans: the hosted tier's runs only the hosted-owned
    /// units and leaves every other to its owner.
    pub(crate) layer: Layer,
    /// What a hosted run's record must name to count for this head.
    pub(crate) pin: Pin<'a>,
    /// On the layer `release`, the members whose tests the Release suite
    /// selects otherwise than the Pre-merge suite, each with why: their
    /// units run again whatever ran them (`release::differing`). Empty on
    /// the other layers.
    pub(crate) release_differs: &'a BTreeMap<String, String>,
    /// Whether the change since `base` selects `Job::Docs` (`N5`, spec `#4339`
    /// / `#4344`): in `Form::Docs` and `Form::Quick`, docs-site verification
    /// steps (`Reach::Job(Job::Docs)`) run only when true and are cleanly
    /// marked [`Action::NotReached`] on non-site Markdown or R&D-only changes.
    pub(crate) change_selects_docs: bool,
}

/// The CI image the head's tree pins, and the repository whose pull
/// requests' hosted runs count for it: a hosted record counts as an earlier
/// run only when its fingerprint names both ([`hosted_fingerprint`]). The
/// repository is the pull request's head repository, so a fork's run, which
/// names the fork, never counts for this repository's head.
#[derive(Clone, Copy)]
pub(crate) struct Pin<'a> {
    /// The SHA-256 of the tree's `ci/image/Containerfile`, which pins its
    /// base image by digest and each tool by version and checksum: the
    /// image's identity, by which `ci/vm/common.sh` tags it too.
    pub(crate) image: &'a str,
    /// `<owner>/<name>`; empty where no hosted run is read.
    pub(crate) repository: &'a str,
}

/// The host line of a hosted job's record: the image its steps ran in, the
/// pull request's head repository, the runner image's version and the digest
/// of the variables its steps read, each after `hosted:`. Only the first two
/// decide whether it counts ([`Pin`]); the others say where it ran.
pub(crate) fn hosted_fingerprint(
    image: &str,
    repository: &str,
    runner: &str,
    variables: &str,
) -> String {
    format!("{HOSTED}{image}:{repository}:{runner}:{variables}")
}

const HOSTED: &str = "hosted:";

/// The image and the repository a hosted fingerprint names; none for a
/// local host's.
fn hosted_pin(host: &str) -> Option<(&str, &str)> {
    let mut fields = host.strip_prefix(HOSTED)?.splitn(3, ':');
    Some((fields.next()?, fields.next()?))
}

/// What lint reads besides the tree and the host, its register check the
/// day and its quarantine check GitHub, read again now: `Ok` when a lint run
/// now would read what a green one did, or why not.
pub(crate) struct LintReads<'a>(&'a dyn Fn() -> Result<(), String>);

impl<'a> LintReads<'a> {
    pub(crate) fn new(read: &'a impl Fn() -> Result<(), String>) -> Self {
        Self(read)
    }

    fn hold(&self) -> Result<(), String> {
        (self.0)()
    }
}

/// What the run does with a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Runs it as the full gate does.
    Run { why: String },
    /// Runs its tests of these members only; the others' results are carried.
    Part {
        members: BTreeSet<String>,
        why: String,
    },
    /// Runs nothing: every unit's green result is carried, from the heads
    /// it ran on.
    Reuse { origins: BTreeSet<String> },
    /// Runs nothing and records nothing: the units of `by`, which the run
    /// runs or reuses for every member, hold this step's tests
    /// ([`Step::covered_by`]).
    Covered { by: Step },
    /// Runs nothing and records nothing: the hosted tier leaves the step to
    /// the layer that owns it (spec #3373's table of owning layers), and the
    /// Release suite's cell every step but the Pre-merge suite to its own
    /// steps (`by`).
    Left { owner: Owner, by: Layer },
    /// Runs nothing: a hosted run went red on a unit of it on this tree, so
    /// the gate is red (ADR 0064), and the unit is never run again beside it.
    Red { why: String },
    /// Runs nothing and records nothing: conditional on `Reach::Job(Job::Docs)`
    /// in `Form::Docs` / `Form::Quick`, and the change since `base` does not
    /// select `Job::Docs` (`N5`, spec `#4339` / `#4344`).
    NotReached { why: String },
}

/// Conditional fast path for non-site changes in `Form::Docs` and `Form::Quick`
/// (`N5`, spec `#4339` / `#4344`): when `base..head` does not select
/// `Job::Docs`, docs-site verification steps (`Reach::Job(Job::Docs)`) are
/// skipped cleanly without recording false reusable passes.
pub(crate) fn not_reached_in_form(step: Step, head: &Head<'_>) -> Option<Planned> {
    if matches!(head.form, Form::Docs | Form::Quick)
        && matches!(step.reach(), Reach::Job(Job::Docs))
        && !head.change_selects_docs
    {
        return Some(carrying_nothing(
            step,
            Action::NotReached {
                why: format!(
                    "the change since {} does not select the docs job",
                    short(head.base)
                ),
            },
        ));
    }
    None
}

/// The plan of a step another step's units cover where `form` runs those,
/// whatever the records say.
pub(crate) fn covered(step: Step, form: Form) -> Option<Planned> {
    step.covered_by()
        .filter(|by| steps::runs_in(*by, form) || form == Form::Preflight)
        .map(|by| Planned {
            step,
            action: Action::Covered { by },
            carried: BTreeMap::new(),
            earned: BTreeMap::new(),
            scope: None,
        })
}

/// Why a step that `by` covers runs nothing.
pub(crate) fn covered_why(by: Step) -> String {
    format!(
        "covered by {}, which runs or reuses each member's unit, and whose selection of a member holds every test of this step's",
        by.name()
    )
}

/// Why the layer `by` runs nothing of a step `owner` owns.
pub(crate) fn left_why(owner: Owner, by: Layer) -> String {
    if by == Layer::Release {
        return "the Release suite's cell plans the Pre-merge suite alone, and runs its own steps"
            .to_owned();
    }
    format!(
        "the {} layer owns it, and the hosted tier leaves it to that layer",
        owner.name()
    )
}

/// Fail-closed scoping attached to a planned `cross-compile` or `lint`
/// `Action::Run` step (`SC1`, spec `#4360` / `#4364`), backed by a signed,
/// unexpired, closed, same-host ancestor green record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StepScope {
    pub(crate) ancestor: String,
    pub(crate) ancestor_at: u64,
    pub(crate) kind: StepScopeKind,
}

/// Step-specific scoped invocation parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StepScopeKind {
    CrossCompile {
        packages: BTreeSet<String>,
        features: Vec<String>,
        skip_benches_examples: bool,
    },
    Lint {
        /// `Some(crates)` scopes `clippy` to `-p <crates>` (empty set =>
        /// `--skip-clippy`); `None` runs full `cargo clippy --workspace`.
        clippy_crates: Option<BTreeSet<String>>,
        clippy_features: Vec<String>,
        skip_clippy_excluded: bool,
        skip_codegen: bool,
        skip_compat: bool,
    },
}

/// Whether `commit` is a full 40-character hexadecimal Git object ID.
pub(crate) fn is_valid_commit_sha(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Planned {
    pub(crate) step: Step,
    pub(crate) action: Action,
    /// The units whose green results this run carries into its record.
    pub(crate) carried: BTreeMap<String, Outcome>,
    /// The members it reruns that keep their clean passes, by member.
    pub(crate) earned: BTreeMap<String, EarnedPasses>,
    /// Optional fail-closed scope for `cross-compile` or `lint` in `T1`/`T2`.
    pub(crate) scope: Option<StepScope>,
}

/// One entry in the ordered local ancestor chain (`R3`, owner decision `P19`),
/// inspected from nearest commit to oldest independently for each unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalAncestor {
    /// A signature-valid local ancestor record.
    Record(GateRun),
    /// An unreadable (corrupt, malformed, or invalidly signed) local record
    /// that stops the per-unit walk immediately (fail closed).
    Unreadable { head: String, why: String },
}

/// The earlier runs a plan reads: an ordered chain of same-host local ancestor
/// records (`previous`, empty with `no_previous` when there is none or a full
/// run is asked for, or containing an [`LocalAncestor::Unreadable`] fail-closed
/// barrier), then the accepted hosted runs on the head or its ancestors,
/// nearest first (`hosted`), whose units count for the hosted-owned steps
/// alone, under the head's [`Pin`].
pub(crate) struct Earlier<'a> {
    pub(crate) previous: &'a [LocalAncestor],
    pub(crate) no_previous: &'a str,
    pub(crate) hosted: &'a [GateRun],
    /// Differing host-fingerprint input keys (`host::diff_inputs`) keyed by the
    /// prior record's host fingerprint, when its stored input digest table was
    /// readable.
    pub(crate) host_diffs: Option<&'a BTreeMap<String, Vec<String>>>,
}

/// Why a unit's earlier result is not reused.
enum Unreused {
    /// It runs here.
    Rerun(String),
    /// A hosted run went red on it on this tree.
    Red(String),
}

/// Each step's action for `head`, from the `earlier` runs and what the change
/// since each head a carried result ran on reaches (`touched`, by that head).
/// Each unit takes the first earlier result that holds: the local run's, then
/// the hosted runs' in their order.
pub(crate) fn plan(
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Vec<Planned> {
    let pre_merge = plan_step(Step::PreMerge, head, earlier, touched, &BTreeSet::new());
    let in_hand = held_by(&pre_merge, head);
    Step::ALL
        .into_iter()
        .map(|step| {
            if step == Step::PreMerge {
                pre_merge.clone()
            } else if head.layer == Layer::Release {
                carrying_nothing(
                    step,
                    Action::Left {
                        owner: Owner::of(step),
                        by: Layer::Release,
                    },
                )
            } else if let Some(not_reached) = not_reached_in_form(step, head) {
                not_reached
            } else if step.covered_by() == Some(Step::PreMerge) {
                plan_covered(
                    step,
                    &PlanContext {
                        head,
                        earlier,
                        touched,
                    },
                    &pre_merge,
                    &in_hand,
                )
            } else if let Some(planned_covered) = covered(step, head.form) {
                planned_covered
            } else {
                plan_step(step, head, earlier, touched, &BTreeSet::new())
            }
        })
        .collect()
}

/// The members whose Pre-merge unit this run holds: those it carries, and
/// those it runs where the form runs the Pre-merge suite.
fn held_by(pre_merge: &Planned, head: &Head<'_>) -> BTreeSet<String> {
    let runs_here = steps::runs_in(Step::PreMerge, head.form);
    head.members
        .iter()
        .filter(|member| {
            pre_merge
                .carried
                .contains_key(&unit(Step::PreMerge, Some(member)))
                || (runs_here
                    && match &pre_merge.action {
                        Action::Run { .. } => true,
                        Action::Part { members, .. } => members.contains(*member),
                        _ => false,
                    })
        })
        .cloned()
        .collect()
}

struct PlanContext<'a> {
    head: &'a Head<'a>,
    earlier: &'a Earlier<'a>,
    touched: &'a BTreeMap<String, Touched>,
}

/// The plan of a step the Pre-merge suite's units cover ([`Step::covered_by`]):
/// covered in full where the form runs that suite for every member, else
/// member by member, by the members whose Pre-merge unit the run holds
/// (`in_hand`). Red when the Pre-merge suite's plan is: a hosted unit red on
/// the head's tree is the gate's verdict (ADR 0064).
fn plan_covered(
    step: Step,
    ctx: &PlanContext<'_>,
    pre_merge: &Planned,
    in_hand: &BTreeSet<String>,
) -> Planned {
    let PlanContext {
        head,
        earlier,
        touched,
    } = *ctx;
    if head.layer != Layer::Hosted
        && let Some(planned) = covered(step, head.form)
    {
        return planned;
    }
    if let Action::Red { why } = &pre_merge.action {
        return carrying_nothing(
            step,
            Action::Red {
                why: format!("{} is red: {why}", Step::PreMerge.name()),
            },
        );
    }
    let all_held = !head.members.is_empty() && head.members.iter().all(|m| in_hand.contains(m));
    let covered_here = if step == Step::CodegenTests {
        // xtask's Pre-merge unit runs its codegen tests.
        in_hand.contains(XTASK)
    } else if matches!(step.reach(), Reach::Job(job) if !steps::runs_in(Step::PreMerge, head.form) && {
        let base_ok = !step.reads_the_base()
            || (!pre_merge.carried.is_empty()
                && pre_merge.carried.iter().all(|(unit_key, outcome)| {
                    carried_base_matches(earlier, unit_key, outcome, head.base)
                }));
        let job_untouched = !pre_merge.carried.is_empty()
            && pre_merge.carried.values().all(|outcome| {
                touched
                    .get(&outcome.origin)
                    .is_some_and(|since| !since.jobs.contains(&job))
            });
        !(base_ok && job_untouched)
    }) {
        // When PreMerge is not running in this form (e.g. Form::Docs or
        // Form::Quick), an earlier carried PreMerge pass only covers a
        // Reach::Job step if that job did not change since its origin and the
        // change base did not move (`N5`, #4344).
        false
    } else {
        all_held
    };
    if covered_here {
        return carrying_nothing(step, Action::Covered { by: Step::PreMerge });
    }
    let skipped = if step.per_member() {
        in_hand.clone()
    } else {
        BTreeSet::new()
    };
    let mut planned = plan_step(step, head, earlier, touched, &skipped);
    if let Action::Part { why, .. } = &mut planned.action
        && !skipped.is_empty()
    {
        why.push_str("; the others' tests are covered by ");
        why.push_str(Step::PreMerge.name());
        why.push_str(", whose unit of each the run holds");
    }
    planned
}

/// One step's action for `head`, as [`plan`] says, judging every member but
/// those of `skipped`, which it neither runs nor carries.
fn plan_step(
    step: Step,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
    skipped: &BTreeSet<String>,
) -> Planned {
    let owner = Owner::of(step);
    if head.layer == Layer::Hosted && owner != Owner::Hosted {
        return carrying_nothing(
            step,
            Action::Left {
                owner,
                by: Layer::Hosted,
            },
        );
    }
    let judge = |member: Option<&str>| judge_unit(step, member, owner, head, earlier, touched);
    if !step.per_member() {
        return match judge(None) {
            Ok(outcome) => Planned {
                step,
                action: Action::Reuse {
                    origins: BTreeSet::from([outcome.origin.clone()]),
                },
                carried: BTreeMap::from([(unit(step, None), outcome)]),
                earned: BTreeMap::new(),
                scope: None,
            },
            Err(Unreused::Red(why)) => carrying_nothing(step, Action::Red { why }),
            Err(Unreused::Rerun(why)) => carrying_nothing(step, Action::Run { why }),
        };
    }
    let mut rerun = BTreeSet::new();
    let mut reasons = Vec::new();
    let mut red = Vec::new();
    let mut carried = BTreeMap::new();
    let mut earned = BTreeMap::new();
    for member in head
        .members
        .iter()
        .filter(|member| !skipped.contains(*member))
    {
        match judge(Some(member)) {
            Ok(outcome) => {
                carried.insert(unit(step, Some(member)), outcome);
            }
            Err(Unreused::Red(why)) => red.push(format!("{member}: {why}")),
            Err(Unreused::Rerun(why)) => {
                rerun.insert(member.clone());
                if !reasons.contains(&why) {
                    reasons.push(why);
                }
                if let Some(passes) = kept_passes_chain(step, member, head, earlier, touched) {
                    earned.insert(member.clone(), passes);
                }
            }
        }
    }
    if !red.is_empty() {
        return carrying_nothing(
            step,
            Action::Red {
                why: red.join("; "),
            },
        );
    }
    let why = reasons.join("; ");
    let action = if head.members.is_empty() {
        Action::Run {
            why: "the workspaces have no member".to_owned(),
        }
    } else if rerun.is_empty() {
        Action::Reuse {
            origins: carried
                .values()
                .map(|outcome| outcome.origin.clone())
                .collect(),
        }
    } else if rerun.len() == head.members.len() && earned.is_empty() {
        Action::Run { why }
    } else {
        Action::Part {
            members: rerun,
            why,
        }
    };
    if matches!(action, Action::Run { .. }) {
        carried.clear();
    }
    Planned {
        step,
        action,
        carried,
        earned,
        scope: None,
    }
}

/// A step's plan that carries no earlier unit.
fn carrying_nothing(step: Step, action: Action) -> Planned {
    Planned {
        step,
        action,
        carried: BTreeMap::new(),
        earned: BTreeMap::new(),
        scope: None,
    }
}

/// Resolves the nearest valid, closed, unexpired, same-host signed ancestor
/// green record backing a scoped `cross-compile` or `lint` run (`SC1`, spec
/// `#4360` / `#4364`).
///
/// Returns `Some((ancestor_origin, ancestor_at))` ONLY when:
/// - `step` is `Step::CrossCompile` or `Step::Lint`;
/// - `head.form` is `Form::Quick` (`T1`) or `Form::T2`, and `head.layer` is
///   neither `Layer::Release` nor `Layer::Hosted`;
/// - walking `earlier.previous` past closed same-host `not-run` entries
///   reaches a closed, same-host, unexpired `Status::Pass` for `step` whose
///   origin differs from `head_commit` and whose `touched` entry has no
///   `gate_input` change and does not mark `step` directly touched;
/// - failing closed (`None`) on any unreadable, unclosed, host-mismatched,
///   expired, failed, waived, missing, or base-moved record.
pub(crate) fn scoped_ancestor(
    step: Step,
    head_commit: &str,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Option<(String, u64)> {
    if !matches!(step, Step::CrossCompile | Step::Lint) {
        return None;
    }
    if !matches!(head.form, Form::Quick | Form::T2)
        || matches!(head.layer, Layer::Release | Layer::Hosted)
    {
        return None;
    }
    let unit_key = unit(step, None);
    for ancestor in earlier.previous {
        let LocalAncestor::Record(run) = ancestor else {
            return None;
        };
        if run.host != head.host || !run.closed {
            return None;
        }
        match run.units.get(&unit_key) {
            Some(outcome) if outcome.status.is_not_run() => {}
            Some(outcome) if outcome.status.is_pass() => {
                if outcome.by == Layer::Hosted {
                    return None;
                }
                if outcome.origin == head_commit || !is_valid_commit_sha(&outcome.origin) {
                    return None;
                }
                if past_max_age(head.now, outcome.at) {
                    return None;
                }
                if step.reads_the_base() && run.base != head.base {
                    return None;
                }
                if !local_record_backs_scoped_origin(&outcome.origin, &unit_key, head, earlier) {
                    return None;
                }
                let since = touched.get(&outcome.origin)?;
                if since.gate_input.is_some() || since.steps.contains(&step) {
                    return None;
                }
                return Some((outcome.origin.clone(), outcome.at));
            }
            _ => return None,
        }
    }
    None
}

/// Checks that `origin` (and any transitive carried `origin` or `scoped_from`
/// ancestor) resolves to a closed, same-host local ancestor record in
/// `earlier.previous` whose `unit_key` passed locally (`by != Layer::Hosted`)
/// within `MAX_AGE`.
fn local_record_backs_scoped_origin(
    origin: &str,
    unit_key: &str,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
) -> bool {
    let mut visited = BTreeSet::new();
    let mut pending = vec![origin];
    while let Some(commit) = pending.pop() {
        if !visited.insert(commit) {
            return false;
        }
        let Some(rec) = earlier.previous.iter().find_map(|ancestor| match ancestor {
            LocalAncestor::Record(run) if run.head == commit => Some(run),
            _ => None,
        }) else {
            return false;
        };
        if rec.host != head.host || !rec.closed {
            return false;
        }
        let Some(ancestor_outcome) = rec.units.get(unit_key) else {
            return false;
        };
        if !ancestor_outcome.status.is_pass()
            || ancestor_outcome.by == Layer::Hosted
            || past_max_age(head.now, ancestor_outcome.at)
            || !is_valid_commit_sha(&ancestor_outcome.origin)
        {
            return false;
        }
        if ancestor_outcome.origin != commit {
            pending.push(&ancestor_outcome.origin);
        }
        if let Some(prev) = ancestor_outcome.scoped_from.as_deref() {
            if !is_valid_commit_sha(prev) {
                return false;
            }
            pending.push(prev);
        }
    }
    true
}

/// Checks whether the ancestor record (local closed or hosted) that supplied a
/// carried unit outcome had `base == head_base`.
fn carried_base_matches(
    earlier: &Earlier<'_>,
    unit_key: &str,
    outcome: &Outcome,
    head_base: &str,
) -> bool {
    for ancestor in earlier.previous {
        match ancestor {
            LocalAncestor::Unreadable { .. } => break,
            LocalAncestor::Record(run) => {
                if !run.closed {
                    break;
                }
                if run.units.get(unit_key) == Some(outcome) {
                    return run.base == head_base;
                }
                if run
                    .units
                    .get(unit_key)
                    .is_none_or(|o| !o.status.is_not_run())
                {
                    break;
                }
            }
        }
    }
    earlier
        .hosted
        .iter()
        .find(|run| run.units.get(unit_key) == Some(outcome))
        .is_some_and(|run| run.base == head_base)
}

/// The earlier result one unit takes: the ordered same-host local ancestor
/// chain (walking past closed records carrying explicit `not-run`, failing
/// closed on any `fail`, `waived`, unreadable, unclosed, or absent-row record;
/// `R3` / `P19`), then, for a hosted-owned step, the hosted runs' in their
/// order, a red one ending the search.
fn judge_unit(
    step: Step,
    member: Option<&str>,
    owner: Owner,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Result<Outcome, Unreused> {
    if let Some(why) = member.and_then(|member| head.release_differs.get(member)) {
        return Err(Unreused::Rerun(why.clone()));
    }
    let mut reasons = vec![match judge_local(step, member, head, earlier, touched) {
        Ok(outcome) => return Ok(outcome),
        Err(Unreused::Rerun(why) | Unreused::Red(why)) => why,
    }];
    if owner == Owner::Hosted {
        for run in earlier.hosted {
            match judge(step, member, head, (run, Rule::Pinned), touched) {
                Ok(outcome) => return Ok(outcome),
                Err(Unreused::Red(why)) => return Err(Unreused::Red(why)),
                Err(Unreused::Rerun(why)) => reasons.push(why),
            }
        }
    }
    reasons.dedup();
    Err(Unreused::Rerun(reasons.join("; ")))
}

/// Walks the ordered local ancestor chain from nearest to oldest for a single
/// unit (`R3`, owner decision `P19`):
/// - Stops immediately (fail closed) on any unreadable or unclosed record;
/// - Walks past a nearer record ONLY when it is signature-valid, explicitly
///   closed, matches `head.host`, and carries an explicit `not-run` row for
///   this unit;
/// - Stops immediately on `pass` (judged by `still_holds`), `fail`, `waived`,
///   or an absent row.
fn judge_local(
    step: Step,
    member: Option<&str>,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Result<Outcome, Unreused> {
    if earlier.previous.is_empty() {
        return Err(Unreused::Rerun(earlier.no_previous.to_owned()));
    }
    if matches!(step.reach(), Reach::Always) {
        return Err(Unreused::Rerun("every run reruns it".to_owned()));
    }
    if step == Step::DocsSiteAxe && (head.form == Form::All || head.layer == Layer::Release) {
        return Err(Unreused::Rerun(
            "T3 full gates and Release-suite runs always bypass cached accessibility verdicts"
                .to_owned(),
        ));
    }
    let unit_key = unit(step, member);
    for ancestor in earlier.previous {
        let run = match ancestor {
            LocalAncestor::Unreadable { head: rec_head, .. } => {
                return Err(Unreused::Rerun(format!(
                    "the record of {} is unreadable",
                    short(rec_head)
                )));
            }
            LocalAncestor::Record(run) => run,
        };
        if run.host != head.host {
            let reason = format!(
                "the host or its tools changed since the run on {}",
                short(&run.head)
            );
            let reason = match earlier
                .host_diffs
                .and_then(|diffs| diffs.get(&run.host))
                .filter(|keys| !keys.is_empty())
            {
                Some(differing) => {
                    format!("{reason} (differing host inputs: {})", differing.join(", "))
                }
                None => reason,
            };
            return Err(Unreused::Rerun(reason));
        }
        if !run.closed {
            return Err(Unreused::Rerun(format!(
                "the record of {} is unclosed",
                short(&run.head)
            )));
        }
        match run.units.get(&unit_key) {
            Some(outcome) if outcome.status.is_not_run() => {}
            Some(_) => return judge(step, member, head, (run, Rule::SameHost), touched),
            None => {
                return Err(Unreused::Rerun(format!(
                    "no result in the run on {}",
                    short(&run.head)
                )));
            }
        }
    }
    Err(Unreused::Rerun(
        "not run in any closed ancestor record on this host".to_owned(),
    ))
}

/// What an earlier run's host must match for its results to count.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// A local run's: this host and its tools.
    SameHost,
    /// A hosted run's: the head's [`Pin`], its image and repository.
    Pinned,
}

/// A unit's green result that this run may reuse, or why not.
fn judge(
    step: Step,
    member: Option<&str>,
    head: &Head<'_>,
    (previous, rule): (&GateRun, Rule),
    touched: &BTreeMap<String, Touched>,
) -> Result<Outcome, Unreused> {
    let rerun = |why: String| Err(Unreused::Rerun(why));
    if matches!(step.reach(), Reach::Always) {
        return rerun("every run reruns it".to_owned());
    }
    // Forced full gates (`full` clears `previous`), `T3` (`Form::All`), and
    // Release-suite runs always audit docs accessibility fresh (ADR 0135 /
    // ADR 0073, spec #4339 / #4340).
    if step == Step::DocsSiteAxe && (head.form == Form::All || head.layer == Layer::Release) {
        return rerun(
            "T3 full gates and Release-suite runs always bypass cached accessibility verdicts"
                .to_owned(),
        );
    }
    if rule == Rule::Pinned {
        let on = short(&previous.head);
        match hosted_pin(&previous.host) {
            None => return rerun(format!("the hosted run on {on} names no CI image")),
            Some((_, repository)) if repository != head.pin.repository => {
                return rerun(format!(
                    "the hosted run on {on} is another repository's pull request"
                ));
            }
            Some((image, _)) if image != head.pin.image => {
                return rerun(format!("the hosted run on {on} ran in another CI image"));
            }
            Some(_) => {}
        }
    }
    let Some(outcome) = previous.units.get(&unit(step, member)) else {
        return rerun(format!("no result in the run on {}", short(&previous.head)));
    };
    if outcome.scoped_from.is_some()
        && (!matches!(head.form, Form::Quick | Form::T2)
            || matches!(head.layer, Layer::Release | Layer::Hosted))
    {
        return rerun("only T1 (quick) and T2 local gates may reuse a scoped pass".to_owned());
    }
    let origin = short(&outcome.origin);
    match outcome.status {
        Status::Pass => {}
        Status::Waived => return rerun(format!("waived on {origin}")),
        Status::NotRun => return rerun(format!("not run on {origin}")),
        Status::Fail => {
            // A hosted unit red on this very tree is the gate's verdict: running
            // it again here could only hide a flaky test (ADR 0064).
            if rule == Rule::Pinned && outcome.tree == head.tree {
                return Err(Unreused::Red(format!("red in the hosted run on {origin}")));
            }
            return rerun(format!("red on {origin}"));
        }
    }
    // The Release suite's verdict is on the tree it tests: a green result
    // on another holds for the merge gate by what the change reaches, never
    // for a release.
    if head.layer == Layer::Release && outcome.tree != head.tree {
        return rerun(format!(
            "the Release suite reuses a hosted unit of its own tree alone, and {origin}'s tree is another"
        ));
    }
    // These runners order a member's tests by the seed the tree under test
    // gives (`ci/order-seed.sh`): a result on another tree ran in another
    // order, so it is not this tree's verdict. Under owner decision `P12`
    // (`N7`, spec #4342 / #4345), `Form::T2` (outside Release) scopes
    // tree-seeded ordering to affected members so untouched non-Rust members
    // carry valid signed ancestor passes, while `T3` (`Form::All`), `Batch`,
    // `Changed`, `Quick`, `Preflight`, and `Layer::Release` retain full
    // cross-tree order invalidation across every shuffled member.
    if step.orders_by_the_head()
        && (head.form != Form::T2 || head.layer == Layer::Release)
        && member.is_some_and(|member| head.shuffled.contains(member))
        && outcome.tree != head.tree
    {
        return rerun(
            "Vitest, Playwright and pytest rerun every member in the head's test order".to_owned(),
        );
    }
    if matches!(step.reach(), Reach::Tree) && outcome.tree != head.tree {
        return rerun(format!("the tree changed since {origin}"));
    }
    still_holds(
        step,
        member,
        ResultOrigin {
            head: &outcome.origin,
            at: outcome.at,
        },
        ReuseCheck {
            head,
            previous,
            rule,
        },
        touched,
    )
    .map_err(Unreused::Rerun)?;
    // Lint and lint-documents read more than the tree and the host (register
    // expiry date; lint also reads quarantine issues).
    if matches!(step, Step::Lint | Step::LintDocuments) {
        head.lint.hold().map_err(Unreused::Rerun)?;
    }
    Ok(outcome.clone())
}

/// Walks the local ancestor chain for earned passes of `member`, walking past
/// closed records carrying explicit `not-run` for `step:member` and failing
/// closed on any unreadable, unclosed, or non-`not-run` record (`R3` / `P19`).
fn kept_passes_chain(
    step: Step,
    member: &str,
    head: &Head<'_>,
    earlier: &Earlier<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Option<EarnedPasses> {
    if !step.counts_passes() || head.shuffled.contains(member) {
        return None;
    }
    let unit_key = unit(step, Some(member));
    for ancestor in earlier.previous {
        let LocalAncestor::Record(run) = ancestor else {
            return None;
        };
        if run.host != head.host || !run.closed {
            return None;
        }
        if let Some(passes) = kept_passes(step, member, head, run, touched) {
            return Some(passes);
        }
        if run
            .units
            .get(&unit_key)
            .is_none_or(|outcome| !outcome.status.is_not_run())
        {
            return None;
        }
    }
    None
}

/// The clean passes of `member` this run may count, when `step` counts passes.
/// They hold by the rule a green result holds by, so they count only with the
/// member's inputs identical, on the same host and base, within the age limit.
fn kept_passes(
    step: Step,
    member: &str,
    head: &Head<'_>,
    previous: &GateRun,
    touched: &BTreeMap<String, Touched>,
) -> Option<EarnedPasses> {
    if !step.counts_passes() || head.shuffled.contains(member) {
        return None;
    }
    let passes = previous.earned.get(member)?;
    still_holds(
        step,
        Some(member),
        ResultOrigin {
            head: &passes.origin,
            at: passes.at,
        },
        ReuseCheck {
            head,
            previous,
            rule: Rule::SameHost,
        },
        touched,
    )
    .ok()?;
    Some(passes.clone())
}

#[derive(Clone, Copy)]
struct ResultOrigin<'a> {
    head: &'a str,
    at: u64,
}

#[derive(Clone, Copy)]
struct ReuseCheck<'a> {
    head: &'a Head<'a>,
    previous: &'a GateRun,
    rule: Rule,
}

/// Whether what ran on `origin` at `at` still holds for this run: why not, if
/// not. A hosted run's host was judged by its pin, in `judge`.
fn still_holds(
    step: Step,
    member: Option<&str>,
    origin: ResultOrigin<'_>,
    check: ReuseCheck<'_>,
    touched: &BTreeMap<String, Touched>,
) -> Result<(), String> {
    let ResultOrigin {
        head: origin_head,
        at,
    } = origin;
    let ReuseCheck {
        head,
        previous,
        rule,
    } = check;
    let origin = short(origin_head);
    if rule == Rule::SameHost && previous.host != head.host {
        return Err(format!(
            "the host or its tools changed since the run on {}",
            short(&previous.head)
        ));
    }
    if past_max_age(head.now, at) {
        return Err(format!("its result on {origin} is older than a day"));
    }
    if step.reads_the_base() && previous.base != head.base {
        return Err(format!(
            "the base moved from {} to {}",
            short(&previous.base),
            short(head.base)
        ));
    }
    let Some(touched) = touched.get(origin_head) else {
        return Err(format!("the change since {origin} is unknown"));
    };
    if let Some(input) = &touched.gate_input {
        return Err(format!("{input} changed since {origin}"));
    }
    let reached = touched.steps.contains(&step)
        || (step == Step::DocsSiteAxe
            && (touched.members.contains("test-support/typescript")
                || touched.members.contains("website")))
        || match step.reach() {
            Reach::Always => true,
            // Judged by its tree, in `judge`.
            Reach::Tree => false,
            Reach::Job(job) => touched.jobs.contains(&job),
            Reach::Crates => touched.crates,
            Reach::Members => member.is_some_and(|member| {
                touched.members.contains(member)
                    || touched.evidence.contains_key(member)
                    || (member == UNOWNED
                        && if head.form == Form::T2 && head.layer != Layer::Release {
                            touched.jobs.contains(&Job::Docs)
                                || touched.members.iter().any(|m| head.shuffled.contains(m))
                        } else {
                            !touched.members.is_empty()
                        })
            }),
        };
    if reached {
        return Err(
            match member.and_then(|member| touched.evidence.get(member)) {
                Some(evidence) => format!("the change since {origin} reaches it: {evidence}"),
                None => format!("the change since {origin} reaches it"),
            },
        );
    }
    Ok(())
}

/// A commit's short form for the log.
pub(crate) fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}
