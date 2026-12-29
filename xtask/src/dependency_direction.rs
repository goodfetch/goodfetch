//! The dependency-direction check over the Cargo workspace's manifests: the
//! directions STYLE.md's crate rules make the compiler enforce.
//! - `goodfetch-test-support` depends on no Goodfetch crate, and every other
//!   crate but `goodfetch-test-client`, `goodfetch-test-lazyfs` and
//!   `goodfetch-bench` (`publish = false`, ADR 0087) takes it only as a
//!   dev-dependency (ADR 0062).
//! - `goodfetch-test-lazyfs` (`publish = false`, ADR 0060) depends on no
//!   Goodfetch crate but `goodfetch-test-support`, and every crate takes it
//!   only as a dev-dependency.
//! - `goodfetch-test-client` depends on no Goodfetch crate but
//!   `goodfetch-protocol` and `goodfetch-test-support`, every other crate
//!   takes it only as a dev-dependency, and `goodfetch-protocol` never takes
//!   it, so its tests never see two copies of its types (ADR 0062's note of
//!   2026-11-07).
//! - A test adapter crate, one of [`TEST_ADAPTERS`] (ADR 0125), has
//!   `publish = false`, every crate takes it only as a dev-dependency, and
//!   no crate among its dependencies, direct or through other workspace
//!   crates, names it in a file under its `src/`, where its unit tests
//!   live: such a test would link two copies of that crate. Their
//!   integration tests may take it, and so may any other crate's unit
//!   tests. `goodfetch-simulation`, turmoil's adapter of `transport`, is
//!   one: only tests run on the Simulation (ADR 0060).
//! - The Proving ground depends on no Goodfetch crate but
//!   `goodfetch-test-support`, so on no engine crate, nor on
//!   `goodfetch-conformance`, `goodfetch-protocol` or `goodfetch-test-client`
//!   (ADR 0032): the oracle stays independent of what it judges.
//! - `goodfetch-conformance` depends on no Goodfetch crate but
//!   `goodfetch-protocol` (and `goodfetch-test-support` for its tests): the
//!   harness tests only through the interface.
//! - `xtask` builds no Goodfetch crate but `goodfetch-protocol`: its
//!   dependencies and build-dependencies take no engine crate, so building
//!   it builds no engine, and `xtask codegen` reads the Products'
//!   executables through what they print (ADR 0072). Its tests may take
//!   any crate as a dev-dependency.
//! - `goodfetch-runtime` depends on no Goodfetch crate: every crate that
//!   builds a Tokio runtime takes it, the test helpers and the Proving ground
//!   included (ADR 0081).
//! - `goodfetch-sync` depends on no Goodfetch crate: every crate that needs
//!   interrupted-state locks or atomics takes it, the confinement helpers, the
//!   test helpers and the Proving ground included (ADRs 0060 and 0148).
//! - `goodfetch-endpoint-guard` (`publish = false`, ADRs 0017, 0049 and 0087)
//!   depends on no counted Goodfetch crate besides `goodfetch-protocol` and
//!   never takes `tokio`, `tokio-util`, `tokio-rustls`, `hyper`, `hyper-util`,
//!   `rustls`, or `goodfetch-runtime`.
//!
//! Beside them, a rule the manifests cannot hold: outside `crates/foxhound/`,
//! only `goodfetch-protocol`, `xtask`, and `goodfetch-bench` name the
//! protocol's `foxhound` module in their source (ADRs 0087, 0099,
//! [`crate::foxhound_module`]).
//!
//! `goodfetch-workspace-hack` (build side, in `[dependencies]`) and
//! `goodfetch-dev-workspace-hack` (code side, in `[dev-dependencies]` only,
//! never in `goodfetch-protocol`), which every non-excluded member takes
//! (ADR 0094), hold no code, `goodfetch-runtime` builds a runtime and nothing
//! else, and `goodfetch-sync` provides interrupted-state locks and atomics and
//! nothing else, so no other rule counts any of them as a Goodfetch crate.
//!
//! The workspace-wide direction of ADR 0087 is cargo-deny's (`deny.toml`).

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context as _, Result};
use proc_macro2::{TokenStream, TokenTree};

