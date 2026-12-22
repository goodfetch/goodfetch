//! Declarative lint check table for `xtask lint` (spec #4334, #4335).
//!
//! Every lint check across `fmt-check`, `lint-documents`, `lint-drift`,
//! `lint-types`, and `lint` is declared once here with its profile membership,
//! prerequisite (`after`) edges, resource class, and GitHub token scope.

use std::fmt;

use anyhow::{Result, bail};

/// How `xtask lint` scopes the workspace `clippy` check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ClippyScope {
    /// Default unscoped `cargo clippy --workspace`.
    #[default]
    Workspace,
    /// Omit `clippy` when zero workspace crates changed since the signed
    /// ancestor green record.
    Skip,
    /// Scope `clippy` to `-p <crates>...` with optional unified `--features`.
    Crates {
        crates: Vec<String>,
        features: Vec<String>,
    },
}

/// Optional fail-closed scoping for `ExclusiveTarget` checks in `xtask lint`
/// (spec #4360 / #4364, SC1).
///
/// The default is unscoped: `clippy` checks `--workspace` and every
/// `ExclusiveTarget` check runs. Scoped options are supplied only by planned
/// `T1`/`T2` gate runs backed by a signed ancestor green record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LintScope {
    pub(crate) clippy: ClippyScope,
    /// Omits `clippy-excluded` when neither `kennel/` nor
    /// `connection-library/` nor their Cargo/protocol dependencies changed.
    pub(crate) skip_clippy_excluded: bool,
    /// Omits `xtask-codegen` when no codegen input changed.
    pub(crate) skip_codegen: bool,
    /// Omits `xtask-compat` when neither `compat/` nor any compat writer crate
    /// changed.
    pub(crate) skip_compat: bool,
}

impl ClippyScope {
    /// Builds a validated [`ClippyScope`] from CLI flags, failing closed on
    /// contradictory flag combinations.
    pub(crate) fn from_cli(
        scope_crates: Vec<String>,
        clippy_features: Vec<String>,
        skip_clippy: bool,
    ) -> Result<Self> {
        if skip_clippy {
            if !scope_crates.is_empty() {
                bail!("--skip-clippy cannot be combined with --scope-crates");
            }
            if !clippy_features.is_empty() {
                bail!("--clippy-features cannot be combined with --skip-clippy");
            }
            Ok(Self::Skip)
        } else if scope_crates.is_empty() {
            if !clippy_features.is_empty() {
                bail!("--clippy-features requires --scope-crates");
            }
            Ok(Self::Workspace)
        } else {
            Ok(Self::Crates {
                crates: scope_crates,
                features: clippy_features,
            })
        }
    }
}

fn validate_crate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("invalid crate name `{name}` in --scope-crates");
    }
    Ok(())
}

fn validate_feature_name(feature: &str) -> Result<()> {
    if feature.is_empty()
        || feature.starts_with('-')
        || !feature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
    {
        bail!("invalid feature name `{feature}` in --clippy-features");
    }
    Ok(())
}

/// Lints relaxed only on test, benchmark, and example targets while remaining
/// strictly denied on production `--lib --bins` targets (`OD-02` / `OD-03`).
pub(super) const CLIPPY_TEST_RELAXED_LINTS: [&str; 4] = [
    "clippy::unwrap_used",
    "clippy::too_many_lines",
    "clippy::print_stdout",
    "clippy::print_stderr",
];

fn clippy_command(scope: &LintScope) -> Result<String> {
    let (prefix, prod_targets) = match &scope.clippy {
        ClippyScope::Workspace | ClippyScope::Skip => {
            ("cargo clippy --workspace".to_owned(), " --lib --bins")
        }
        ClippyScope::Crates { crates, features } => {
            if crates.is_empty() {
                bail!("--scope-crates requires at least one crate name");
            }
            for name in crates {
                validate_crate_name(name)?;
            }
            for feat in features {
                validate_feature_name(feat)?;
            }
            let mut parts = vec!["cargo".to_owned(), "clippy".to_owned()];
            for name in crates {
                parts.push("-p".to_owned());
                parts.push(name.clone());
            }
            if !features.is_empty() {
                parts.push("--features".to_owned());
                parts.push(features.join(","));
            }
            // Omit `--lib --bins` on crate-scoped runs: Cargo's default target
            // selection compiles only lib + bin targets (never tests/benches/
            // examples), whereas `--lib` fails on binary-only crates like `xtask`.
            (parts.join(" "), "")
        }
    };
    let prod = format!("{prefix}{prod_targets} --all-features -- -D warnings");
    let mut test_flags = String::from("-D warnings");
    for lint in CLIPPY_TEST_RELAXED_LINTS {
        test_flags.push_str(" -A ");
        test_flags.push_str(lint);
    }
    let tests = format!("{prefix} --tests --benches --examples --all-features -- {test_flags}");
    Ok(format!("{prod} && {tests}"))
}

