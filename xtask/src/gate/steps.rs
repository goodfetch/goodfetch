//! The gate's step list (ADR 0135): what each form of `just pre-merge`
//! runs, in its order, and the `just` command each step runs.
//! `ci/pre-merge.sh` reads it from `xtask gate steps` and follows it, so
//! the list, its order and its commands live here alone; the script keeps
//! how a step runs (on the host, beside it, from the plan) and how a part
//! of a step run per member runs.

use std::fmt::Write as _;

use crate::affected::Job;

/// A step of `just pre-merge all` that the gate records, declared in the
/// order `ci/pre-merge.sh` starts them (`steps`): the checks that judge the
/// whole change in seconds first, so the gate's log opens with their
/// verdicts, then those beside the host's, then the host's others: the
/// other checks of the whole change, then the MSRV build, before the suites
/// (issue 2040). A red step ends no gate: every step runs and records its
/// result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    Dco,
    CommitMessages,
    FloorGuard,
    CommitLeaks,
    Audit,
    Notices,
    Perf,
    Counts,
    /// Fast deterministic in-memory `CountedWork` and `CountingVfs` invariants
    /// (`just counts --fast`, zero Valgrind, zero `--prove`; ADR 0140, spec
    /// `#4187` / `#4211`, `D8`): runs in `T1` (`quick`) and `T2`, covered by
    /// `Counts` (`counted-rows`) in full gates.
    CountsFast,
    Linux,
    Visual,
    Tlc,
    Miri,
    Loom,
    /// Every Simulation scenario at the Pre-merge suite's 16 seeds, its
    /// committed Fault plans first (ADR 0060): the scenarios build only
    /// under `--cfg tokio_unstable`, so no suite's tests hold them (issue
    /// 359).
    Simulation,
    Windows,
    /// Early cross-compile guard (ADR 0135; spec #4185, issue 4195): compiles
    /// every workspace test binary (`tests/it/` included) without running
    /// tests, checks benchmark targets, and runs `cargo check` for Windows and
    /// Linux musl targets so cross-platform and integration-test compile
    /// errors can never merge silently on the quick gate (restored to
    /// `Form::Quick`/`Form::Batch` on 2026-11-30 23:45Z as M1 Phase 1 completed).
    CrossCompile,
    Lint,
    /// Document lints (`just lint-documents`): the docs-gate subset of `Lint`
    /// covering formatting, spelling, register, features, wording, nextest
    /// parity, journeys, docs-samples manifest, and repository files. Covered
    /// by `Lint` in non-docs forms (`N5`, spec `#4339` / `#4344`).
    LintDocuments,
    FeatureCombinations,
    /// cargo-semver-checks on the Rust crates under semver against the
    /// previous release (ADR 0030, issue 148): minutes of rustdoc builds of
    /// both trees, too long for the Quick suite's `just lint`. Runs in the
    /// local release check (`just release`) during `pre-release 0.0.0`
    /// (Known-failure ratchet entries tracked under `#4261`) and is wired into
    /// the hosted Release suite workflow when `T4` is revived for `0.1.0` (`D7`).
    SemverChecks,
    FuzzCheck,
    Proofs,
    Msrv,
    Quick,
    /// Dedicated deterministic Docusaurus docs-site build, docs-samples
    /// extraction, and language-check parity verification (ADR 0135, spec
    /// `#4339` / `#4340`, `N3`): builds `target/docs-site/build` once before
    /// docs-site Playwright tests run so Playwright consumes the prebuilt site
    /// without rebuilding inside setup.
    DocsSiteBuild,
    /// Offline internal link and `#fragment` verification over the built docs
    /// site via pinned `lychee` (`just docs-site-links`; ADR 0135, spec
    /// `#4339` / `#4344`, `N5`): decoupled from unrelated browser suites so
    /// `docs` and `quick` gates verify links without running full browser
    /// projects, while `T2` and `All` pass `GOODFETCH_DOCS_LINKS_SEPARATE=1`
    /// to avoid running `lychee` twice.
    DocsSiteLinks,
    /// Docs-site Playwright `axe` WCAG 2.2 AA accessibility sweep across all
    /// 32 shards (16 light + 16 dark), keyed by the deterministic built site
    /// and accessibility audit inputs with an HMAC-SHA256 signed content-keyed
    /// ledger and content-key-derived shuffle seed (ADR 0135, ADR 0073, spec
    /// `#4339` / `#4340`, `N3` / `P9`).
    DocsSiteAxe,
    /// Changed runnable `docs-samples` execution (`just docs-samples-changed`;
    /// ADR 0135, spec `#4339` / `#4344`, `N5`): diffs extracted runnable docs
    /// samples against the change base and runs only newly added or modified
    /// samples through their respective language runners (invoking zero runners
    /// on prose-only or `no_run` edits). Covered by `PreMerge` in full/batch
    /// gates.
    DocsSamplesChanged,
    PreMerge,
    /// Calibrated `T2` integration suite (`just _suite t2 all`, spec `#4187` /
    /// `#4212`): runs nextest `[profile.t2]` (in-process unit tests plus all
    /// `hermetic` `tests/it/` modules) and all non-Rust surfaces (TypeScript,
    /// Python, conformance, docs) under no-new-red ratchet mode. Covered by
    /// `PreMerge` so `Form::All` never reuses a partial `T2` pass.
    T2Suite,
    Stress,
    /// The 8-Journey E2E Smoke Core (`just journeys --smoke`; spec `#4187`,
    /// `#4209` / `#4212`): runs in `Form::T2` to verify CLI, Daemon, real
    /// Chromium, egress confinement, Audit log, and SDKs end-to-end.
    SmokeJourneys,
    JourneysTasks,
    FeaturesTests,
    Kennel,
    /// xtask's codegen tests, `tests/` tests the Quick suite never runs, when
    /// the change reaches what only they check (`xtask affected`'s
    /// `codegen-tests=true`): the quick form's last step, so a change to the
    /// emitter or to the protocol files their fixture copies cannot merge on
    /// the quick gate with them red (issue 2892). The full forms' Pre-merge
    /// suite runs them with every other test.
    CodegenTests,
}