use crate::check::Finding;
use crate::foxhound_module;
use crate::metadata::{self, Dependency, Package};
use crate::tree;

const TEST_SUPPORT: &str = "goodfetch-test-support";
const TEST_CLIENT: &str = "goodfetch-test-client";
const TEST_LAZYFS: &str = "goodfetch-test-lazyfs";
/// The test adapter crates (ADR 0125): each implements a Goodfetch
/// interface for tests. The pull request that adds one adds it here.
const TEST_ADAPTERS: [&str; 5] = [
    "goodfetch-simulation",
    "goodfetch-scripted-model",
    "goodfetch-recording-gate",
    "goodfetch-stub-gateway",
    "goodfetch-memory-site",
];
const CONFORMANCE: &str = "goodfetch-conformance";
const CONFINEMENT: &str = "goodfetch-confinement";
const SANDBOX_HELPER: &str = "goodfetch-sandbox";
const FILTER_BROKER: &str = "goodfetch-filter-broker";
const PROTOCOL: &str = "goodfetch-protocol";
const ENDPOINT_GUARD: &str = "goodfetch-endpoint-guard";
const RPC_CLIENT: &str = "goodfetch-rpc-client";
/// Async, HTTP, and TLS runtime dependencies forbidden in
/// `goodfetch-endpoint-guard` so it remains a pure synchronous leaf crate.
const ENDPOINT_GUARD_FORBIDDEN_DEPS: [&str; 7] = [
    "tokio",
    "tokio-util",
    "tokio-rustls",
    "hyper",
    "hyper-util",
    "rustls",
    RUNTIME,
];
const WORKSPACE_HACK: &str = "goodfetch-workspace-hack";
const DEV_WORKSPACE_HACK: &str = "goodfetch-dev-workspace-hack";
const MCP_FIXTURE_SERVER: &str = "goodfetch-mcp-fixture-server";
const RUNTIME: &str = "goodfetch-runtime";
const SYNC: &str = "goodfetch-sync";
const XTASK: &str = "xtask";
/// The standalone cross-platform benchmarking harness crate (ADR 0087 amendment, 2026-11-30).
const BENCH: &str = "goodfetch-bench";
/// The Proving ground's manifest, from the workspace's root (ADR 0032).
const PROVING_GROUND_MANIFEST: &str = "proving-ground/Cargo.toml";

pub(crate) fn check(cargo: &OsStr, root: &Path) -> Result<Vec<Finding>> {
    let mut packages = metadata::packages(cargo, root)?;
    let root = tree::strip_verbatim_prefix(
        root.canonicalize()
            .with_context(|| format!("resolving {}", root.display()))?,
    );
    for package in &mut packages {
        package.manifest_path = tree::normalize_path(&package.manifest_path);
    }
    let is_member = |dependency: &Dependency| is_counted_member(dependency, &packages);
    let mut findings = Vec::new();
    for package in &packages {
        let members = || package.dependencies.iter().filter(|d| is_member(d));
        takes_none(package, members().next(), &mut findings);
        takes_test_crates_as_dev_only(package, &mut findings);
        if TEST_ADAPTERS.contains(&package.name.as_str())
            && !package.publish.as_ref().is_some_and(Vec::is_empty)
        {
            findings.push(Finding::new(
                "test-adapter-published",
                &package.name,
                "a test adapter has `publish = false` (ADR 0125)",
            ));
        }
        check_test_lazyfs(package, &mut members(), &mut findings);
        check_test_client(package, &mut members(), &mut findings);
        check_endpoint_guard(package, &mut members(), &mut findings);
        check_rpc_client(package, &mut members(), &mut findings);
        if is_proving_ground(package, &root)
            && let Some(dependency) = members().find(|d| d.name != TEST_SUPPORT)
        {
            findings.push(Finding::new(
                "proving-ground-depends-on-goodfetch",
                &package.name,
                format!(
                    "the Proving ground depends on `{}`; it takes no Goodfetch crate but `{TEST_SUPPORT}`",
                    dependency.name
                ),
            ));
        }
        check_sandbox_helper(package, &mut members(), &mut findings);
        if package.name == CONFORMANCE
            && let Some(dependency) =
                members().find(|d| d.name != PROTOCOL && d.name != TEST_SUPPORT)
        {
            findings.push(Finding::new(
                "conformance-depends-on-more-than-protocol",
                &package.name,
                format!(
                    "it depends on `{}`; it takes no Goodfetch crate but `{PROTOCOL}`",
                    dependency.name
                ),
            ));
        }
        if package.name != PROTOCOL && package.name != XTASK && package.name != BENCH {
            foxhound_module::check(&root, package, &mut findings)?;
        }
        check_bench_isolation(package, &mut findings);
        if package.name == XTASK
            && let Some(dependency) =
                members().find(|d| d.name != PROTOCOL && d.kind.as_deref() != Some("dev"))
        {
            findings.push(Finding::new(
                "xtask-builds-a-goodfetch-crate",
                &package.name,
                format!(
                    "it builds `{}`; outside `[dev-dependencies]` it takes no Goodfetch crate but `{PROTOCOL}`",
                    dependency.name
                ),
            ));
        }
    }
    for adapter in TEST_ADAPTERS {
        in_unit_tests_of_its_dependencies(adapter, &packages, &root, &mut findings)?;
    }
    Ok(findings)
}