/// Lint profile selectable via `xtask lint --profile <profile>`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    /// Full repository lint (`just lint`).
    All,
    /// Document, formatting, and policy checks (`just lint-documents`).
    Documents,
    /// Lockfile, workspace-hack, and generated-code drift checks (`just lint-drift`).
    Drift,
    /// TypeScript and Python type checks (`just lint-types`).
    Types,
    /// Formatting checks only (`just fmt-check`).
    Fmt,
}

impl Profile {
    /// Canonical step-runner label matching the corresponding `just` recipe.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::All => "lint",
            Self::Documents => "lint-documents",
            Self::Drift => "lint-drift",
            Self::Types => "lint-types",
            Self::Fmt => "fmt-check",
        }
    }
}

/// Resource class governing concurrent dispatch in `xtask lint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResourceClass {
    /// Read-only / parallel-safe check: may run concurrently with other checks
    /// up to the configured worker width.
    ReadOnly,
    /// Cargo- or target-mutating check: at most one check in this class may
    /// execute at any time so parallel checks never collide on Cargo locks or
    /// shared build output folders.
    ExclusiveTarget,
}

/// GitHub token exposure policy for a lint check child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenScope {
    /// Scrub `GITHUB_TOKEN`, `GH_TOKEN`, and `ZIZMOR_GITHUB_TOKEN` from the
    /// child environment so checks (notably `zizmor`) stay offline and
    /// deterministic.
    Scrubbed,
    /// Resolve a GitHub token (ambient `GITHUB_TOKEN`, else `gh auth token`)
    /// and pass it strictly as `GITHUB_TOKEN` to this check alone, while still
    /// scrubbing `GH_TOKEN` and `ZIZMOR_GITHUB_TOKEN`.
    QuarantineOnly,
}

/// How a declarative lint check executes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckTarget {
    /// Subcommand of the prebuilt `xtask` executable (no `cargo run` wrapper).
    Xtask(Vec<String>),
    /// Docs-samples extract + conditional check using the prebuilt `xtask`
    /// executable.
    DocsSamples,
    /// Shell command executed via `bash -euo pipefail -c <command>`.
    Shell(String),
}

impl CheckTarget {
    /// Human- and contract-test-compatible command representation printed by
    /// `xtask lint --list` (`GOODFETCH_STEPS_LIST=1`).
    pub(crate) fn display_command(&self) -> String {
        match self {
            Self::Xtask(args) => format!("xtask -- {}", args.join(" ")),
            Self::DocsSamples => "just docs-samples".to_owned(),
            Self::Shell(command) => command.clone(),
        }
    }
}

impl fmt::Display for CheckTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.display_command())
    }
}

/// One declarative check entry in `xtask lint`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckSpec {
    pub(crate) name: String,
    pub(crate) profiles: Vec<Profile>,
    pub(crate) after: Vec<String>,
    pub(crate) resource_class: ResourceClass,
    pub(crate) token_scope: TokenScope,
    pub(crate) target: CheckTarget,
}

impl CheckSpec {
    /// Whether this check belongs to `profile`.
    pub(crate) fn in_profile(&self, profile: Profile) -> bool {
        self.profiles.contains(&profile)
    }

    /// Formats the `--list` line matching `ci/keep-going.sh`'s
    /// `<command>  # <name>[, after <deps>]` convention.
    pub(crate) fn list_line(&self) -> String {
        let command = self.target.display_command();
        if self.after.is_empty() {
            format!("{command}  # {}", self.name)
        } else {
            format!("{command}  # {}, after {}", self.name, self.after.join(" "))
        }
    }
}

fn shell(
    name: &str,
    profiles: &[Profile],
    after: &[&str],
    resource_class: ResourceClass,
    command: &str,
) -> CheckSpec {
    CheckSpec {
        name: name.to_owned(),
        profiles: profiles.to_vec(),
        after: after.iter().map(|dep| (*dep).to_owned()).collect(),
        resource_class,
        token_scope: TokenScope::Scrubbed,
        target: CheckTarget::Shell(command.to_owned()),
    }
}

