//! Multi-axis test slicing runner (`just test-slice` and `just conformance`;
//! spec `#4187`, `#4208`).
//!
//! Maps orthogonal axes (`--product`, `--surface`, `--cost`, `--module`/`--area`,
//! `--milestone`, `--test`) onto direct invocations of `cargo nextest`,
//! `vitest`, `pytest`, and `playwright` without hiding or breaking direct
//! runner usage.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::journey::Milestone;

use crate::environment::Environment;
use crate::journeys;
use crate::metadata;
use crate::output;
use crate::runners::{self, Runner, TestId};
use crate::test_tiers::{self, CostTier};

/// Public product surface axis for `just test-slice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum SliceSurface {
    #[value(name = "cli")]
    Cli,
    #[value(name = "sdk-rust")]
    SdkRust,
    #[value(name = "sdk-ts")]
    SdkTs,
    #[value(name = "sdk-py")]
    SdkPy,
    #[value(name = "mcp")]
    Mcp,
    #[value(name = "website")]
    Website,
}

impl SliceSurface {
    fn journey_surfaces(self) -> &'static [&'static str] {
        match self {
            Self::Cli => &["cli", "foxhound-cli"],
            Self::SdkRust => &["sdk-rust"],
            Self::SdkTs => &["sdk-typescript"],
            Self::SdkPy => &["sdk-python"],
            Self::Mcp => &["mcp-stdio", "mcp-http"],
            Self::Website => &[],
        }
    }
}

#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct Arguments {
    /// Filter by Product (`collie` or `foxhound`).
    #[arg(long = "product", value_parser = journeys::parse_product)]
    pub(crate) products: Vec<Product>,
    /// Filter by surface (`cli`, `sdk-rust`, `sdk-ts`, `sdk-py`, `mcp`, `website`).
    #[arg(long = "surface", value_enum)]
    pub(crate) surfaces: Vec<SliceSurface>,
    /// Filter by cost tier (`hermetic`, `browser`, `container`, `heavy`).
    #[arg(long = "cost", value_enum)]
    pub(crate) costs: Vec<CostTier>,
    /// Filter by crate name, module/substring, or ADR 0037 area number.
    #[arg(long = "module", visible_alias = "area")]
    pub(crate) modules: Vec<String>,
    /// Filter by Journey milestone (`M1`..`M4`).
    #[arg(long = "milestone", value_parser = journeys::parse_milestone)]
    pub(crate) milestones: Vec<Milestone>,
    /// Run a single test ID or test-name pattern.
    #[arg(long = "test")]
    pub(crate) test: Option<String>,
    /// Scope selection to conformance suites (used by `just conformance`).
    #[arg(long = "conformance")]
    pub(crate) conformance: bool,
    /// Print resolved runner commands without executing them.
    #[arg(long = "dry-run")]
    pub(crate) dry_run: bool,
}

/// One resolved direct runner command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub(crate) runner: Runner,
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

impl Invocation {
    fn render(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.clone());
        parts.extend(self.args.iter().cloned());
        parts.join(" ")
    }
}

/// Workspace context needed to plan a slice cleanly without I/O inside the
/// planner itself.
pub(crate) struct SliceContext {
    pub(crate) collie_crates: BTreeSet<String>,
    pub(crate) foxhound_crates: BTreeSet<String>,
    pub(crate) tier_filters: BTreeMap<CostTier, String>,
    pub(crate) milestone_filters: Vec<(Runner, String)>,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let context = load_context(&environment.root, &environment.cargo, arguments)?;
    let invocations = plan(arguments, &context)?;
    if invocations.is_empty() {
        output::error("error: no runner matches the given slice filters");
        return Ok(ExitCode::from(1));
    }
    for invocation in &invocations {
        output::line(&format!(
            "{}\t{}",
            invocation.runner.name(),
            invocation.render()
        ));
    }
    if arguments.dry_run {
        return Ok(ExitCode::SUCCESS);
    }

    let mut exit = ExitCode::SUCCESS;
    for invocation in &invocations {
        let status = Command::new(&invocation.program)
            .current_dir(&environment.root)
            .args(&invocation.args)
            .status()
            .with_context(|| format!("running `{}`", invocation.render()))?;
        // pytest exits 5 when it collects no test (justfile convention).
        let ok =
            status.success() || (invocation.runner == Runner::Pytest && status.code() == Some(5));
        if !ok && exit == ExitCode::SUCCESS {
            let code = status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(1);
            exit = ExitCode::from(code);
        }
    }
    Ok(exit)
}