/// Enforces ADR 0060's isolation for `goodfetch-test-lazyfs`: never published,
/// depends on no Goodfetch crate besides `goodfetch-test-support`, and taken
/// only as a dev-dependency.
fn check_test_lazyfs<'a>(
    package: &Package,
    members: &mut impl Iterator<Item = &'a Dependency>,
    findings: &mut Vec<Finding>,
) {
    if package.name == TEST_LAZYFS {
        if !package.publish.as_ref().is_some_and(Vec::is_empty) {
            findings.push(Finding::new(
                "test-lazyfs-published",
                &package.name,
                "the LazyFS test helper has `publish = false` (ADR 0060)",
            ));
        }
        if let Some(dependency) = members.find(|d| d.name != TEST_SUPPORT) {
            findings.push(Finding::new(
                "test-lazyfs-depends-on-more-than-test-support",
                &package.name,
                format!(
                    "it depends on `{}`; it takes no Goodfetch crate but `{TEST_SUPPORT}`",
                    dependency.name
                ),
            ));
        }
    } else if takes_outside_dev(package, TEST_LAZYFS) {
        findings.push(Finding::new(
            "test-lazyfs-not-dev-only",
            &package.name,
            format!("it takes `{TEST_LAZYFS}` outside `[dev-dependencies]`"),
        ));
    }
}

/// Enforces ADR 0062's 2026-11-07 rules for `goodfetch-test-client`: depends
/// only on `goodfetch-protocol` and `goodfetch-test-support`, is never taken
/// by `goodfetch-protocol`, and is only ever a dev-dependency.
fn check_test_client<'a>(
    package: &Package,
    members: &mut impl Iterator<Item = &'a Dependency>,
    findings: &mut Vec<Finding>,
) {
    if package.name == TEST_CLIENT
        && let Some(dependency) = members.find(|d| d.name != PROTOCOL && d.name != TEST_SUPPORT)
    {
        findings.push(Finding::new(
            "test-client-depends-on-more-than-protocol",
            &package.name,
            format!(
                "it depends on `{}`; it takes no Goodfetch crate but `{PROTOCOL}` and `{TEST_SUPPORT}`",
                dependency.name
            ),
        ));
    } else if package.name == PROTOCOL && package.dependencies.iter().any(|d| d.name == TEST_CLIENT)
    {
        findings.push(Finding::new(
            "protocol-takes-test-client",
            &package.name,
            format!("it takes `{TEST_CLIENT}`, which would give its tests two copies of its types"),
        ));
    } else if takes_outside_dev(package, TEST_CLIENT) {
        findings.push(Finding::new(
            "test-client-not-dev-only",
            &package.name,
            format!("it takes `{TEST_CLIENT}` outside `[dev-dependencies]`"),
        ));
    }
}