/// Explicit ordered execution stages of `just pre-merge` (spec #4186, #4202;
/// P8, spec #4312 / #4332): any failure in an earlier stage halts execution
/// before starting heavier stages (while keeping full keep-going within
/// `pre-filter` and the merged `quick-and-lint` stage containing
/// `cross-compile`, `lint`, and its quick-stage siblings, and
/// `fail-fast = false` in `T3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    PreFilter,
    QuickAndLint,
    T2Integration,
}

impl Stage {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PreFilter => "pre-filter",
            Self::QuickAndLint => "quick-and-lint",
            Self::T2Integration => "t2-integration",
        }
    }
}

/// What a step's result depends on, besides the gate's own inputs.
#[derive(Clone, Copy)]
pub(crate) enum Reach {
    /// A check that judges the whole change and takes seconds or minutes:
    /// every run reruns it.
    Always,
    /// A check whose result follows from the tree and the host: it reruns on
    /// another tree, whatever the change reaches. Lint's also follows from
    /// the day and GitHub, which the plan reads again
    /// ([`super::plan::LintReads`]).
    Tree,
    /// The step runs when the selection runs this job of the pull-request
    /// tier.
    Job(Job),
    /// The step builds every crate.
    Crates,
    /// The step runs the tests of each member separately: a crate's, a pnpm
    /// or a uv package's.
    Members,
}

impl Step {
    /// Canonical wire/CLI/manifest step-name constants for hot suite boundaries.
    pub(crate) const T2_SUITE: &'static str = "t2-suite";
    pub(crate) const PRE_MERGE: &'static str = "pre-merge";
    pub(crate) const QUICK: &'static str = "quick";
    pub(crate) const SMOKE_JOURNEYS: &'static str = "smoke-journeys";
    pub(crate) const STRESS: &'static str = "stress";

    /// Every step, in strict ordered stage sequence (`pre-filter` ->
    /// `quick-and-lint` [merged keep-going `cross-compile` + `lint` and
    /// quick-stage siblings] -> `t2-integration`; spec #4186, #4202; P8,
    /// #4332). Local Wine execution (`Windows`) stays in full gates until
    /// native `windows-x64` Release suite certification passes green (`D6`,
    /// `#4210`).
    pub(crate) const ALL: [Self; 37] = [
        // Stage 1: pre-filter
        Self::Dco,
        Self::CommitMessages,
        Self::FloorGuard,
        Self::CommitLeaks,
        Self::Audit,
        Self::Notices,
        // Stage 2: quick-and-lint (merged keep-going cross-compile + lint & siblings; P8, #4332)
        Self::CrossCompile,
        Self::Lint,
        Self::LintDocuments,
        Self::FeatureCombinations,
        Self::SemverChecks,
        Self::FuzzCheck,
        Self::Proofs,
        Self::Msrv,
        Self::Quick,
        Self::CountsFast,
        Self::JourneysTasks,
        Self::FeaturesTests,
        Self::CodegenTests,
        Self::DocsSiteBuild,
        Self::DocsSiteLinks,
        // Stage 3: t2-integration
        Self::Perf,
        Self::Counts,
        Self::Linux,
        Self::Visual,
        Self::Tlc,
        Self::Miri,
        Self::Loom,
        Self::Simulation,
        Self::DocsSiteAxe,
        Self::DocsSamplesChanged,
        Self::PreMerge,
        Self::T2Suite,
        Self::Stress,
        Self::SmokeJourneys,
        Self::Kennel,
        Self::Windows,
    ];