fn load_context(
    root: &Path,
    cargo: &std::ffi::OsStr,
    arguments: &Arguments,
) -> Result<SliceContext> {
    let packages = metadata::packages(cargo, root)?;
    let mut collie_crates = BTreeSet::new();
    let mut foxhound_crates = BTreeSet::new();
    let norm_root = crate::tree::normalize_path(root);
    for package in packages {
        let rel = crate::tree::strip_normalized_prefix(&norm_root, &package.manifest_path)
            .or_else(|| crate::tree::strip_normalized_prefix(root, &package.manifest_path))
            .unwrap_or_else(|| package.manifest_path.clone());
        let rel = crate::tree::slashed(&rel);
        if rel.starts_with("crates/foxhound/") {
            foxhound_crates.insert(package.name);
        } else if rel.starts_with("crates/") || rel.starts_with("proving-ground/") {
            collie_crates.insert(package.name);
        }
    }
    let mut tier_filters = BTreeMap::new();
    for tier in &arguments.costs {
        if tier.is_rust_tier() {
            let expr = test_tiers::tier_filter_expr(root, *tier)?;
            tier_filters.insert(*tier, expr);
        }
    }
    let pure_numeric_areas =
        !arguments.modules.is_empty() && arguments.modules.iter().all(|m| m.parse::<u8>().is_ok());
    let milestone_filters = if arguments.milestones.is_empty() && !pure_numeric_areas {
        Vec::new()
    } else {
        let surfaces: Vec<String> = arguments
            .surfaces
            .iter()
            .flat_map(|s| s.journey_surfaces().iter().map(|name| (*name).to_owned()))
            .collect();
        if !arguments.surfaces.is_empty() && surfaces.is_empty() {
            // Requested surface(s) (e.g. `website`) have no Journey surface;
            // do not pass `&[]` which `journeys::select_filters` treats as "all".
            Vec::new()
        } else {
            let areas: Vec<u8> = arguments
                .modules
                .iter()
                .filter_map(|m| m.parse::<u8>().ok())
                .collect();
            journeys::select_filters(
                root,
                &arguments.products,
                &surfaces,
                &arguments.milestones,
                &areas,
            )?
        }
    };
    Ok(SliceContext {
        collie_crates,
        foxhound_crates,
        tier_filters,
        milestone_filters,
    })
}

/// Pure planner translating orthogonal slice axes into concrete runner commands.
pub(crate) fn plan(arguments: &Arguments, ctx: &SliceContext) -> Result<Vec<Invocation>> {
    let wants_collie =
        arguments.products.is_empty() || arguments.products.contains(&Product::Collie);
    let wants_foxhound =
        arguments.products.is_empty() || arguments.products.contains(&Product::Foxhound);

    // If `--milestone` or pure numeric `--area <N>` is supplied, use the
    // canonical Journey runner filters instead of literal regex/substring matching.
    let pure_numeric_areas =
        !arguments.modules.is_empty() && arguments.modules.iter().all(|m| m.parse::<u8>().is_ok());
    if !arguments.milestones.is_empty() || pure_numeric_areas {
        return plan_milestone_slice(arguments, ctx);
    }

    // Detect single-test runner affinity from `--test` syntax when unambiguous.
    let test_runner_hint = arguments.test.as_deref().and_then(infer_runner_from_test);

    let surfaces = &arguments.surfaces;
    let wants_nextest = want_runner(Runner::Nextest, surfaces, test_runner_hint, arguments);
    let wants_vitest = want_runner(Runner::Vitest, surfaces, test_runner_hint, arguments);
    let wants_pytest = want_runner(Runner::Pytest, surfaces, test_runner_hint, arguments);
    let wants_playwright = want_runner(Runner::Playwright, surfaces, test_runner_hint, arguments);

    let mut invocations = Vec::new();

    if wants_nextest && let Some(inv) = plan_nextest(arguments, ctx, wants_collie, wants_foxhound)?
    {
        invocations.push(inv);
    }
    if wants_vitest {
        invocations.extend(plan_vitest(arguments, wants_collie, wants_foxhound));
    }
    if wants_pytest {
        invocations.extend(plan_pytest(arguments, wants_collie, wants_foxhound));
    }
    if wants_playwright && let Some(inv) = plan_playwright(arguments, wants_collie) {
        invocations.push(inv);
    }

    Ok(invocations)
}

fn plan_milestone_slice(arguments: &Arguments, ctx: &SliceContext) -> Result<Vec<Invocation>> {
    let mut invocations = Vec::new();
    let mut nextest_filters = Vec::new();
    let mut vitest_filters = Vec::new();
    let mut pytest_exprs = Vec::new();

    for (runner, arg) in &ctx.milestone_filters {
        match runner {
            Runner::Nextest => nextest_filters.push(arg.clone()),
            Runner::Vitest => vitest_filters.push(arg.clone()),
            Runner::Pytest => {
                if arg != "-m" {
                    pytest_exprs.push(arg.clone());
                }
            }
            Runner::Playwright => {}
        }
    }

    if !nextest_filters.is_empty() {
        let mut args = vec!["nextest".to_owned(), "run".to_owned()];
        if arguments.conformance {
            args.extend(["-p".to_owned(), "goodfetch-conformance".to_owned()]);
        }
        if arguments.costs.len() == 1 {
            args.extend(["-P".to_owned(), arguments.costs[0].name().to_owned()]);
        } else if arguments.costs.len() > 1 {
            let mut union = Vec::new();
            for tier in &arguments.costs {
                let expr = ctx.tier_filters.get(tier).with_context(|| {
                    format!("missing cost-tier filter expression for `{}`", tier.name())
                })?;
                union.push(format!("({expr})"));
            }
            args.extend(["-E".to_owned(), format!("({})", union.join(" | "))]);
        }
        for filter in nextest_filters {
            args.push(filter);
        }
        if let Some(test) = &arguments.test {
            args.extend(["-E".to_owned(), format!("test(/{test}/)")]);
        }
        invocations.push(Invocation {
            runner: Runner::Nextest,
            program: "cargo".to_owned(),
            args,
        });
    }
    if !vitest_filters.is_empty() && !arguments.conformance {
        let mut args = vec!["exec".to_owned(), "vitest".to_owned(), "run".to_owned()];
        args.extend(vitest_filters);
        if let Some(test) = &arguments.test {
            args.extend(["-t".to_owned(), test.clone()]);
        }
        invocations.push(Invocation {
            runner: Runner::Vitest,
            program: "pnpm".to_owned(),
            args,
        });
    }
    if !pytest_exprs.is_empty() && !arguments.conformance {
        let mut args = vec!["run".to_owned(), "pytest".to_owned()];
        args.push("-m".to_owned());
        args.push(pytest_exprs.join(" or "));
        if let Some(test) = &arguments.test {
            args.extend(["-k".to_owned(), test.clone()]);
        }
        invocations.push(Invocation {
            runner: Runner::Pytest,
            program: "uv".to_owned(),
            args,
        });
    }
    if invocations.is_empty() {
        bail!("no Journey variants matched the requested milestone/surface/product filters");
    }
    Ok(invocations)
}