/// Enforces pure synchronous isolation for `goodfetch-endpoint-guard`
/// (ADRs 0017, 0049, and 0087): never published (`publish = false`), depends
/// on no counted Goodfetch crate besides `goodfetch-protocol`, and never takes
/// `tokio`, `tokio-util`, `tokio-rustls`, `hyper`, `hyper-util`, `rustls`, or
/// `goodfetch-runtime`.
fn check_endpoint_guard<'a>(
    package: &Package,
    members: &mut impl Iterator<Item = &'a Dependency>,
    findings: &mut Vec<Finding>,
) {
    if package.name != ENDPOINT_GUARD {
        return;
    }
    if !package.publish.as_ref().is_some_and(Vec::is_empty) {
        findings.push(Finding::new(
            "endpoint-guard-published",
            &package.name,
            format!("`{ENDPOINT_GUARD}` is an internal leaf crate with `publish = false`"),
        ));
    }
    if let Some(dependency) = members.find(|d| d.name != PROTOCOL) {
        findings.push(Finding::new(
            "endpoint-guard-depends-on-more-than-protocol",
            &package.name,
            format!(
                "it depends on `{}`; `{ENDPOINT_GUARD}` takes no counted Goodfetch crate besides `{PROTOCOL}`",
                dependency.name
            ),
        ));
    }
    if let Some(dependency) = package
        .dependencies
        .iter()
        .find(|d| ENDPOINT_GUARD_FORBIDDEN_DEPS.contains(&d.name.as_str()))
    {
        findings.push(Finding::new(
            "endpoint-guard-forbidden-dependency",
            &package.name,
            format!(
                "it depends on `{}`; `{ENDPOINT_GUARD}` stays pure synchronous with no async/HTTP/TLS runtime dependencies",
                dependency.name
            ),
        ));
    }
}

/// Enforces ADR 0038 and ADR 0055 isolation for `goodfetch-rpc-client`:
/// depends on no counted Goodfetch crate besides `goodfetch-protocol` (with
/// `goodfetch-test-support` permitted in `[dev-dependencies]` only;
/// `goodfetch-sync`, `goodfetch-runtime`, and workspace-hack crates are
/// uncounted).
fn check_rpc_client<'a>(
    package: &Package,
    members: &mut impl Iterator<Item = &'a Dependency>,
    findings: &mut Vec<Finding>,
) {
    if package.name == RPC_CLIENT
        && let Some(dependency) = members.find(|d| {
            d.name != PROTOCOL && !(d.kind.as_deref() == Some("dev") && d.name == TEST_SUPPORT)
        })
    {
        findings.push(Finding::new(
            "rpc-client-depends-on-more-than-protocol",
            &package.name,
            format!(
                "it depends on `{}`; `{RPC_CLIENT}` takes no counted Goodfetch crate besides `{PROTOCOL}` (and `{TEST_SUPPORT}` in `[dev-dependencies]`)",
                dependency.name
            ),
        ));
    }
}

/// Enforces ADR 0087's non-product tooling isolation for `goodfetch-bench`:
/// never published, and never taken as a normal or build dependency by any crate.
fn check_bench_isolation(package: &Package, findings: &mut Vec<Finding>) {
    if package.name == BENCH && !package.publish.as_ref().is_some_and(Vec::is_empty) {
        findings.push(Finding::new(
            "bench-published",
            &package.name,
            "the benchmarking crate is never published (`publish = false`, ADR 0087)",
        ));
    }
    if takes_outside_dev(package, BENCH) {
        findings.push(Finding::new(
            "bench-not-shipped",
            &package.name,
            format!(
                "it takes `{BENCH}` outside `[dev-dependencies]`; `{BENCH}` never ships in either Product (ADR 0087)"
            ),
        ));
    }
}