fn xtask(
    name: &str,
    profiles: &[Profile],
    after: &[&str],
    resource_class: ResourceClass,
    token_scope: TokenScope,
    args: &[&str],
) -> CheckSpec {
    CheckSpec {
        name: name.to_owned(),
        profiles: profiles.to_vec(),
        after: after.iter().map(|dep| (*dep).to_owned()).collect(),
        resource_class,
        token_scope,
        target: CheckTarget::Xtask(args.iter().map(|arg| (*arg).to_owned()).collect()),
    }
}

/// Returns the canonical declarative lint check table for `profile`.
#[cfg(test)]
pub(crate) fn checks_for_profile(profile: Profile, cargo_profile: &str) -> Vec<CheckSpec> {
    checks_for_profile_scoped(profile, cargo_profile, &LintScope::default(), false)
        .expect("invariant: default LintScope is always valid")
}

/// Returns the canonical declarative lint check table for `profile` with
/// optional fail-closed scoping applied to `ExclusiveTarget` checks.
#[expect(
    clippy::too_many_lines,
    reason = "single canonical declarative table of every repository lint check"
)]
pub(crate) fn checks_for_profile_scoped(
    profile: Profile,
    cargo_profile: &str,
    scope: &LintScope,
    has_chromium_patches: bool,
) -> Result<Vec<CheckSpec>> {
    use Profile::{All, Documents, Drift, Fmt, Types};
    use ResourceClass::{ExclusiveTarget, ReadOnly};
    use TokenScope::{QuarantineOnly, Scrubbed};

    let clippy_cmd = clippy_command(scope)?;
    let (chromium_surfaces_after, chromium_surfaces_class): (&[&str], ResourceClass) =
        if has_chromium_patches {
            (&["cargo-lock"], ExclusiveTarget)
        } else {
            (&[], ReadOnly)
        };

    let all_checks = vec![
        // --- Formatting (`fmt-check`, `lint-documents`, `lint`) ---
        shell(
            "cargo-fmt",
            &[Fmt, Documents, All],
            &[],
            ReadOnly,
            "cargo fmt --all --check",
        ),
        shell(
            "kennel-fmt",
            &[Fmt, Documents, All],
            &[],
            ReadOnly,
            "cd kennel && cargo fmt --check",
        ),
        shell(
            "oxfmt",
            &[Fmt, Documents, All],
            &[],
            ReadOnly,
            "pnpm exec oxfmt --check .",
        ),
        shell(
            "ruff-format",
            &[Fmt, Documents, All],
            &[],
            ReadOnly,
            "uv run ruff format --check .",
        ),
        // --- Documents & policy (`lint-documents`, `lint`) ---
        shell(
            "typos",
            &[Documents, All],
            &[],
            ReadOnly,
            "ci/tool.sh typos typos",
        ),
        xtask(
            "xtask-register",
            &[Documents, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["register", "check"],
        ),
        xtask(
            "xtask-features",
            &[Documents, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["features", "check"],
        ),
        xtask(
            "xtask-wording",
            &[Documents, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["wording"],
        ),
        xtask(
            "xtask-nextest-parity",
            &[Documents, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["nextest-parity"],
        ),
        xtask(
            "xtask-agents-drift",
            &[Documents, Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["agents-drift"],
        ),
        xtask(
            "xtask-journeys",
            &[Documents, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["journeys", "check"],
        ),
        CheckSpec {
            name: "xtask-docs-samples".to_owned(),
            profiles: vec![Documents, All],
            after: Vec::new(),
            resource_class: ExclusiveTarget,
            token_scope: Scrubbed,
            target: CheckTarget::DocsSamples,
        },
        shell(
            "repository-files",
            &[Documents, All],
            &[],
            ReadOnly,
            "ci/repository-files.sh",
        ),
        // --- Drift & manifests (`lint-drift`, `lint`) ---
        shell(
            "fuzz-lock",
            &[Drift, All],
            &[],
            ReadOnly,
            "ci/fuzz-check.sh locked",
        ),
        shell(
            "pnpm-lock",
            &[Drift, All],
            &[],
            ReadOnly,
            "pnpm install --lockfile-only --frozen-lockfile",
        ),
        shell(
            "uv-lock",
            &[Drift, All],
            &[],
            ReadOnly,
            "uv lock --check --offline",
        ),
        shell(
            "workspace-hack",
            &[Drift, All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-hakari ci/workspace-hack.sh check",
        ),
        xtask(
            "xtask-modules",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["modules"],
        ),
        xtask(
            "xtask-codegen",
            &[Drift, All],
            &[],
            ExclusiveTarget,
            Scrubbed,
            &["codegen", "--check"],
        ),
        xtask(
            "xtask-clients",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["clients", "check"],
        ),
        xtask(
            "xtask-mcp",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["mcp", "check"],
        ),
        xtask(
            "xtask-sdk-manifests",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["sdk-manifests"],
        ),
        xtask(
            "xtask-sdk-exports",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["sdk-exports"],
        ),
        xtask(
            "xtask-compat",
            &[Drift, All],
            &[],
            ExclusiveTarget,
            Scrubbed,
            &["compat", "check"],
        ),
        xtask(
            "xtask-api-check",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["api-check"],
        ),
        xtask(
            "xtask-sdk-api",
            &[Drift, All],
            &[],
            ReadOnly,
            Scrubbed,
            &["sdk-api"],
        ),
        // --- Type checks (`lint-types`, `lint`) ---
        shell(
            "tsc",
            &[Types, All],
            &[],
            ReadOnly,
            "pnpm exec tsc -p tsconfig.json",
        ),
        shell(
            "pnpm-typecheck",
            &[Types, All],
            &[],
            ReadOnly,
            "pnpm -r --if-present run typecheck",
        ),
        shell(
            "pyright",
            &[Types, All],
            &[],
            ReadOnly,
            "PYRIGHT_PYTHON_IGNORE_WARNINGS=1 uv run pyright",
        ),
        shell("mypy", &[Types, All], &[], ReadOnly, "uv run mypy ."),
        // --- External linters & security/policy scripts (`lint`) ---
        shell("oxlint", &[All], &[], ReadOnly, "pnpm exec oxlint"),
        shell(
            "n8n-lint",
            &[All],
            &[],
            ReadOnly,
            "pnpm --dir integrations/collie/n8n run lint",
        ),
        shell(
            "activepieces-lint",
            &[All],
            &[],
            ReadOnly,
            "pnpm --dir integrations/collie/activepieces run lint",
        ),
        shell(
            "n8n-lint-foxhound",
            &[All],
            &[],
            ReadOnly,
            "pnpm --dir integrations/foxhound/n8n run lint",
        ),
        shell(
            "activepieces-lint-foxhound",
            &[All],
            &[],
            ReadOnly,
            "pnpm --dir integrations/foxhound/activepieces run lint",
        ),
        shell("ruff", &[All], &[], ReadOnly, "uv run ruff check ."),
        shell("copies", &[All], &[], ReadOnly, "ci/copies.sh"),
        shell(
            "zizmor",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh zizmor zizmor --config zizmor.yml --persona=regular .github/workflows .github/actions",
        ),
        shell(
            "actionlint",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh actionlint actionlint",
        ),
        shell(
            "gitleaks",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh gitleaks ci/canary-rule.sh",
        ),
        shell(
            "shellcheck",
            &[All],
            &[],
            ReadOnly,
            r#"{ git ls-files -z "*.sh" ":!rnd/" ":!vendor/"; printf "%s\0" ci/compiler-cache/sccache ci/musl/cargo ci/musl/link-cc ci/musl/stable-metadata/sccache .githooks/pre-commit .githooks/pre-push; } | { files=(); while IFS= read -r -d "" f; do if [[ -f $f ]]; then files+=("$f"); fi; done; (( ${#files[@]} == 0 )) || ci/tool.sh shellcheck shellcheck "${files[@]}"; }"#,
        ),
        shell(
            "cargo-deny",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-deny cargo deny check -A unused-wrapper -A license-not-encountered bans licenses sources",
        ),
        shell(
            "cargo-deny-products",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-deny ci/deny/products.sh",
        ),
        shell(
            "cargo-deny-client",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-deny cargo deny --manifest-path crates/goodfetch-collie-client/Cargo.toml --config ci/deny/collie-client.toml --all-features --exclude-dev check -A unused-wrapper bans",
        ),
        shell(
            "cargo-deny-competitors",
            &[All],
            &[],
            ReadOnly,
            "for d in goodfetch-bench/competitors/*; do [[ -f \"$d/competitor.toml\" && -f \"$d/Cargo.toml\" ]] || continue; ci/tool.sh cargo-deny cargo deny --all-features --manifest-path \"$d/Cargo.toml\" --config deny.toml check -A license-not-encountered licenses; done",
        ),
        shell(
            "cargo-deny-kennel-licenses",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-deny cargo deny --manifest-path kennel/Cargo.toml --config deny.toml check -A license-not-encountered licenses",
        ),
        shell(
            "cargo-deny-kennel",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-deny cargo deny --manifest-path kennel/Cargo.toml --config kennel/deny.toml check bans sources",
        ),
        shell(
            "cargo-shear",
            &[All],
            &[],
            ReadOnly,
            "ci/tool.sh cargo-shear cargo shear",
        ),
        shell(
            "tool-versions",
            &[All],
            &[],
            ReadOnly,
            "ci/tool-versions.sh",
        ),
        shell(
            "ignored-sources",
            &[All],
            &[],
            ReadOnly,
            "ci/ignored-sources.sh",
        ),
        // --- Cargo metadata, Clippy, and competitor sync (`lint`) ---
        shell(
            "cargo-lock",
            &[All],
            &[],
            ReadOnly,
            "cargo metadata --locked --format-version 1 > /dev/null",
        ),
        shell(
            "kennel-lock",
            &[All],
            &[],
            ReadOnly,
            "cd kennel && cargo metadata --locked --offline --format-version 1 > /dev/null",
        ),
        shell(
            "clippy",
            &[All],
            &["cargo-lock"],
            ExclusiveTarget,
            &clippy_cmd,
        ),
        shell(
            "clippy-excluded",
            &[All],
            &["cargo-lock", "kennel-lock"],
            ExclusiveTarget,
            "ci/clippy-excluded.sh",
        ),
        // --- Static `xtask` checks (`lint`) ---
        xtask(
            "xtask-notices",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &[
                "notices",
                "--competitors-dir",
                "goodfetch-bench/competitors",
            ],
        ),
        xtask(
            "xtask-kennel-manifest",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["kennel-manifest"],
        ),
        xtask(
            "xtask-workflow-policy",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["workflow-policy"],
        ),
        xtask(
            "xtask-egress",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["egress", "check"],
        ),
        xtask(
            "xtask-os-services",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["os-services", "workflows"],
        ),
        xtask(
            "xtask-fixture-size",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["fixture-size"],
        ),
        xtask(
            "xtask-image-pins",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["image-pins"],
        ),
        xtask(
            "xtask-runtimes",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["runtimes"],
        ),
        xtask(
            "xtask-output-scans",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["output-scans"],
        ),
        xtask(
            "xtask-screenshots",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["screenshots", "check"],
        ),
        xtask(
            "xtask-dependency-direction",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["dependency-direction"],
        ),
        xtask(
            "xtask-package-dependencies",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["package-dependencies"],
        ),
        xtask(
            "xtask-mocking-lockfile",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["mocking-lockfile"],
        ),
        xtask(
            "xtask-telemetry",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["telemetry"],
        ),
        xtask(
            "xtask-no-retry",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["no-retry"],
        ),
        xtask(
            "xtask-test-seams",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["test-seams"],
        ),
        xtask(
            "xtask-test-tiers",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["test-tiers"],
        ),
        xtask(
            "xtask-received-requests",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["received-requests"],
        ),
        xtask(
            "xtask-recordings",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["recordings", "check"],
        ),
        xtask(
            "xtask-mask-writers",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["mask-writers"],
        ),
        xtask(
            "xtask-interrupted-locks",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["interrupted-locks"],
        ),
        xtask(
            "xtask-expect-invariant",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["expect-invariant"],
        ),
        xtask(
            "xtask-disallowed-methods",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["disallowed-methods"],
        ),
        xtask(
            "xtask-debt-ratchets",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["debt-ratchets"],
        ),
        xtask(
            "xtask-quarantine",
            &[All],
            &["cargo-lock"],
            ExclusiveTarget,
            QuarantineOnly,
            &["quarantine", "check", "--cargo-profile", cargo_profile],
        ),
        xtask(
            "xtask-chromium-surfaces",
            &[All],
            chromium_surfaces_after,
            chromium_surfaces_class,
            Scrubbed,
            &[
                "chromium",
                "surfaces",
                "check",
                "--cargo-profile",
                cargo_profile,
            ],
        ),
        xtask(
            "xtask-chromium-protocol",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["chromium", "protocol", "check"],
        ),
        xtask(
            "xtask-probes",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["probes", "check"],
        ),
        xtask(
            "xtask-seccomp",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["seccomp", "check"],
        ),
        xtask(
            "xtask-containment",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["containment"],
        ),
        xtask(
            "xtask-container-rm",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["container-rm"],
        ),
        xtask(
            "xtask-child-cargo",
            &[All],
            &[],
            ReadOnly,
            Scrubbed,
            &["child-cargo"],
        ),
    ];

    Ok(all_checks
        .into_iter()
        .filter(|check| check.in_profile(profile))
        .filter(|check| match check.name.as_str() {
            "clippy" => !matches!(scope.clippy, ClippyScope::Skip),
            "clippy-excluded" => !scope.skip_clippy_excluded,
            "xtask-codegen" => !scope.skip_codegen,
            "xtask-compat" => !scope.skip_compat,
            _ => true,
        })
        .collect())
}