fn is_python_test_path(test: &str) -> bool {
    test.contains(".py::")
        || Path::new(test)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
}

fn infer_runner_from_test(test: &str) -> Option<Runner> {
    if is_python_test_path(test) {
        return Some(Runner::Pytest);
    }
    if test.contains(".spec.ts") || test.contains(" › ") {
        return Some(Runner::Playwright);
    }
    if test.contains(".test.ts") || test.contains(" > ") {
        return Some(Runner::Vitest);
    }
    if test.contains("::it ") || test.contains("::") {
        return Some(Runner::Nextest);
    }
    None
}

fn want_runner(
    runner: Runner,
    surfaces: &[SliceSurface],
    test_hint: Option<Runner>,
    arguments: &Arguments,
) -> bool {
    if let Some(hint) = test_hint
        && hint != runner
    {
        return false;
    }
    // If explicit Rust crate names were passed as `--module` (and no non-Rust
    // surface was explicitly named), stick to Nextest.
    if surfaces.is_empty() {
        return match runner {
            Runner::Nextest | Runner::Vitest | Runner::Pytest => true,
            Runner::Playwright => {
                !arguments.conformance
                    && (arguments.costs.is_empty() || arguments.costs.contains(&CostTier::Browser))
            }
        };
    }
    match runner {
        Runner::Nextest => surfaces.iter().any(|s| {
            matches!(
                s,
                SliceSurface::Cli | SliceSurface::SdkRust | SliceSurface::Mcp
            )
        }),
        Runner::Vitest => surfaces.iter().any(|s| {
            matches!(
                s,
                SliceSurface::SdkTs | SliceSurface::Mcp | SliceSurface::Website
            )
        }),
        Runner::Pytest => surfaces
            .iter()
            .any(|s| matches!(s, SliceSurface::SdkPy | SliceSurface::Mcp)),
        Runner::Playwright => surfaces.contains(&SliceSurface::Website),
    }
}

fn nextest_packages_and_surface_filters(
    arguments: &Arguments,
    ctx: &SliceContext,
    wants_collie: bool,
    wants_foxhound: bool,
) -> (BTreeSet<String>, Vec<String>, Vec<String>) {
    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut base_filters: Vec<String> = Vec::new();
    let mut name_filters: Vec<String> = Vec::new();
    if arguments.conformance {
        let include_mcp = arguments.surfaces.contains(&SliceSurface::Mcp);
        if wants_collie {
            packages.insert("goodfetch-conformance".to_owned());
        }
        if wants_foxhound {
            packages.insert("goodfetch-foxhound".to_owned());
        }
        if include_mcp {
            packages.insert("goodfetch-mcp".to_owned());
        }
        if wants_foxhound {
            if wants_collie || include_mcp {
                let mut clauses = Vec::new();
                if wants_collie {
                    clauses.push("package(goodfetch-conformance)".to_owned());
                }
                clauses
                    .push("(package(goodfetch-foxhound) & test(/client_conformance/))".to_owned());
                if include_mcp {
                    clauses.push("package(goodfetch-mcp)".to_owned());
                }
                base_filters.push(format!("({})", clauses.join(" | ")));
            } else {
                base_filters.push("test(/client_conformance/)".to_owned());
            }
        }
    } else if !arguments.surfaces.is_empty() {
        for surface in &arguments.surfaces {
            match surface {
                SliceSurface::Cli => {
                    if wants_collie {
                        packages.insert("goodfetch-collie".to_owned());
                    }
                    if wants_foxhound {
                        packages.insert("goodfetch-foxhound".to_owned());
                    }
                }
                SliceSurface::SdkRust => {
                    packages.insert("goodfetch-rpc-client".to_owned());
                    if wants_collie {
                        packages.insert("goodfetch-collie-client".to_owned());
                        packages.insert("goodfetch-collie".to_owned());
                    }
                    if wants_foxhound {
                        packages.insert("goodfetch-foxhound".to_owned());
                    }
                }
                SliceSurface::Mcp => {
                    packages.insert("goodfetch-mcp".to_owned());
                    packages.insert("goodfetch-rpc-client".to_owned());
                    packages.insert("goodfetch-endpoint-guard".to_owned());
                    if wants_collie {
                        packages.insert("goodfetch-collie".to_owned());
                    }
                    if wants_foxhound {
                        packages.insert("goodfetch-foxhound".to_owned());
                    }
                    name_filters.push(
                        "(package(goodfetch-mcp) | package(goodfetch-rpc-client) | package(goodfetch-endpoint-guard) | test(/mcp/))"
                            .to_owned(),
                    );
                }
                SliceSurface::SdkTs | SliceSurface::SdkPy | SliceSurface::Website => {}
            }
        }
    } else if wants_collie != wants_foxhound {
        let source = if wants_foxhound {
            &ctx.foxhound_crates
        } else {
            &ctx.collie_crates
        };
        packages.extend(source.iter().cloned());
    }
    (packages, base_filters, name_filters)
}