/// Enforces ADR 0033's rule that `goodfetch-sandbox` and
/// `goodfetch-filter-broker` link only `goodfetch-confinement` (and
/// `goodfetch-protocol`) and never the engine.
fn check_sandbox_helper<'a>(
    package: &Package,
    members: &mut impl Iterator<Item = &'a Dependency>,
    findings: &mut Vec<Finding>,
) {
    if (package.name == SANDBOX_HELPER || package.name == FILTER_BROKER)
        && let Some(dependency) = members.find(|d| {
            d.name != CONFINEMENT && d.name != PROTOCOL && d.kind.as_deref() != Some("dev")
        })
    {
        let code = if package.name == FILTER_BROKER {
            "filter-broker-depends-on-engine"
        } else {
            "sandbox-helper-depends-on-engine"
        };
        findings.push(Finding::new(
            code,
            &package.name,
            format!(
                "it depends on `{}`; `{}` links `{CONFINEMENT}` (and `{PROTOCOL}`) and never the engine (ADR 0033)",
                dependency.name, package.name
            ),
        ));
    }
}

/// A finding for each file under the `src/` of a crate among `adapter`'s
/// dependencies, direct or through other workspace crates, that names it.
/// `root` is the workspace's, canonical.
fn in_unit_tests_of_its_dependencies(
    adapter: &str,
    packages: &[Package],
    root: &Path,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let package = |name: &str| packages.iter().find(|package| package.name == name);
    let mut dependencies = BTreeSet::new();
    let mut next = vec![adapter];
    while let Some(name) = next.pop() {
        for dependency in package(name)
            .iter()
            .flat_map(|package| &package.dependencies)
        {
            if dependency.kind.as_deref() != Some("dev")
                && package(&dependency.name).is_some()
                && dependencies.insert(dependency.name.as_str())
            {
                next.push(&dependency.name);
            }
        }
    }
    for name in dependencies {
        let Some(dependency) = package(name) else {
            continue;
        };
        let names: BTreeSet<String> = dependency
            .dependencies
            .iter()
            .filter(|taken| taken.name == adapter)
            .map(|taken| taken.rename.as_deref().unwrap_or(adapter).replace('-', "_"))
            .collect();
        if names.is_empty() {
            continue;
        }
        let source = dependency
            .manifest_path
            .parent()
            .context("a manifest sits in a folder")?
            .join("src");
        let mut paths = Vec::new();
        if source.is_dir() {
            foxhound_module::rust_files(&source, &mut paths)?;
        }
        paths.sort();
        for path in paths {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let tokens: TokenStream = text
                .parse()
                .map_err(|error| anyhow::anyhow!("reading {} as Rust: {error}", path.display()))?;
            if names_any(tokens, &names) {
                let relative =
                    tree::strip_normalized_prefix(root, &path).unwrap_or_else(|| path.clone());
                findings.push(Finding::new(
                    "test-adapter-in-unit-tests-of-its-dependency",
                    tree::slashed(&relative),
                    format!(
                        "`{name}` names the test adapter `{adapter}` under its `src/`, which depends on `{name}`: a unit test there would link two copies of `{name}`; take it in `tests/` (ADR 0125)"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Whether an identifier of `stream`, macro invocations' included, is one
/// of `names`.
fn names_any(stream: TokenStream, names: &BTreeSet<String>) -> bool {
    stream.into_iter().any(|token| match token {
        TokenTree::Group(group) => names_any(group.stream(), names),
        TokenTree::Ident(ident) => names.contains(&ident.to_string()),
        _ => false,
    })
}

/// The crates that take no Goodfetch crate, `goodfetch-runtime`,
/// `goodfetch-sync` and `goodfetch-test-support`: `member` is the first one
/// `package` takes.
fn takes_none(package: &Package, member: Option<&Dependency>, findings: &mut Vec<Finding>) {
    let code = match package.name.as_str() {
        RUNTIME => "runtime-depends-on-goodfetch",
        SYNC => "sync-depends-on-goodfetch",
        TEST_SUPPORT => "test-support-depends-on-goodfetch",
        _ => return,
    };
    if let Some(dependency) = member {
        findings.push(Finding::new(
            code,
            &package.name,
            format!("it depends on the workspace crate `{}`", dependency.name),
        ));
    }
}

/// `goodfetch-test-support`, which `goodfetch-test-client`,
/// `goodfetch-test-lazyfs` and `goodfetch-bench` (`publish = false`, ADR 0087)
/// alone take as a normal dependency, the test adapters, which no crate does,
/// and `goodfetch-dev-workspace-hack`, which stays in `[dev-dependencies]` and
/// out of `goodfetch-protocol` (ADR 0094).
fn takes_test_crates_as_dev_only(package: &Package, findings: &mut Vec<Finding>) {
    if package.name != TEST_SUPPORT
        && package.name != TEST_CLIENT
        && package.name != TEST_LAZYFS
        && package.name != BENCH
        && takes_outside_dev(package, TEST_SUPPORT)
    {
        findings.push(Finding::new(
            "test-support-not-dev-only",
            &package.name,
            format!("it takes `{TEST_SUPPORT}` outside `[dev-dependencies]`"),
        ));
    }
    for adapter in TEST_ADAPTERS {
        if takes_outside_dev(package, adapter) {
            findings.push(Finding::new(
                "test-adapter-not-dev-only",
                &package.name,
                format!(
                    "it takes the test adapter `{adapter}` outside `[dev-dependencies]` (ADR 0125)"
                ),
            ));
        }
    }
    if package.name == MCP_FIXTURE_SERVER && !package.publish.as_ref().is_some_and(Vec::is_empty) {
        findings.push(Finding::new(
            "mcp-fixture-server-published",
            &package.name,
            "the MCP conformance fixture server is never published (`publish = false`, ADR 0070)",
        ));
    }
    if takes_outside_dev(package, MCP_FIXTURE_SERVER) {
        findings.push(Finding::new(
            "mcp-fixture-server-not-dev-only",
            &package.name,
            format!(
                "it takes `{MCP_FIXTURE_SERVER}` outside `[dev-dependencies]`; the MCP fixture server is never shipped (ADR 0070)"
            ),
        ));
    }
    if takes_outside_dev(package, DEV_WORKSPACE_HACK) {
        findings.push(Finding::new(
            "dev-workspace-hack-not-dev-only",
            &package.name,
            format!("it takes `{DEV_WORKSPACE_HACK}` outside `[dev-dependencies]` (ADR 0094)"),
        ));
    }
    if package.name == PROTOCOL
        && package
            .dependencies
            .iter()
            .any(|dependency| dependency.name == DEV_WORKSPACE_HACK)
    {
        findings.push(Finding::new(
            "protocol-takes-dev-workspace-hack",
            &package.name,
            format!(
                "it takes `{DEV_WORKSPACE_HACK}`, which must stay out of `{PROTOCOL}` for the Kennel (ADRs 0094 and 0141)"
            ),
        ));
    }
}

/// Whether `package` takes the workspace crate `name` as a normal or build
/// dependency.
fn takes_outside_dev(package: &Package, name: &str) -> bool {
    package
        .dependencies
        .iter()
        .any(|dependency| dependency.name == name && dependency.kind.as_deref() != Some("dev"))
}

fn is_proving_ground(package: &Package, root: &Path) -> bool {
    tree::normalize_path(&package.manifest_path)
        == tree::normalize_path(&root.join(PROVING_GROUND_MANIFEST))
}

/// Whether `dependency` names a workspace member counted by dependency-direction
/// rules: neither workspace-hack crate, `goodfetch-runtime`, nor
/// `goodfetch-sync` counts.
fn is_counted_member(dependency: &Dependency, packages: &[Package]) -> bool {
    !matches!(
        dependency.name.as_str(),
        WORKSPACE_HACK | DEV_WORKSPACE_HACK | RUNTIME | SYNC
    ) && packages
        .iter()
        .any(|package| package.name == dependency.name)
}