    /// The ordered gate stage this step belongs to (#4202; P8, #4332).
    pub(crate) const fn stage(self) -> Stage {
        match self {
            Self::Dco
            | Self::CommitMessages
            | Self::FloorGuard
            | Self::CommitLeaks
            | Self::Audit
            | Self::Notices => Stage::PreFilter,
            Self::CrossCompile
            | Self::Lint
            | Self::LintDocuments
            | Self::FeatureCombinations
            | Self::SemverChecks
            | Self::FuzzCheck
            | Self::Proofs
            | Self::Msrv
            | Self::Quick
            | Self::CountsFast
            | Self::JourneysTasks
            | Self::FeaturesTests
            | Self::CodegenTests
            | Self::DocsSiteBuild
            | Self::DocsSiteLinks => Stage::QuickAndLint,
            Self::Perf
            | Self::Counts
            | Self::Linux
            | Self::Visual
            | Self::Tlc
            | Self::Miri
            | Self::Loom
            | Self::Simulation
            | Self::DocsSiteAxe
            | Self::DocsSamplesChanged
            | Self::PreMerge
            | Self::T2Suite
            | Self::Stress
            | Self::SmokeJourneys
            | Self::Kennel
            | Self::Windows => Stage::T2Integration,
        }
    }

    /// Whether a step's JUnit-only unlisted failures may be recorded and
    /// accepted as `waived` under an explicit `--observe-t2` merge (`E7`,
    /// ADR 0135 `P1`/`P2`). `stress`, formal checks (`tlc`, `miri`, `loom`),
    /// `pre-filter`, `cross-compile`, and `quick-and-lint` steps are never
    /// waivable.
    pub(crate) const fn is_t2_waivable(self) -> bool {
        matches!(self, Self::T2Suite | Self::SmokeJourneys)
    }