fn plan_nextest(
    arguments: &Arguments,
    ctx: &SliceContext,
    wants_collie: bool,
    wants_foxhound: bool,
) -> Result<Option<Invocation>> {
    let (mut packages, base_filters, mut name_filters) =
        nextest_packages_and_surface_filters(arguments, ctx, wants_collie, wants_foxhound);

    // Apply `--module` / `--area`: known workspace crates narrow `-p`, while
    // non-crate module names narrow `-E test(/<name>/)`.
    let mut crate_modules = BTreeSet::new();
    for module in &arguments.modules {
        if ctx.collie_crates.contains(module) || ctx.foxhound_crates.contains(module) {
            crate_modules.insert(module.clone());
        } else {
            name_filters.push(format!("test(/{module}/)"));
        }
    }
    if !crate_modules.is_empty() {
        if packages.is_empty() {
            packages = crate_modules;
        } else {
            packages = packages.intersection(&crate_modules).cloned().collect();
            if packages.is_empty() {
                return Ok(None);
            }
        }
    }

    let mut args = vec!["nextest".to_owned(), "run".to_owned()];

    // Cost tier selection: Rust nextest has no `registry` tier. Single Rust
    // tier uses `-P <tier>`; multiple tiers combine their canonical expressions
    // from `.config/nextest.toml` with `|`.
    let rust_costs: Vec<CostTier> = arguments
        .costs
        .iter()
        .copied()
        .filter(|tier| tier.is_rust_tier())
        .collect();
    if !arguments.costs.is_empty() && rust_costs.is_empty() {
        return Ok(None);
    }
    let mut filter_parts: Vec<String> = Vec::new();
    if rust_costs.len() == 1 {
        args.extend(["-P".to_owned(), rust_costs[0].name().to_owned()]);
    } else if rust_costs.len() > 1 {
        let mut union = Vec::new();
        for tier in &rust_costs {
            let expr = ctx.tier_filters.get(tier).with_context(|| {
                format!("missing cost-tier filter expression for `{}`", tier.name())
            })?;
            union.push(format!("({expr})"));
        }
        filter_parts.push(format!("({})", union.join(" | ")));
    }

    filter_parts.extend(base_filters);

    if !name_filters.is_empty() {
        filter_parts.push(format!("({})", name_filters.join(" | ")));
    }

    if let Some(test) = &arguments.test {
        if let Some((binary, test_name)) = test.split_once(' ') {
            if let Some((pkg, _)) = binary.split_once("::") {
                packages.clear();
                packages.insert(pkg.to_owned());
            } else if ctx.collie_crates.contains(binary) || ctx.foxhound_crates.contains(binary) {
                packages.clear();
                packages.insert(binary.to_owned());
            }
            filter_parts.push(format!("(binary_id({binary}) & test(={test_name}))"));
        } else {
            filter_parts.push(format!("test(/{test}/)"));
        }
    }

    if packages.is_empty() {
        args.push("--workspace".to_owned());
    } else {
        for pkg in packages {
            args.extend(["-p".to_owned(), pkg]);
        }
    }

    if !filter_parts.is_empty() {
        args.extend(["-E".to_owned(), filter_parts.join(" & ")]);
    }

    Ok(Some(Invocation {
        runner: Runner::Nextest,
        program: "cargo".to_owned(),
        args,
    }))
}

fn build_vitest_invocation(
    arguments: &Arguments,
    targets: Vec<String>,
    extra_tags_filter: Option<&str>,
) -> Option<Invocation> {
    if targets.is_empty() {
        return None;
    }
    let mut args = vec!["exec".to_owned(), "vitest".to_owned(), "run".to_owned()];
    let combined_tags_filter = match (
        extra_tags_filter,
        CostTier::vitest_tags_filter(&arguments.costs),
    ) {
        (Some(extra), Some(cost)) => Some(format!("({extra}) && ({cost})")),
        (Some(extra), None) => Some(extra.to_owned()),
        (None, Some(cost)) => Some(cost),
        (None, None) => None,
    };
    if let Some(tags_filter) = combined_tags_filter {
        args.push(format!("--tags-filter={tags_filter}"));
    }
    args.extend(targets);

    for module in &arguments.modules {
        if !module.starts_with("goodfetch-") {
            args.extend(["-t".to_owned(), module.clone()]);
        }
    }
    if let Some(test) = &arguments.test {
        if test.ends_with(".test.ts") {
            args.push(test.clone());
        } else if test.contains(" > ") {
            let pattern = TestId::parse(Runner::Vitest, test)
                .map_or_else(|_| test.clone(), |id| runners::vitest_pattern(&[&id]));
            args.extend(["-t".to_owned(), pattern]);
        } else {
            args.extend(["-t".to_owned(), test.clone()]);
        }
    }

    Some(Invocation {
        runner: Runner::Vitest,
        program: "pnpm".to_owned(),
        args,
    })
}

fn plan_vitest(arguments: &Arguments, wants_collie: bool, wants_foxhound: bool) -> Vec<Invocation> {
    // If every `--module` is a Rust crate name (`goodfetch-*`) and no TS
    // surface was requested, do not run Vitest.
    if arguments.surfaces.is_empty()
        && !arguments.modules.is_empty()
        && arguments
            .modules
            .iter()
            .all(|m| m.starts_with("goodfetch-"))
    {
        return Vec::new();
    }

    let mut invocations = Vec::new();
    if arguments.conformance {
        let include_mcp =
            arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::Mcp);
        let include_ts_sdk =
            arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::SdkTs);
        // MCP conformance tests (`conformance/mcp/tests`) carry cost tags only
        // (no `client_case/*` tag), while TypeScript SDK client conformance
        // tests carry `client_case/*` tags. Emit separate invocations when both
        // are selected so neither filters out the other.
        if include_mcp
            && let Some(inv) =
                build_vitest_invocation(arguments, vec!["conformance/mcp/tests".to_owned()], None)
        {
            invocations.push(inv);
        }
        if include_ts_sdk {
            let mut sdk_targets = Vec::new();
            if wants_collie {
                sdk_targets.push("sdks/typescript/collie".to_owned());
                sdk_targets.push("sdks/typescript/collie-client".to_owned());
            }
            if wants_foxhound {
                sdk_targets.push("sdks/typescript/foxhound".to_owned());
            }
            if let Some(inv) =
                build_vitest_invocation(arguments, sdk_targets, Some("client_case/*"))
            {
                invocations.push(inv);
            }
        }
        return invocations;
    }

    let mut targets: Vec<String> = Vec::new();
    let include_ts_sdk =
        arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::SdkTs);
    let include_mcp = arguments.surfaces.contains(&SliceSurface::Mcp);
    let include_website = arguments.surfaces.contains(&SliceSurface::Website);
    if include_ts_sdk {
        if wants_collie {
            targets.push("sdks/typescript/collie".to_owned());
            targets.push("sdks/typescript/collie-client".to_owned());
        }
        if wants_foxhound {
            targets.push("sdks/typescript/foxhound".to_owned());
        }
    }
    if include_mcp {
        targets.push("conformance/mcp/tests".to_owned());
    }
    if include_website && wants_collie {
        targets.push("website".to_owned());
    }

    if let Some(inv) = build_vitest_invocation(arguments, targets, None) {
        invocations.push(inv);
    }
    invocations
}

fn build_pytest_invocation(
    arguments: &Arguments,
    targets: Vec<String>,
    marker_expr: Option<&str>,
) -> Option<Invocation> {
    if targets.is_empty() {
        return None;
    }
    let mut args = vec!["run".to_owned(), "pytest".to_owned()];
    if arguments.costs.len() == 1 && arguments.costs[0] == CostTier::Hermetic {
        args.push("--ignore-glob=*/tests/integration/*".to_owned());
        args.push("--ignore-glob=*/tests/journeys/*".to_owned());
    }
    if let Some(marker) = marker_expr {
        args.extend(["-m".to_owned(), marker.to_owned()]);
    }
    args.extend(targets);

    let mut k_terms: Vec<String> = arguments
        .modules
        .iter()
        .filter(|m| !m.starts_with("goodfetch-"))
        .cloned()
        .collect();
    if let Some(test) = &arguments.test {
        k_terms.push(test.clone());
    }
    if !k_terms.is_empty() {
        args.extend(["-k".to_owned(), k_terms.join(" or ")]);
    }

    Some(Invocation {
        runner: Runner::Pytest,
        program: "uv".to_owned(),
        args,
    })
}

fn plan_pytest(arguments: &Arguments, wants_collie: bool, wants_foxhound: bool) -> Vec<Invocation> {
    if arguments.surfaces.is_empty()
        && !arguments.modules.is_empty()
        && arguments
            .modules
            .iter()
            .all(|m| m.starts_with("goodfetch-"))
    {
        return Vec::new();
    }

    if !arguments.costs.is_empty()
        && arguments
            .costs
            .iter()
            .all(|tier| *tier == CostTier::Registry)
    {
        return Vec::new();
    }

    if let Some(test) = &arguments.test
        && is_python_test_path(test)
    {
        let mut args = vec!["run".to_owned(), "pytest".to_owned()];
        if arguments.costs.len() == 1 && arguments.costs[0] == CostTier::Hermetic {
            args.push("--ignore-glob=*/tests/integration/*".to_owned());
            args.push("--ignore-glob=*/tests/journeys/*".to_owned());
        }
        args.push(test.clone());
        return vec![Invocation {
            runner: Runner::Pytest,
            program: "uv".to_owned(),
            args,
        }];
    }

    let hermetic_only = arguments.costs == [CostTier::Hermetic];
    let mut invocations = Vec::new();
    if arguments.conformance {
        let include_mcp =
            arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::Mcp);
        let include_py_sdk =
            arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::SdkPy);
        // Python MCP conformance tests (`conformance/mcp/python`) carry no
        // `client_case` marker, while Python SDK client conformance tests use
        // `@pytest.mark.client_case(...)`. Emit separate invocations when both
        // are selected so neither deselects the other.
        if include_mcp
            && !hermetic_only
            && let Some(inv) =
                build_pytest_invocation(arguments, vec!["conformance/mcp/python".to_owned()], None)
        {
            invocations.push(inv);
        }
        if include_py_sdk {
            let mut sdk_targets = Vec::new();
            if wants_collie {
                sdk_targets.push("sdks/python/collie".to_owned());
                sdk_targets.push("sdks/python/collie-client".to_owned());
            }
            if wants_foxhound {
                sdk_targets.push("sdks/python/foxhound".to_owned());
            }
            if let Some(inv) = build_pytest_invocation(arguments, sdk_targets, Some("client_case"))
            {
                invocations.push(inv);
            }
        }
        return invocations;
    }

    let mut targets: Vec<String> = Vec::new();
    let include_py_sdk =
        arguments.surfaces.is_empty() || arguments.surfaces.contains(&SliceSurface::SdkPy);
    let include_mcp = arguments.surfaces.contains(&SliceSurface::Mcp);
    if include_py_sdk {
        if wants_collie {
            targets.push("sdks/python/collie".to_owned());
            targets.push("sdks/python/collie-client".to_owned());
        }
        if wants_foxhound {
            targets.push("sdks/python/foxhound".to_owned());
        }
    }
    if include_mcp && !hermetic_only {
        targets.push("conformance/mcp/python".to_owned());
    }

    if let Some(inv) = build_pytest_invocation(arguments, targets, None) {
        invocations.push(inv);
    }
    invocations
}