    /// The step's name in the plan, the record and `ci/pre-merge.sh`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Dco => "dco",
            Self::CommitMessages => "commit-messages",
            Self::FloorGuard => "floor-guard",
            Self::CrossCompile => "cross-compile",
            Self::Lint => "lint",
            Self::LintDocuments => "lint-documents",
            Self::FeatureCombinations => "feature-combinations",
            Self::SemverChecks => "semver-checks",
            Self::Audit => "audit",
            Self::CommitLeaks => "commit-leaks",
            Self::FuzzCheck => "fuzz-check",
            Self::Proofs => "proofs",
            Self::JourneysTasks => "journeys-tasks",
            Self::FeaturesTests => "features-tests",
            Self::Notices => "notices",
            Self::Perf => "perf",
            Self::Counts => "counts",
            Self::CountsFast => "counts-fast",
            Self::Linux => "linux",
            Self::Visual => "visual",
            Self::Quick => Self::QUICK,
            Self::DocsSiteBuild => "docs-site-build",
            Self::DocsSiteLinks => "docs-site-links",
            Self::DocsSiteAxe => "docs-site-axe",
            Self::DocsSamplesChanged => "docs-samples-changed",
            Self::PreMerge => Self::PRE_MERGE,
            Self::T2Suite => Self::T2_SUITE,
            Self::Stress => Self::STRESS,
            Self::SmokeJourneys => Self::SMOKE_JOURNEYS,
            Self::Tlc => "tlc",
            Self::Msrv => "msrv",
            Self::Miri => "miri",
            Self::Loom => "loom",
            Self::Simulation => "simulation",
            Self::Windows => "windows",
            Self::Kennel => "kennel",
            Self::CodegenTests => "codegen-tests",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.name() == name)
    }

    /// Whether `name` equals the canonical `t2-suite` step identifier.
    pub(crate) fn is_t2_suite_name(name: &str) -> bool {
        name == Self::T2_SUITE
    }

    /// Nextest profile (`.config/nextest.toml`) for steps that run `cargo-nextest`.
    pub(crate) const fn nextest_profile(self) -> Option<&'static str> {
        match self {
            Self::T2Suite => Some("t2"),
            Self::PreMerge | Self::SmokeJourneys => Some("ci"),
            Self::Quick => Some("quick"),
            _ => None,
        }
    }

    /// Resolves a step name string to its `.config/nextest.toml` profile.
    pub(crate) fn nextest_profile_for_name(name: &str) -> Option<&'static str> {
        Self::from_name(name).and_then(Self::nextest_profile)
    }

    /// Suite argument passed to `just _suite <arg>` and `just test <arg>`.
    pub(crate) const fn suite_arg(self) -> Option<&'static str> {
        match self {
            Self::Quick => Some("quick"),
            Self::PreMerge => Some("pre-merge"),
            Self::T2Suite => Some("t2"),
            _ => None,
        }
    }

    /// Relative nextest JUnit XML output path written by a suite step.
    pub(crate) const fn nextest_junit_rel(self) -> Option<&'static str> {
        match self {
            Self::Quick => Some("target/nextest/quick/junit.xml"),
            Self::PreMerge => Some("target/nextest/ci/junit.xml"),
            Self::T2Suite => Some("target/nextest/t2/junit.xml"),
            _ => None,
        }
    }

    /// Whether this step runs the multi-runner suite (`pre-merge` or `t2-suite`).
    pub(crate) const fn is_suite_step(self) -> bool {
        matches!(self, Self::PreMerge | Self::T2Suite)
    }

    /// Whether this step must emit an immutable evidence directory and `manifest.json` (`E1`).
    pub(crate) const fn requires_evidence(self) -> bool {
        matches!(
            self,
            Self::Quick | Self::PreMerge | Self::T2Suite | Self::SmokeJourneys
        )
    }

    /// Whether this step executes tests (tracked as `ran_test_step` in `dag_exec`).
    pub(crate) const fn is_test_step(self) -> bool {
        matches!(
            self,
            Self::Quick
                | Self::PreMerge
                | Self::T2Suite
                | Self::Stress
                | Self::SmokeJourneys
                | Self::Linux
                | Self::Visual
                | Self::FeaturesTests
                | Self::Kennel
                | Self::Simulation
                | Self::DocsSiteLinks
                | Self::DocsSiteAxe
                | Self::DocsSamplesChanged
        )
    }

    pub(crate) const fn reach(self) -> Reach {
        match self {
            Self::Dco
            | Self::CommitMessages
            | Self::FloorGuard
            | Self::Audit
            | Self::CommitLeaks
            | Self::Notices => Reach::Always,
            // The Journey task lists follow from the tree's Proving ground,
            // the Feature and case-list checks from the listings of the
            // tree's tests, and the codegen tests from the tree and its base.
            Self::Lint
            | Self::LintDocuments
            | Self::FeaturesTests
            | Self::FeatureCombinations
            | Self::SemverChecks
            | Self::FuzzCheck
            | Self::Proofs
            | Self::JourneysTasks
            | Self::CodegenTests => Reach::Tree,
            // The counted rows read the benchmarks perf reads, and judge them
            // against the register's limits, never against the base.
            Self::Perf | Self::Counts | Self::CountsFast => Reach::Job(Job::Perf),
            // On a Linux host the Pre-merge suite runs these tests itself;
            // elsewhere they are a slice of it, in a container.
            Self::Linux | Self::SmokeJourneys => Reach::Job(Job::PreMerge),
            Self::Visual => Reach::Job(Job::Visual),
            Self::DocsSiteBuild
            | Self::DocsSiteLinks
            | Self::DocsSiteAxe
            | Self::DocsSamplesChanged => Reach::Job(Job::Docs),
            Self::Tlc => Reach::Job(Job::Tlc),
            Self::Miri => Reach::Job(Job::Miri),
            Self::Loom => Reach::Job(Job::Loom),
            Self::Kennel => Reach::Job(Job::Kennel),
            Self::CrossCompile | Self::Msrv | Self::Simulation | Self::Windows => Reach::Crates,
            Self::Quick | Self::PreMerge | Self::T2Suite | Self::Stress => Reach::Members,
        }
    }

    /// Whether the step reads only the change's commits and the bar, which
    /// every form of the gate runs first, the docs form's included.
    pub(crate) const fn reads_the_commits(self) -> bool {
        matches!(
            self,
            Self::Dco | Self::CommitMessages | Self::FloorGuard | Self::CommitLeaks
        )
    }

    /// Whether the step judges the whole change in seconds: those that read
    /// its commits, the advisories and the notices, which the gate runs
    /// before any build and any step beside the host's.
    pub(crate) const fn judges_the_whole_change(self) -> bool {
        self.reads_the_commits() || matches!(self, Self::Audit | Self::Notices)
    }

    /// Whether the step runs beside the host's: those that need Linux, in
    /// a container of their own where the host is not Linux, TLC, Miri
    /// (#2090's F7), loom (#2200) and the Simulation (issue 359). Each
    /// builds and writes in folders of its own (`target/tlc/`,
    /// `target/miri/`, `target/loom/`, `target/simulation/`), and its
    /// verdict follows from the tree and its pinned tools, whatever runs
    /// beside it; what it shares with the host's steps, it only reads or
    /// waits for (ADR 0135's note of 2026-11-13). The Kennel's
    /// check stays on the host, after the suites: it builds the test tools
    /// into the build folder the suites' own are in, with the features of
    /// its own build (`kennel/scripts/check.sh`), so beside them each could
    /// replace an executable under the other's tests.
    ///
    /// The Windows build under Wine (#2767) is not among them, though it
    /// builds in a container and a folder of its own: its verdict depends on
    /// what runs beside it. Its tests start Proving grounds within a 30 s
    /// deadline, which 34, 57 and 3 of them missed, failing after 35 to
    /// 51 s, in three full gates of pull request 3326 under the other steps'
    /// load (averaging 45 to 77 on 16 CPUs), while all 11542 passed in a gate
    /// where the step ran nearly alone (ADR 0135's note of 2026-11-25). No test is retried (ADR 0064) and the deadline
    /// stays, so the step runs once every other step has ended
    /// ([`Self::after`], #3780).
    pub(crate) const fn beside(self) -> bool {
        matches!(
            self,
            Self::Perf
                | Self::Counts
                | Self::Linux
                | Self::Visual
                | Self::Tlc
                | Self::Miri
                | Self::Loom
                | Self::Simulation
        )
    }

    /// Whether the step runs once every other step of its form has ended,
    /// those beside the host's with them, so no other step of the gate loads
    /// the host while it runs: the Windows build, whose tests under Wine
    /// miss their start deadline beside the other steps ([`Self::beside`],
    /// #3780). It is the form's last entry.
    pub(crate) const fn after(self) -> bool {
        matches!(self, Self::Windows)
    }

    /// The step whose units hold this one's, member by member: the Pre-merge
    /// suite's selection of a member holds every Quick test of it, so where
    /// the full gate runs or reuses a member's Pre-merge unit, which it does
    /// for every member, its Quick unit is covered and never runs beside it
    /// (ADR 0135's amendment of 2026-11-22).
    /// The Pre-merge suite runs xtask's codegen tests with every other test,
    /// so they are covered alike.
    pub(crate) const fn covered_by(self) -> Option<Self> {
        match self {
            Self::Quick
            | Self::T2Suite
            | Self::SmokeJourneys
            | Self::CodegenTests
            | Self::DocsSamplesChanged => Some(Self::PreMerge),
            Self::CountsFast => Some(Self::Counts),
            Self::LintDocuments => Some(Self::Lint),
            _ => None,
        }
    }

    /// Whether the step runs each member's tests separately.
    pub(crate) const fn per_member(self) -> bool {
        matches!(self.reach(), Reach::Members)
    }

    /// Whether the step runs Vitest, Playwright and pytest, which order
    /// their tests by the head's seed (TESTING.md, Before merge).
    pub(crate) const fn orders_by_the_head(self) -> bool {
        matches!(
            self,
            Self::Quick | Self::PreMerge | Self::T2Suite | Self::Stress
        )
    }

    /// Whether the step asks each test for a count of clean passes, which a
    /// red run may leave part way ([`super::plan::EarnedPasses`]).
    pub(crate) const fn counts_passes(self) -> bool {
        matches!(self, Self::Stress)
    }

    /// Whether the step compares the head with the change's base (the merge
    /// base with `origin/main`), so its result holds only for that base. The
    /// codegen tests and changed docs-samples run only against the change base.
    pub(crate) const fn reads_the_base(self) -> bool {
        matches!(
            self,
            Self::Perf | Self::Stress | Self::CodegenTests | Self::DocsSamplesChanged
        )
    }
}