fn plan_playwright(arguments: &Arguments, wants_collie: bool) -> Option<Invocation> {
    if !wants_collie {
        return None;
    }
    if arguments.surfaces.is_empty()
        && !arguments.modules.is_empty()
        && arguments
            .modules
            .iter()
            .all(|m| m.starts_with("goodfetch-"))
    {
        return None;
    }
    let mut args = vec![
        "exec".to_owned(),
        "playwright".to_owned(),
        "test".to_owned(),
    ];
    if let Some(test) = &arguments.test {
        if test.ends_with(".spec.ts") {
            args.push(test.clone());
        } else if test.contains(" › ") {
            let pattern = TestId::parse(Runner::Playwright, test)
                .map_or_else(|_| test.clone(), |id| runners::playwright_pattern(&[&id]));
            args.extend(["-g".to_owned(), pattern]);
        } else {
            args.extend(["-g".to_owned(), test.clone()]);
        }
    } else {
        args.push("website".to_owned());
        for module in &arguments.modules {
            if !module.starts_with("goodfetch-") {
                args.extend(["-g".to_owned(), module.clone()]);
            }
        }
    }
    Some(Invocation {
        runner: Runner::Playwright,
        program: "pnpm".to_owned(),
        args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_context() -> SliceContext {
        SliceContext {
            collie_crates: BTreeSet::from([
                "goodfetch-collie".to_owned(),
                "goodfetch-collie-client".to_owned(),
                "goodfetch-conformance".to_owned(),
                "goodfetch-engine".to_owned(),
                "goodfetch-endpoint-guard".to_owned(),
                "goodfetch-mcp".to_owned(),
                "goodfetch-rpc-client".to_owned(),
            ]),
            foxhound_crates: BTreeSet::from([
                "goodfetch-foxhound".to_owned(),
                "goodfetch-frontier".to_owned(),
                "goodfetch-sink".to_owned(),
            ]),
            tier_filters: BTreeMap::from([
                (
                    CostTier::Hermetic,
                    "(binary_id(goodfetch-engine::it) & test(/^dns::/))".to_owned(),
                ),
                (
                    CostTier::Browser,
                    "(binary_id(goodfetch-collie::it) & test(/^page::/))".to_owned(),
                ),
            ]),
            milestone_filters: vec![
                (
                    Runner::Nextest,
                    "--filterset=test(/(^|::)journeys::j001::cli$/)".to_owned(),
                ),
                (
                    Runner::Vitest,
                    "--tags-filter=(J-001 && sdk-typescript)".to_owned(),
                ),
            ],
        }
    }

    #[test]
    fn product_foxhound_selects_foxhound_crates_and_sdks() {
        let args = Arguments {
            products: vec![Product::Foxhound],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        let nextest = invs.iter().find(|i| i.runner == Runner::Nextest).unwrap();
        assert!(nextest.args.contains(&"goodfetch-foxhound".to_owned()));
        assert!(!nextest.args.contains(&"goodfetch-collie".to_owned()));

        let vitest = invs.iter().find(|i| i.runner == Runner::Vitest).unwrap();
        assert!(vitest.args.contains(&"sdks/typescript/foxhound".to_owned()));
        assert!(!vitest.args.contains(&"sdks/typescript/collie".to_owned()));

        let pytest = invs.iter().find(|i| i.runner == Runner::Pytest).unwrap();
        assert!(pytest.args.contains(&"sdks/python/foxhound".to_owned()));
        assert!(invs.iter().all(|i| i.runner != Runner::Playwright));
    }

    #[test]
    fn surface_sdk_ts_runs_vitest_only() {
        let args = Arguments {
            products: vec![Product::Collie],
            surfaces: vec![SliceSurface::SdkTs],
            costs: vec![CostTier::Hermetic],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        assert_eq!(invs[0].runner, Runner::Vitest);
        assert_eq!(
            invs[0].render(),
            "pnpm exec vitest run --tags-filter=!browser && !container && !registry sdks/typescript/collie sdks/typescript/collie-client"
        );
    }

    #[test]
    fn vitest_cost_tiers_emit_native_tags_filters_and_registry_skips_nextest() {
        let registry_args = Arguments {
            products: vec![Product::Collie],
            costs: vec![CostTier::Registry],
            ..Arguments::default()
        };
        let registry_invs = plan(&registry_args, &sample_context()).unwrap();
        assert!(
            registry_invs
                .iter()
                .all(|inv| inv.runner != Runner::Nextest),
            "registry cost tier is Vitest-only and must not emit nextest"
        );
        let vitest = registry_invs
            .iter()
            .find(|inv| inv.runner == Runner::Vitest)
            .unwrap();
        assert!(vitest.args.contains(&"--tags-filter=registry".to_owned()));

        let browser_container = Arguments {
            surfaces: vec![SliceSurface::SdkTs],
            products: vec![Product::Collie],
            costs: vec![CostTier::Browser, CostTier::Container],
            ..Arguments::default()
        };
        let bc_invs = plan(&browser_container, &sample_context()).unwrap();
        assert_eq!(bc_invs.len(), 1);
        assert_eq!(
            bc_invs[0].render(),
            "pnpm exec vitest run --tags-filter=browser || container sdks/typescript/collie sdks/typescript/collie-client"
        );
    }

    #[test]
    fn surface_sdk_py_with_hermetic_cost_ignores_integration_and_journeys() {
        let args = Arguments {
            products: vec![Product::Foxhound],
            surfaces: vec![SliceSurface::SdkPy],
            costs: vec![CostTier::Hermetic],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        assert_eq!(invs[0].runner, Runner::Pytest);
        assert!(
            invs[0]
                .args
                .contains(&"--ignore-glob=*/tests/integration/*".to_owned())
        );
        assert!(invs[0].args.contains(&"sdks/python/foxhound".to_owned()));
    }

    #[test]
    fn surface_website_selects_vitest_and_playwright() {
        let args = Arguments {
            surfaces: vec![SliceSurface::Website],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        let runners: BTreeSet<Runner> = invs.iter().map(|i| i.runner).collect();
        assert_eq!(
            runners,
            BTreeSet::from([Runner::Vitest, Runner::Playwright])
        );
    }

    #[test]
    fn multiple_cost_tiers_compose_canonical_filter_union() {
        let args = Arguments {
            surfaces: vec![SliceSurface::Cli],
            products: vec![Product::Collie],
            costs: vec![CostTier::Hermetic, CostTier::Browser],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        let rendered = invs[0].render();
        assert!(rendered.contains("goodfetch-collie"));
        assert!(rendered.contains("goodfetch-engine::it"));
        assert!(rendered.contains("goodfetch-collie::it"));
        assert!(rendered.contains(" | "));
    }

    #[test]
    fn crate_module_filter_narrows_to_single_nextest_package() {
        let args = Arguments {
            modules: vec!["goodfetch-engine".to_owned()],
            costs: vec![CostTier::Hermetic],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        assert_eq!(
            invs[0].render(),
            "cargo nextest run -P hermetic -p goodfetch-engine"
        );
    }

    #[test]
    fn single_test_routes_to_matching_runner() {
        let py_args = Arguments {
            test: Some("sdks/python/collie/tests/test_smoke.py::test_open".to_owned()),
            ..Arguments::default()
        };
        let py = plan(&py_args, &sample_context()).unwrap();
        assert_eq!(py.len(), 1);
        assert_eq!(py[0].runner, Runner::Pytest);

        let rs_args = Arguments {
            test: Some("goodfetch-engine::it dns::resolves_loopback".to_owned()),
            ..Arguments::default()
        };
        let rs = plan(&rs_args, &sample_context()).unwrap();
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].render(),
            "cargo nextest run -p goodfetch-engine -E (binary_id(goodfetch-engine::it) & test(=dns::resolves_loopback))"
        );
    }

    #[test]
    fn milestone_slice_uses_canonical_journey_filters() {
        let args = Arguments {
            milestones: vec![Milestone::M1],
            products: vec![Product::Collie],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 2);
        assert!(invs[0].render().contains("journeys::j001::cli"));
        assert!(invs[1].render().contains("(J-001 && sdk-typescript)"));
    }

    #[test]
    fn conformance_mode_scopes_to_conformance_suites() {
        let args = Arguments {
            conformance: true,
            surfaces: vec![SliceSurface::Mcp],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        let runners: BTreeSet<Runner> = invs.iter().map(|i| i.runner).collect();
        assert_eq!(
            runners,
            BTreeSet::from([Runner::Nextest, Runner::Vitest, Runner::Pytest])
        );
        let nextest = invs.iter().find(|i| i.runner == Runner::Nextest).unwrap();
        assert!(nextest.args.contains(&"goodfetch-conformance".to_owned()));
        assert!(nextest.args.contains(&"goodfetch-mcp".to_owned()));
        assert!(
            nextest.render().contains(
                "(package(goodfetch-conformance) | (package(goodfetch-foxhound) & test(/client_conformance/)) | package(goodfetch-mcp))"
            ),
            "unexpected MCP nextest conformance filter: {}",
            nextest.render()
        );
        let vitest = invs.iter().find(|i| i.runner == Runner::Vitest).unwrap();
        assert!(vitest.args.contains(&"conformance/mcp/tests".to_owned()));
        assert!(!vitest.render().contains("client_case"));
        let pytest = invs.iter().find(|i| i.runner == Runner::Pytest).unwrap();
        assert!(pytest.args.contains(&"conformance/mcp/python".to_owned()));
        assert!(!pytest.render().contains("client_conformance"));
        assert!(!pytest.render().contains("client_case"));
    }

    #[test]
    fn conformance_without_surface_selects_both_mcp_and_sdk_without_excluding_either() {
        let args = Arguments {
            conformance: true,
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        let runners: BTreeSet<Runner> = invs.iter().map(|i| i.runner).collect();
        assert_eq!(
            runners,
            BTreeSet::from([Runner::Nextest, Runner::Vitest, Runner::Pytest])
        );

        let nextest = invs.iter().find(|i| i.runner == Runner::Nextest).unwrap();
        assert!(
            nextest.render().contains(
                "(package(goodfetch-conformance) | (package(goodfetch-foxhound) & test(/client_conformance/)))"
            ),
            "default conformance nextest must scope goodfetch-foxhound to client_conformance: {}",
            nextest.render()
        );

        let vitest_invs: Vec<&Invocation> =
            invs.iter().filter(|i| i.runner == Runner::Vitest).collect();
        assert_eq!(
            vitest_invs.len(),
            2,
            "expected separate MCP and SDK Vitest invocations"
        );
        let mcp_vitest = vitest_invs
            .iter()
            .find(|i| i.args.contains(&"conformance/mcp/tests".to_owned()))
            .expect("MCP Vitest invocation");
        assert!(
            !mcp_vitest.render().contains("client_case"),
            "MCP Vitest must not pass client_case filter: {}",
            mcp_vitest.render()
        );
        let sdk_vitest = vitest_invs
            .iter()
            .find(|i| i.args.contains(&"sdks/typescript/collie".to_owned()))
            .expect("SDK Vitest invocation");
        assert!(
            sdk_vitest
                .args
                .contains(&"--tags-filter=client_case/*".to_owned()),
            "SDK Vitest must filter by client_case/* tags, not -t: {}",
            sdk_vitest.render()
        );
        assert!(!sdk_vitest.args.contains(&"-t".to_owned()));

        let pytest_invs: Vec<&Invocation> =
            invs.iter().filter(|i| i.runner == Runner::Pytest).collect();
        assert_eq!(
            pytest_invs.len(),
            2,
            "expected separate MCP and SDK pytest invocations"
        );
        let mcp_pytest = pytest_invs
            .iter()
            .find(|i| i.args.contains(&"conformance/mcp/python".to_owned()))
            .expect("MCP pytest invocation");
        assert!(
            !mcp_pytest.render().contains("client_conformance")
                && !mcp_pytest.render().contains("client_case"),
            "MCP pytest must not pass client_conformance/client_case filter: {}",
            mcp_pytest.render()
        );
        let sdk_pytest = pytest_invs
            .iter()
            .find(|i| i.args.contains(&"sdks/python/collie".to_owned()))
            .expect("SDK pytest invocation");
        assert!(
            sdk_pytest.render().contains("-m client_case"),
            "SDK pytest must filter by -m client_case, not -k client_conformance: {}",
            sdk_pytest.render()
        );
        assert!(!sdk_pytest.render().contains("client_conformance"));
    }

    #[test]
    fn conformance_sdk_ts_targets_typescript_sdk_client_cases() {
        let args = Arguments {
            conformance: true,
            surfaces: vec![SliceSurface::SdkTs],
            products: vec![Product::Foxhound],
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        assert!(
            invs[0]
                .args
                .contains(&"sdks/typescript/foxhound".to_owned())
        );
        assert!(
            invs[0]
                .args
                .contains(&"--tags-filter=client_case/*".to_owned())
        );
        assert!(!invs[0].args.contains(&"conformance/mcp/tests".to_owned()));
    }

    #[test]
    fn lib_target_nextest_test_id_scopes_to_crate() {
        let args = Arguments {
            test: Some("goodfetch-engine cdp::driver::tests::foo".to_owned()),
            ..Arguments::default()
        };
        let invs = plan(&args, &sample_context()).unwrap();
        assert_eq!(invs.len(), 1);
        assert!(invs[0].args.contains(&"goodfetch-engine".to_owned()));
        assert!(!invs[0].args.contains(&"--workspace".to_owned()));
    }

    #[test]
    fn canonical_playwright_and_vitest_ids_are_escaped() {
        let pw = plan(
            &Arguments {
                test: Some("website/tests/home.spec.ts › Home (v1)".to_owned()),
                ..Arguments::default()
            },
            &sample_context(),
        )
        .unwrap();
        assert_eq!(pw.len(), 1);
        assert!(pw[0].render().contains("\\(v1\\)"), "{}", pw[0].render());

        let vt = plan(
            &Arguments {
                test: Some("client.test.ts > reconnect (fast)".to_owned()),
                ..Arguments::default()
            },
            &sample_context(),
        )
        .unwrap();
        assert_eq!(vt.len(), 1);
        assert!(vt[0].render().contains("\\(fast\\)"), "{}", vt[0].render());
    }

    #[test]
    fn surface_sdk_rust_and_mcp_include_rpc_client_without_filtering_it_out() {
        let sdk_args = Arguments {
            products: vec![Product::Collie],
            surfaces: vec![SliceSurface::SdkRust],
            ..Arguments::default()
        };
        let sdk_invs = plan(&sdk_args, &sample_context()).unwrap();
        let sdk_nextest = sdk_invs
            .iter()
            .find(|i| i.runner == Runner::Nextest)
            .unwrap();
        assert!(
            sdk_nextest
                .args
                .contains(&"goodfetch-rpc-client".to_owned()),
            "sdk-rust slice must include goodfetch-rpc-client: {}",
            sdk_nextest.render()
        );
        assert!(
            sdk_nextest
                .args
                .contains(&"goodfetch-collie-client".to_owned())
        );

        let mcp_args = Arguments {
            products: vec![Product::Collie],
            surfaces: vec![SliceSurface::Mcp],
            ..Arguments::default()
        };
        let mcp_invs = plan(&mcp_args, &sample_context()).unwrap();
        let mcp_nextest = mcp_invs
            .iter()
            .find(|i| i.runner == Runner::Nextest)
            .unwrap();
        assert!(
            mcp_nextest
                .args
                .contains(&"goodfetch-rpc-client".to_owned()),
            "mcp slice must include goodfetch-rpc-client: {}",
            mcp_nextest.render()
        );
        assert!(
            mcp_nextest
                .render()
                .contains("package(goodfetch-rpc-client)"),
            "mcp slice filter must keep goodfetch-rpc-client tests selected: {}",
            mcp_nextest.render()
        );
        assert!(
            mcp_nextest
                .args
                .contains(&"goodfetch-endpoint-guard".to_owned()),
            "mcp slice must include goodfetch-endpoint-guard: {}",
            mcp_nextest.render()
        );
        assert!(
            mcp_nextest
                .render()
                .contains("package(goodfetch-endpoint-guard)"),
            "mcp slice filter must keep goodfetch-endpoint-guard tests selected: {}",
            mcp_nextest.render()
        );
    }
}