/// A form of `just pre-merge`, its argument (`changed` when it has none).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Form {
    /// The full gate, over the whole workspace, which the plan may narrow.
    All,
    /// The full gate's steps over what changed: `just pre-merge` alone.
    Changed,
    /// The gate of a change no test reads: the checks every change needs (`T1`).
    Quick,
    /// Calibrated `T2` merge gate in no-new-red ratchet mode (`D2`, spec `#4187`
    /// / `#4212`): `T1` checks plus affected `hermetic` Rust `tests/it/`,
    /// affected non-Rust surfaces (TypeScript, Python, conformance, website/docs),
    /// path-triggered `loom`/`Miri`/`TLC`, PR-scoped lightweight stress, and the
    /// 8-Journey E2E Smoke Core (`just journeys --smoke`).
    T2,
    /// A batch's: the quick form's steps and the Pre-merge suite over the
    /// whole workspace (ADR 0135's note of 2026-11-21), which the hosted
    /// tier runs for a batch's pull request, each member's Pre-merge unit
    /// covering its Quick unit.
    Batch,
    /// The gate of a change of documents alone.
    Docs,
    /// `just preflight`: the full gate's units only the gate host runs, the
    /// counted rows and the stress run, planned and recorded as the full
    /// gate's are, so the full gate on the same tree reuses them (ADR 0135's
    /// amendment of 2026-11-22).
    Preflight,
}

impl Form {
    /// Stable lowercase identifier for this gate form (matches CLI value).
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Changed => "changed",
            Self::Quick => "quick",
            Self::T2 => "t2",
            Self::Batch => "batch",
            Self::Docs => "docs",
            Self::Preflight => "preflight",
        }
    }
}

/// How the gate runs an entry of its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A step on the host, whose result the gate records.
    Step,
    /// A step beside the host's, in a container or in folders of its own,
    /// whose result the gate records once it has ended.
    Beside,
    /// A step the gate starts once every other step has ended and been
    /// recorded, the steps beside the host's with them, so it runs alone
    /// ([`Step::after`]).
    After,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::Beside => "beside",
            Self::After => "after",
        }
    }
}

/// The layer that owns an entry: the one that runs it on a tree, while every
/// other layer reuses its result there (ADR 0135's amendment of 2026-11-22,
/// spec #3373's table of owning layers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// `just merge` on its own host: in seconds, the checks that judge the
    /// whole change, and the Linux-only tests' step, which `ci/linux.sh`
    /// skips on a Linux host, where the Pre-merge suite runs those tests: a
    /// hosted job of its own would run nothing (spec #3373's Step
    /// ownership). It also keeps the steps no 4-vCPU hosted job finishes
    /// within ADR 0061's 30-minute cap, as the 16-vCPU gate host's full
    /// gates measured them: the Windows build under Wine, TLC, the fuzz
    /// targets' check, the feature combinations, loom and Miri (#3382,
    /// ADR 0135's note of 2026-11-23 on the full gate's hosted steps), and
    /// the semver checks, which build both the tree's and the previous
    /// release's rustdoc of each Product and install cargo-semver-checks
    /// (issue 148). The Simulation stays here too, as loom does: it builds
    /// its crates again under a cfg of its own, in a folder of its own, and
    /// no hosted job runs it (issue 359).
    Local,
    /// The pull-request tier on hosted runners, on a batch, spec or fork
    /// pull request: `just merge` reuses its units, and runs here those no
    /// hosted run it accepts holds (ADR 0135's amendment of 2026-11-22).
    Hosted,
    /// The quiet gate host, `just preflight` or `just merge`, whichever runs
    /// first: what a noisy runner would move, perf and the stress run.
    GateHost,
}

impl Owner {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Hosted => "hosted",
            Self::GateHost => "gate-host",
        }
    }

    /// The owner of `step`.
    pub(crate) const fn of(step: Step) -> Self {
        if step.judges_the_whole_change()
            || matches!(
                step,
                Step::CrossCompile
                    | Step::CountsFast
                    | Step::DocsSiteBuild
                    | Step::DocsSiteLinks
                    | Step::DocsSiteAxe
                    | Step::DocsSamplesChanged
                    | Step::T2Suite
                    | Step::SmokeJourneys
                    | Step::Linux
                    | Step::Windows
                    | Step::Tlc
                    | Step::FuzzCheck
                    | Step::FeatureCombinations
                    | Step::SemverChecks
                    | Step::Loom
                    | Step::Simulation
                    | Step::Miri
            )
        {
            Self::Local
        } else if matches!(step, Step::Perf | Step::Counts | Step::Stress) {
            Self::GateHost
        } else {
            Self::Hosted
        }
    }
}

/// One entry of a form's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) stage: Stage,
    pub(crate) owner: Owner,
    /// The `just` arguments it runs.
    pub(crate) just: Vec<&'static str>,
}

/// The workspace version while the repository is `pre-release 0.0.0`, during
/// which `cargo-semver-checks` is excluded from `T1`–`T3`, runs in the local
/// release check (`just release`, with Known-failure ratchet entries tracked
/// under `#4261`), and is wired into the hosted Release suite workflow when
/// `T4` is revived for `0.1.0` (`D7`, spec `#4187` / `#4210`, `#4528`).
pub(crate) const PRE_RELEASE_ZERO: &str = "0.0.0";

/// The entries `form` runs, in their order, for the current `pre-release 0.0.0`
/// default (use [`entries_for_version`] when reading the workspace's version).
#[cfg(test)]
pub(crate) fn entries(form: Form) -> Vec<Entry> {
    entries_for_version(form, PRE_RELEASE_ZERO)
}

/// The entries `form` runs, in their order, given the workspace's `product_version`.
pub(crate) fn entries_for_version(form: Form, product_version: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for step in Step::ALL
        .into_iter()
        .filter(|step| runs_in_version(*step, form, product_version))
    {
        entries.push(Entry {
            name: step.name(),
            kind: if step.beside() {
                Kind::Beside
            } else if step.after() {
                Kind::After
            } else {
                Kind::Step
            },
            stage: step.stage(),
            owner: Owner::of(step),
            just: just(step, form),
        });
    }
    entries
}

/// Whether `form` runs `step` at the current `pre-release 0.0.0` default.
pub(crate) const fn runs_in(step: Step, form: Form) -> bool {
    if matches!(step, Step::SemverChecks) {
        return false;
    }
    runs_in_unfiltered(step, form)
}

/// Whether `form` runs `step` for `product_version`: while the workspace
/// version is `0.0.0`, `Step::SemverChecks` is excluded from `T1`–`T3`—it
/// runs in the local release check (`just release`, `#4261`) during
/// `pre-release 0.0.0` and is wired into the hosted Release suite workflow
/// when `T4` is revived for `0.1.0` (`D7`, spec `#4187` / `#4210`, `#4528`).
pub(crate) fn runs_in_version(step: Step, form: Form, product_version: &str) -> bool {
    if step == Step::SemverChecks && product_version == PRE_RELEASE_ZERO {
        return false;
    }
    runs_in_unfiltered(step, form)
}

const fn runs_in_unfiltered(step: Step, form: Form) -> bool {
    match form {
        Form::All | Form::Changed => step.covered_by().is_none(),
        Form::Quick => in_the_quick_form(step),
        Form::T2 => in_the_t2_form(step),
        Form::Batch => in_the_quick_form(step) || matches!(step, Step::PreMerge),
        Form::Docs => in_the_docs_form(step),
        Form::Preflight => matches!(step, Step::Counts | Step::Stress),
    }
}

/// The planned, recording `docs` merge-gate form (`N5`, spec `#4339` / `#4344`,
/// owner decision `P10`): commit checks, document lints, and (when the change
/// selects `Job::Docs`) docs-site build, offline `lychee` link check,
/// incremental `N4` per-page accessibility audit, and changed `docs-samples`
/// execution.
const fn in_the_docs_form(step: Step) -> bool {
    step.reads_the_commits()
        || matches!(
            step,
            Step::LintDocuments
                | Step::DocsSiteBuild
                | Step::DocsSiteLinks
                | Step::DocsSiteAxe
                | Step::DocsSamplesChanged
        )
}

/// The calibrated `T2` merge-gate form (`D2`, spec `#4187` / `#4212`; Spec S2a
/// `B7`): `pre-filter`, `cross-compile`, `lint`, `counts-fast`, `journeys-tasks`,
/// `codegen-tests`, path-triggered formal checks (`tlc`, `miri`, `loom`),
/// docs-site build/links/axe and changed `docs-samples` (since `t2-suite`
/// excludes full `docs-samples` runners), affected `t2` suite (hermetic Rust
/// `tests/it/`, path-gated non-Rust TS/Python/conformance/docs, and path-gated
/// Rust browser canary + `docker-sinks`), PR-scoped lightweight stress, and the
/// 8-Journey E2E Smoke Core.
const fn in_the_t2_form(step: Step) -> bool {
    step.judges_the_whole_change()
        || matches!(
            step,
            Step::CrossCompile
                | Step::Lint
                | Step::CountsFast
                | Step::JourneysTasks
                | Step::CodegenTests
                | Step::Tlc
                | Step::Miri
                | Step::Loom
                | Step::DocsSiteBuild
                | Step::DocsSiteLinks
                | Step::DocsSiteAxe
                | Step::DocsSamplesChanged
                | Step::T2Suite
                | Step::Stress
                | Step::SmokeJourneys
        )
}

/// The quick form's steps: the checks that judge the whole change, early
/// cross-compile, lint, the Quick suite, fast counts, the Journey task lists,
/// xtask's codegen tests, and (when `Job::Docs` is selected) docs-site build,
/// offline links, and changed `docs-samples` execution (`N5`, spec `#4339` /
/// `#4344`). `Step::DocsSiteAxe` stays in `Form::Docs`, `Form::T2`, and
/// `Form::All` so non-docs `T1` / `--quick` runs do not pay for a 32-shard
/// Playwright sweep.
const fn in_the_quick_form(step: Step) -> bool {
    step.judges_the_whole_change()
        || matches!(
            step,
            Step::CrossCompile
                | Step::Lint
                | Step::Quick
                | Step::CountsFast
                | Step::JourneysTasks
                | Step::CodegenTests
                | Step::DocsSiteBuild
                | Step::DocsSiteLinks
                | Step::DocsSamplesChanged
        )
}

/// The `just` arguments `step` runs in `form`. A step whose recipe runs
/// over the whole workspace or over what changed takes `all` for the
/// first, nothing for the second.
pub(crate) fn just(step: Step, form: Form) -> Vec<&'static str> {
    let mut arguments = if let Some(suite) = step.suite_arg() {
        vec!["_suite", suite]
    } else {
        match step {
            Step::JourneysTasks => return vec!["journeys-tasks", "--check"],
            // It reads the change itself, and runs no test when the change
            // reaches nothing only these tests check.
            Step::CodegenTests => return vec!["codegen-tests"],
            // One invocation, so the listings `journeys-tests` writes serve both.
            Step::FeaturesTests => return vec!["features-tests", "clients-tests"],
            Step::SmokeJourneys => {
                return vec!["journeys", "--smoke", "--junit", "target/smoke-junit"];
            }
            Step::Tlc => vec!["_tlc"],
            Step::Kennel => vec!["_kennel"],
            // The counted rows are a recipe of their own, apart from `just
            // perf`, so `just preflight` runs them without the bench build.
            Step::Counts => return vec!["counted-rows"],
            // Fast Valgrind-free, --prove-free invariants for T1 (`quick`) / T2 (#4211).
            Step::CountsFast => return vec!["counts", "--fast"],
            other => return vec![other.name()],
        }
    };
    if matches!(form, Form::All | Form::Quick | Form::T2 | Form::Batch) {
        arguments.push("all");
    }
    arguments
}

/// The list as `ci/pre-merge.sh` reads it, through `ci/output-value.sh`:
/// a `steps=` line of the entries' names in order, then each entry's
/// `<name>.kind=` (`step`, `beside`, `after` or `command`), `<name>.stage=`
/// (`pre-filter`, `quick-and-lint` or `t2-integration`),
/// `<name>.owner=` (`local`, `hosted` or `gate-host`) and `<name>.just=` lines.
#[cfg(test)]
pub(crate) fn render(form: Form) -> String {
    render_for_version(form, PRE_RELEASE_ZERO)
}

pub(crate) fn render_for_version(form: Form, product_version: &str) -> String {
    let entries = entries_for_version(form, product_version);
    let names: Vec<&str> = entries.iter().map(|entry| entry.name).collect();
    let mut text = format!("steps={}\n", names.join(" "));
    for entry in &entries {
        let _ = writeln!(text, "{}.kind={}", entry.name, entry.kind.name());
        let _ = writeln!(text, "{}.stage={}", entry.name, entry.stage.name());
        let _ = writeln!(text, "{}.owner={}", entry.name, entry.owner.name());
        let _ = writeln!(text, "{}.just={}", entry.name, entry.just.join(" "));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::Step;

    #[test]
    fn step_name_constants_match_enum_names() {
        assert_eq!(Step::T2_SUITE, Step::T2Suite.name());
        assert_eq!(Step::PRE_MERGE, Step::PreMerge.name());
        assert_eq!(Step::QUICK, Step::Quick.name());
        assert_eq!(Step::SMOKE_JOURNEYS, Step::SmokeJourneys.name());
        assert_eq!(Step::STRESS, Step::Stress.name());
        assert_eq!(Step::T2_SUITE, "t2-suite");
        assert!(Step::is_t2_suite_name("t2-suite"));
        assert!(!Step::is_t2_suite_name("pre-merge"));
        assert!(!Step::is_t2_suite_name("unknown"));
    }

    #[test]
    fn step_nextest_profile_suite_arg_and_junit_rel_match_contract() {
        assert_eq!(Step::T2Suite.nextest_profile(), Some("t2"));
        assert_eq!(Step::PreMerge.nextest_profile(), Some("ci"));
        assert_eq!(Step::SmokeJourneys.nextest_profile(), Some("ci"));
        assert_eq!(Step::Quick.nextest_profile(), Some("quick"));
        assert_eq!(Step::Lint.nextest_profile(), None);

        assert_eq!(Step::nextest_profile_for_name("t2-suite"), Some("t2"));
        assert_eq!(Step::nextest_profile_for_name("pre-merge"), Some("ci"));
        assert_eq!(Step::nextest_profile_for_name("smoke-journeys"), Some("ci"));
        assert_eq!(Step::nextest_profile_for_name("quick"), Some("quick"));
        assert_eq!(Step::nextest_profile_for_name("lint"), None);
        assert_eq!(Step::nextest_profile_for_name("unknown"), None);

        assert_eq!(Step::T2Suite.suite_arg(), Some("t2"));
        assert_eq!(Step::PreMerge.suite_arg(), Some("pre-merge"));
        assert_eq!(Step::Quick.suite_arg(), Some("quick"));
        assert_eq!(Step::Lint.suite_arg(), None);

        assert_eq!(
            Step::T2Suite.nextest_junit_rel(),
            Some("target/nextest/t2/junit.xml")
        );
        assert_eq!(
            Step::PreMerge.nextest_junit_rel(),
            Some("target/nextest/ci/junit.xml")
        );
        assert_eq!(
            Step::Quick.nextest_junit_rel(),
            Some("target/nextest/quick/junit.xml")
        );
        assert_eq!(Step::Lint.nextest_junit_rel(), None);
    }

    #[test]
    fn step_classification_predicates_match_dag_exec_contract() {
        assert!(Step::T2Suite.is_suite_step());
        assert!(Step::PreMerge.is_suite_step());
        assert!(!Step::Quick.is_suite_step());
        assert!(!Step::SmokeJourneys.is_suite_step());

        for step in [
            Step::Quick,
            Step::PreMerge,
            Step::T2Suite,
            Step::SmokeJourneys,
        ] {
            assert!(
                step.requires_evidence(),
                "{} must require evidence",
                step.name()
            );
        }
        assert!(!Step::Lint.requires_evidence());
        assert!(!Step::Stress.requires_evidence());

        for step in [
            Step::Quick,
            Step::PreMerge,
            Step::T2Suite,
            Step::Stress,
            Step::SmokeJourneys,
            Step::Linux,
            Step::Visual,
            Step::FeaturesTests,
            Step::Kennel,
            Step::Simulation,
            Step::DocsSiteLinks,
            Step::DocsSiteAxe,
            Step::DocsSamplesChanged,
        ] {
            assert!(step.is_test_step(), "{} must be a test step", step.name());
        }
        assert!(!Step::Lint.is_test_step());
        assert!(!Step::CrossCompile.is_test_step());
        assert!(!Step::DocsSiteBuild.is_test_step());
    }
}
