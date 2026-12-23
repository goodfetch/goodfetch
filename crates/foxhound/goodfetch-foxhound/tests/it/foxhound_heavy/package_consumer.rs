//! Packaged-crate consumer and dual-Product Cargo root verification for
//! `goodfetch-foxhound` (issue 3647; ADRs 0069, 0090, 0094, 0095).
//!
//! Stages a publishable copy of `goodfetch-foxhound` (matching `xtask release
//! prepare` without modifying the checkout), packages it with `cargo package
//! --offline --no-verify`, unpacks the `.crate` archive outside the workspace,
//! builds and runs a temporary consumer binary against the unpacked crate,
//! installs both `goodfetch-collie` and the unpacked `goodfetch-foxhound`
//! crate into one Cargo root, and runs both executables.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use goodfetch_test_support::{TestEnv, cargo_command, command};

const WORKSPACE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");
const FOXHOUND_MANIFEST: &str = include_str!("../../../Cargo.toml");

/// Environment variables Cargo sets for build scripts / tests that would
/// invalidate `rerun-if-env-changed` fingerprints when inherited by a child
/// Cargo invocation (mirrors `xtask/src/child_cargo.rs`).
const CARGO_RUN_VARIABLES: [&str; 23] = [
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_MANIFEST_LINKS",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_NAME",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_RUST_VERSION",
    "CARGO_PKG_README",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_TMPDIR",
    "CARGO_RUSTC_CURRENT_DIR",
    "OUT_DIR",
];

#[derive(Debug, PartialEq, Eq)]
struct PrebuiltCiTest {
    target: String,
    target_dir: PathBuf,
}

/// Preserves prebuilt executables in `<prebuilt.target_dir>/<target>/ci-test/`
/// (specifically `goodfetch-foxhound`, whose real git `commit_sha` would
/// otherwise be overwritten by installing the unpacked `.crate` outside the
/// git checkout) and removes stray `goodfetch-foxhound-consumer` artifacts on
/// drop.
struct PrebuiltArtifactsGuard {
    ci_test_dir: PathBuf,
    backup_dir: PathBuf,
    backed_up: Vec<String>,
    restored: bool,
}

impl PrebuiltArtifactsGuard {
    fn new(prebuilt: &PrebuiltCiTest, backup_dir: PathBuf) -> Self {
        let ci_test_dir = prebuilt.target_dir.join(&prebuilt.target).join("ci-test");
        Self::for_dir(ci_test_dir, backup_dir)
    }

    fn for_dir(ci_test_dir: PathBuf, backup_dir: PathBuf) -> Self {
        std::fs::create_dir_all(&backup_dir).expect("create prebuilt backup directory");
        let mut backed_up = Vec::new();
        for binary in ["goodfetch-collie", "goodfetch-foxhound"] {
            let exe_name = format!("{binary}{}", std::env::consts::EXE_SUFFIX);
            let src = ci_test_dir.join(&exe_name);
            if src.is_file() {
                std::fs::copy(&src, backup_dir.join(&exe_name))
                    .unwrap_or_else(|err| panic!("back up prebuilt {exe_name}: {err}"));
                backed_up.push(exe_name);
            }
        }
        Self {
            ci_test_dir,
            backup_dir,
            backed_up,
            restored: false,
        }
    }

    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        for name in &self.backed_up {
            let backup = self.backup_dir.join(name);
            let target = self.ci_test_dir.join(name);
            if !backup.is_file() {
                continue;
            }
            let staging = self.ci_test_dir.join(format!(".{name}.restore-tmp"));
            if std::fs::copy(&backup, &staging).is_ok() {
                if std::fs::rename(&staging, &target).is_err() {
                    let _ = std::fs::remove_file(&target);
                    if std::fs::rename(&staging, &target).is_err() {
                        let _ = std::fs::remove_file(&staging);
                        let _ = std::fs::copy(&backup, &target);
                    }
                }
            } else {
                let _ = std::fs::remove_file(&staging);
                let _ = std::fs::copy(&backup, &target);
            }
        }
        for stray in [
            format!(
                "goodfetch-foxhound-consumer{}",
                std::env::consts::EXE_SUFFIX
            ),
            "goodfetch-foxhound-consumer.d".to_owned(),
            "goodfetch-foxhound-consumer.pdb".to_owned(),
            "goodfetch_foxhound_consumer.pdb".to_owned(),
        ] {
            let _ = std::fs::remove_file(self.ci_test_dir.join(stray));
        }
        let dsym = self.ci_test_dir.join("goodfetch-foxhound-consumer.dSYM");
        if dsym.is_dir() {
            let _ = std::fs::remove_dir_all(dsym);
        }
    }
}

impl Drop for PrebuiltArtifactsGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn detect_prebuilt_ci_test(workspace_root: &Path) -> Option<PrebuiltCiTest> {
    let target = std::env::var("TARGET").ok()?;
    detect_prebuilt_ci_test_in(workspace_root, &target)
}

fn detect_prebuilt_ci_test_in(workspace_root: &Path, target: &str) -> Option<PrebuiltCiTest> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let target_dir = workspace_root.join("target");
    target_dir
        .join(target)
        .join("ci-test")
        .join("deps")
        .is_dir()
        .then(|| PrebuiltCiTest {
            target: target.to_owned(),
            target_dir,
        })
}

#[test]
fn foxhound_crate_binstall_metadata_points_at_release_archive() {
    let parsed: toml::Value =
        toml::from_str(FOXHOUND_MANIFEST).expect("parse goodfetch-foxhound Cargo.toml");
    let binstall = &parsed["package"]["metadata"]["binstall"];
    assert_eq!(
        binstall["pkg-url"].as_str(),
        Some("{ repo }/releases/download/v{ version }/{ name }-{ target }.tar.xz"),
    );
    assert_eq!(binstall["pkg-fmt"].as_str(), Some("txz"));
    assert_eq!(binstall["bin-dir"].as_str(), Some("{ bin }{ binary-ext }"));
}

#[test]
fn foxhound_packaged_crate_consumer_and_dual_cargo_root() {
    let env = TestEnv::new();
    let workspace_root = strip_verbatim_prefix(
        Path::new(WORKSPACE_ROOT)
            .canonicalize()
            .expect("workspace root canonicalizes"),
    );
    let work = env.folder().join("foxhound cargo consumer");
    let prebuilt = detect_prebuilt_ci_test(&workspace_root);
    let prebuilt_target = prebuilt.as_ref().map(|item| item.target.as_str());
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    let zig_cache =
        uses_zig_musl_toolchain(&host_env, prebuilt_target).then(SpaceFreeZigCache::new);
    let zig_cache_root = zig_cache.as_ref().map(SpaceFreeZigCache::root_path);

    let staged = stage_publishable_foxhound(&workspace_root, &work);
    let crate_file = package_crate(&env, &staged.manifest_path, &work.join("package target"));

    let unified_root = work.join("unified");
    let unpacked = unpack_crate(&crate_file, &unified_root.join("unpacked"));

    for required in [
        "Cargo.toml",
        "build.rs",
        "src/lib.rs",
        "src/main.rs",
        "src/generated/settings.rs",
        "generated/skills.rs",
    ] {
        assert!(
            unpacked.join(required).is_file(),
            "unpacked .crate omitted {required} in {}",
            unpacked.display(),
        );
    }

    let unified_plan = resolve_unified_feature_plan(
        &env,
        &workspace_root,
        prebuilt_target,
        zig_cache_root,
        &staged.workspace_crates,
    );
    let unified = write_unified_workspace(&UnifiedWorkspaceInputs {
        env: &env,
        unified_root: &unified_root,
        unpacked: &unpacked,
        workspace_root: &workspace_root,
        prebuilt_target,
        zig_cache_root,
        root_doc: &staged.root_doc,
        patches: &staged.patches,
        patched_workspace_crates: &unified_plan.patched_workspace_crates,
        host_env: &host_env,
        unifier_deps: &unified_plan.unifier_deps,
    });

    let cargo_root = work.join("cargo root");

    if let Some(prebuilt) = prebuilt {
        // Release suite cells keep `target/$TARGET/ci-test/{deps,build,.fingerprint}`
        // warm from the cell's `build` step (`ci/release/cell.sh`). Reuse it
        // sequentially inside one unified workspace matching `xtask test-tools`
        // features and workspace-member `opt-level = 0` so ~590 third-party
        // crates stay Fresh, while preserving the prebuilt `goodfetch-collie`
        // and `goodfetch-foxhound` binaries' real git `commit_sha` and cleaning
        // up stray `goodfetch-foxhound-consumer` outputs.
        let mut prebuilt_guard =
            PrebuiltArtifactsGuard::new(&prebuilt, work.join("prebuilt-backup"));
        let target_arg = Some(prebuilt.target.as_str());

        let collie_install = build_cargo(&env, &workspace_root, target_arg, zig_cache_root)
            .args(["install", "--path"])
            .arg(&unified.staged_collie)
            .args(["--features", "executable", "--root"])
            .arg(&cargo_root)
            .args([
                "--offline",
                "--locked",
                "--profile",
                "ci-test",
                "--target",
                &prebuilt.target,
                "--target-dir",
            ])
            .arg(&prebuilt.target_dir)
            .output()
            .expect("cargo install goodfetch-collie runs");
        assert!(
            collie_install.status.success(),
            "cargo install goodfetch-collie failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&collie_install.stdout),
            String::from_utf8_lossy(&collie_install.stderr),
        );

        let build = build_cargo(&env, &workspace_root, target_arg, zig_cache_root)
            .arg("build")
            .arg("--manifest-path")
            .arg(&unified.manifest_path)
            .args([
                "-p",
                "goodfetch-foxhound-consumer",
                "--offline",
                "--locked",
                "--profile",
                "ci-test",
                "--target",
                &prebuilt.target,
                "--target-dir",
            ])
            .arg(&prebuilt.target_dir)
            .output()
            .expect("cargo build consumer runs");
        assert!(
            build.status.success(),
            "temporary consumer build against unpacked goodfetch-foxhound .crate failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr),
        );

        let consumer_bin = prebuilt
            .target_dir
            .join(&prebuilt.target)
            .join("ci-test")
            .join(format!(
                "goodfetch-foxhound-consumer{}",
                std::env::consts::EXE_SUFFIX
            ));
        command(&env, &consumer_bin)
            .assert()
            .success()
            .stdout("goodfetch-foxhound-consumer ok\n");

        let foxhound_install = build_cargo(&env, &workspace_root, target_arg, zig_cache_root)
            .args(["install", "--path"])
            .arg(&unpacked)
            .args(["--features", "executable", "--root"])
            .arg(&cargo_root)
            .args([
                "--offline",
                "--locked",
                "--profile",
                "ci-test",
                "--target",
                &prebuilt.target,
                "--target-dir",
            ])
            .arg(&prebuilt.target_dir)
            .output()
            .expect("cargo install goodfetch-foxhound runs");
        assert!(
            foxhound_install.status.success(),
            "cargo install goodfetch-foxhound from unpacked .crate failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&foxhound_install.stdout),
            String::from_utf8_lossy(&foxhound_install.stderr),
        );

        prebuilt_guard.restore();
        assert_installed_executables(&env, &cargo_root);
        return;
    }

    // Keep compiled artifacts in ONE shared target subdir under
    // `CARGO_TARGET_TMPDIR` so `goodfetch-collie`, `consumer`, and unpacked
    // `goodfetch-foxhound` share one unified feature graph and compile each
    // dependency and `goodfetch-foxhound`'s library target at most once.
    let unified_target = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("foxhound-package-consumer")
        .join("unified");

    let collie_install = build_cargo(&env, &workspace_root, None, zig_cache_root)
        .args(["install", "--path"])
        .arg(&unified.staged_collie)
        .args(["--features", "executable", "--root"])
        .arg(&cargo_root)
        .args(["--offline", "--locked", "--debug", "--target-dir"])
        .arg(&unified_target)
        .output()
        .expect("cargo install goodfetch-collie runs");
    assert!(
        collie_install.status.success(),
        "cargo install goodfetch-collie failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&collie_install.stdout),
        String::from_utf8_lossy(&collie_install.stderr),
    );

    let build = build_cargo(&env, &workspace_root, None, zig_cache_root)
        .arg("build")
        .arg("--manifest-path")
        .arg(&unified.manifest_path)
        .args([
            "-p",
            "goodfetch-foxhound-consumer",
            "--offline",
            "--locked",
            "--target-dir",
        ])
        .arg(&unified_target)
        .output()
        .expect("cargo build consumer runs");
    assert!(
        build.status.success(),
        "temporary consumer build against unpacked goodfetch-foxhound .crate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr),
    );

    let consumer_bin = unified_target.join("debug").join(format!(
        "goodfetch-foxhound-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    command(&env, &consumer_bin)
        .assert()
        .success()
        .stdout("goodfetch-foxhound-consumer ok\n");

    let foxhound_install = build_cargo(&env, &workspace_root, None, zig_cache_root)
        .args(["install", "--path"])
        .arg(&unpacked)
        .args(["--features", "executable", "--root"])
        .arg(&cargo_root)
        .args(["--offline", "--locked", "--debug", "--target-dir"])
        .arg(&unified_target)
        .output()
        .expect("cargo install goodfetch-foxhound runs");
    assert!(
        foxhound_install.status.success(),
        "cargo install goodfetch-foxhound from unpacked .crate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&foxhound_install.stdout),
        String::from_utf8_lossy(&foxhound_install.stderr),
    );

    assert_installed_executables(&env, &cargo_root);
}

#[test]
fn prebuilt_ci_test_detection_and_profile_serialization() {
    let env = TestEnv::new();
    let root = env.folder().join("ws");
    let deps = root.join("target/x86_64-unknown-linux-musl/ci-test/deps");
    assert_eq!(
        detect_prebuilt_ci_test_in(&root, "x86_64-unknown-linux-musl"),
        None
    );
    std::fs::create_dir_all(&deps).unwrap();
    assert_eq!(
        detect_prebuilt_ci_test_in(&root, "x86_64-unknown-linux-musl"),
        Some(PrebuiltCiTest {
            target: "x86_64-unknown-linux-musl".to_owned(),
            target_dir: root.join("target"),
        })
    );
    assert_eq!(detect_prebuilt_ci_test_in(&root, "  "), None);

    let root_text = std::fs::read_to_string(Path::new(WORKSPACE_ROOT).join("Cargo.toml")).unwrap();
    let root_doc: toml::Table = toml::from_str(&root_text).unwrap();
    let serialized = serialize_profiles(&root_doc);
    let reparsed: toml::Table = toml::from_str(&serialized).unwrap();
    let profiles = reparsed["profile"].as_table().unwrap();
    assert!(profiles.contains_key("dev"));
    assert!(profiles.contains_key("ci-test"));
}

fn assert_installed_executables(env: &TestEnv, cargo_root: &Path) {
    for executable in ["goodfetch-collie", "goodfetch-foxhound"] {
        let installed = cargo_root
            .join("bin")
            .join(format!("{executable}{}", std::env::consts::EXE_SUFFIX));
        let output = command(env, &installed)
            .arg("--version")
            .output()
            .expect("installed executable runs");
        assert!(
            output.status.success(),
            "{executable} --version failed: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.starts_with(&format!("{executable} ")),
            "unexpected `{executable} --version` stdout: {stdout:?}",
        );
    }
}

struct StagedPublishableFoxhound {
    manifest_path: PathBuf,
    root_doc: toml::Table,
    patches: BTreeMap<String, String>,
    workspace_crates: BTreeSet<String>,
}

/// Stages a temporary single-member publishable workspace holding a copy of
/// `goodfetch-foxhound`, returning its manifest path, parsed root `Cargo.toml`,
/// the `[patch.crates-io]` map needed by the unified workspace, and the set of
/// workspace-member crate names.
fn stage_publishable_foxhound(workspace_root: &Path, work: &Path) -> StagedPublishableFoxhound {
    let staged_ws = work.join("staged workspace");
    let staged_crate = staged_ws.join("goodfetch-foxhound");
    std::fs::create_dir_all(&staged_crate).unwrap();

    let root_text = std::fs::read_to_string(workspace_root.join("Cargo.toml")).unwrap();
    let original_root_doc: toml::Table = toml::from_str(&root_text).unwrap();
    let mut root_doc = original_root_doc.clone();

    let workspace = root_doc
        .get_mut("workspace")
        .and_then(toml::Value::as_table_mut)
        .expect("root Cargo.toml has [workspace]");
    workspace.insert(
        "members".to_owned(),
        toml::Value::Array(vec![toml::Value::String("goodfetch-foxhound".to_owned())]),
    );
    workspace.remove("exclude");
    let workspace_package = workspace
        .get_mut("package")
        .and_then(toml::Value::as_table_mut)
        .expect("root Cargo.toml has [workspace.package]");
    workspace_package.insert("publish".to_owned(), toml::Value::Boolean(true));
    let workspace_version = workspace_package
        .get("version")
        .and_then(toml::Value::as_str)
        .expect("root Cargo.toml has [workspace.package].version")
        .to_owned();

    let mut patches = BTreeMap::new();
    let mut workspace_crates = BTreeSet::new();
    if let Some(deps) = workspace
        .get_mut("dependencies")
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in deps.iter_mut() {
            if let Some(table) = value.as_table_mut()
                && let Some(rel) = table.get("path").and_then(toml::Value::as_str)
            {
                let abs = join_rel_path(workspace_root, rel);
                workspace_crates.insert(name.clone());
                if name != "goodfetch-workspace-hack"
                    && name != "goodfetch-dev-workspace-hack"
                    && name != "goodfetch-foxhound"
                {
                    patches.insert(name.clone(), rel.to_owned());
                }
                table.insert(
                    "path".to_owned(),
                    toml::Value::String(abs.to_string_lossy().into_owned()),
                );
                if !table.contains_key("version") {
                    let version = if name == "goodfetch-collie" || name == "goodfetch-foxhound" {
                        format!("={workspace_version}")
                    } else {
                        workspace_version.clone()
                    };
                    table.insert("version".to_owned(), toml::Value::String(version));
                }
            }
        }
    }

    if let Some(patch_crates) = root_doc
        .get_mut("patch")
        .and_then(toml::Value::as_table_mut)
        .and_then(|patch| patch.get_mut("crates-io"))
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in patch_crates.iter_mut() {
            if let Some(table) = value.as_table_mut()
                && let Some(rel) = table.get("path").and_then(toml::Value::as_str)
            {
                let abs = join_rel_path(workspace_root, rel);
                patches.insert(name.clone(), rel.to_owned());
                table.insert(
                    "path".to_owned(),
                    toml::Value::String(abs.to_string_lossy().into_owned()),
                );
            }
        }
        for (name, rel) in &patches {
            let abs = join_rel_path(workspace_root, rel);
            let mut entry = toml::Table::new();
            entry.insert(
                "path".to_owned(),
                toml::Value::String(abs.to_string_lossy().into_owned()),
            );
            patch_crates.insert(name.clone(), toml::Value::Table(entry));
        }
    }

    std::fs::write(
        staged_ws.join("Cargo.toml"),
        toml::to_string(&root_doc).unwrap(),
    )
    .unwrap();
    std::fs::copy(
        workspace_root.join("Cargo.lock"),
        staged_ws.join("Cargo.lock"),
    )
    .unwrap();

    let manifest_path = stage_foxhound_crate_sources(workspace_root, &staged_crate);

    StagedPublishableFoxhound {
        manifest_path,
        root_doc: original_root_doc,
        patches,
        workspace_crates,
    }
}

fn stage_foxhound_crate_sources(workspace_root: &Path, staged_crate: &Path) -> PathBuf {
    // Copy `goodfetch-foxhound`'s crate sources (excluding `tests/` and `target/`).
    let src_crate = workspace_root.join("crates/foxhound/goodfetch-foxhound");
    for entry in ["build.rs", "src", "generated", "benches", "examples"] {
        let from = src_crate.join(entry);
        if from.exists() {
            copy_tree(&from, &staged_crate.join(entry));
        }
    }

    // Strip workspace-only `goodfetch-workspace-hack` (as `cargo hakari publish`
    // does) and `dev-dependencies` (as `cargo package` strips unversioned ones).
    let mut crate_doc: toml::Table = toml::from_str(FOXHOUND_MANIFEST).unwrap();
    if let Some(deps) = crate_doc
        .get_mut("dependencies")
        .and_then(toml::Value::as_table_mut)
    {
        deps.remove("goodfetch-workspace-hack");
    }
    crate_doc.remove("dev-dependencies");
    // Drop examples/benches that rely on dev-dependencies when verifying the
    // packaged crate as an external consumer.
    crate_doc.remove("example");
    crate_doc.remove("bench");
    if let Some(pkg) = crate_doc
        .get_mut("package")
        .and_then(toml::Value::as_table_mut)
    {
        pkg.insert("autobenches".to_owned(), toml::Value::Boolean(false));
        pkg.insert("autoexamples".to_owned(), toml::Value::Boolean(false));
        pkg.insert("autotests".to_owned(), toml::Value::Boolean(false));
    }

    let manifest_path = staged_crate.join("Cargo.toml");
    std::fs::write(&manifest_path, toml::to_string(&crate_doc).unwrap()).unwrap();
    manifest_path
}

fn serialize_profiles(root_doc: &toml::Table) -> String {
    serialize_profiles_for_workspace(root_doc, &BTreeSet::new(), &BTreeMap::new())
}

fn parse_cargo_debug_value(raw: &str) -> toml::Value {
    match raw.trim() {
        "0" | "false" | "none" => toml::Value::Boolean(false),
        "1" => toml::Value::Integer(1),
        "2" | "true" => toml::Value::Integer(2),
        other => toml::Value::String(other.to_owned()),
    }
}

/// Serializes `[profile.dev]`, `[profile.test]`, and `[profile.ci-test]` from
/// the root manifest, overriding `opt-level = 0` (and matching `debug`) for
/// every patched workspace `goodfetch-*` crate so they match root-workspace
/// member builds instead of inheriting `[profile.ci-test.package."*"]`
/// (`opt-level = 1`, `debug = false`).
fn serialize_profiles_for_workspace(
    root_doc: &toml::Table,
    patched_workspace_crates: &BTreeSet<String>,
    host_env: &BTreeMap<String, String>,
) -> String {
    let Some(profiles) = root_doc.get("profile").and_then(toml::Value::as_table) else {
        return String::new();
    };
    let mut profile_table = toml::Table::new();
    for name in ["dev", "test", "ci-test"] {
        if let Some(profile) = profiles.get(name) {
            profile_table.insert(name.to_owned(), profile.clone());
        }
    }
    if profile_table.is_empty() {
        return String::new();
    }

    if !patched_workspace_crates.is_empty() {
        if let Some(ci_test) = profile_table
            .get_mut("ci-test")
            .and_then(toml::Value::as_table_mut)
        {
            let effective_ci_debug = host_env
                .get("CARGO_PROFILE_CI_TEST_DEBUG")
                .map(|raw| parse_cargo_debug_value(raw))
                .or_else(|| ci_test.get("debug").cloned())
                .unwrap_or(toml::Value::Boolean(false));
            let pkg_table = ci_test
                .entry("package".to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .expect("profile.ci-test.package is a table");
            for name in patched_workspace_crates {
                let entry = pkg_table
                    .entry(name.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut()
                    .expect("profile.ci-test.package.<crate> is a table");
                entry.insert("opt-level".to_owned(), toml::Value::Integer(0));
                entry.insert("debug".to_owned(), effective_ci_debug.clone());
            }
        }

        if let Some(dev_debug_raw) = host_env.get("CARGO_PROFILE_DEV_DEBUG") {
            let effective_dev_debug = parse_cargo_debug_value(dev_debug_raw);
            if effective_dev_debug != toml::Value::Boolean(false)
                && let Some(dev) = profile_table
                    .get_mut("dev")
                    .and_then(toml::Value::as_table_mut)
            {
                let pkg_table = dev
                    .entry("package".to_owned())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut()
                    .expect("profile.dev.package is a table");
                for name in patched_workspace_crates {
                    let entry = pkg_table
                        .entry(name.clone())
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                        .as_table_mut()
                        .expect("profile.dev.package.<crate> is a table");
                    entry.insert("debug".to_owned(), effective_dev_debug.clone());
                }
            }
        }
    }

    let mut wrapper = toml::Table::new();
    wrapper.insert("profile".to_owned(), toml::Value::Table(profile_table));
    toml::to_string(&wrapper).unwrap()
}

fn package_crate(env: &TestEnv, manifest: &Path, target_dir: &Path) -> PathBuf {
    let packaged = cargo_command(env)
        .arg("package")
        .arg("--manifest-path")
        .arg(manifest)
        .args([
            "--offline",
            "--no-verify",
            "--allow-dirty",
            "--exclude-lockfile",
            "--target-dir",
        ])
        .arg(target_dir)
        .output()
        .expect("cargo package runs");
    assert!(
        packaged.status.success(),
        "cargo package failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&packaged.stdout),
        String::from_utf8_lossy(&packaged.stderr),
    );
    let package_dir = target_dir.join("package");
    let crates: Vec<PathBuf> = std::fs::read_dir(&package_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "crate"))
        .collect();
    assert_eq!(
        crates.len(),
        1,
        "expected one .crate file in {}, got {crates:?}",
        package_dir.display(),
    );
    crates[0].clone()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CrateId {
    name: String,
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnifierDep {
    name: String,
    version_req: String,
    features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnifiedFeaturePlan {
    unifier_deps: Vec<UnifierDep>,
    patched_workspace_crates: BTreeSet<String>,
}

fn parse_cargo_tree_normal_features(stdout: &str) -> BTreeMap<CrateId, BTreeSet<String>> {
    let mut map: BTreeMap<CrateId, BTreeSet<String>> = BTreeMap::new();
    for line in stdout.lines() {
        let Some((left, right)) = line.split_once(" | ") else {
            continue;
        };
        let pkg_spec = left.trim().split(" (").next().unwrap_or("").trim();
        let Some((name, raw_ver)) = pkg_spec.split_once(" v") else {
            continue;
        };
        let crate_id = CrateId {
            name: name.trim().to_owned(),
            version: raw_ver.trim().to_owned(),
        };
        let mut feats_raw = right.trim();
        if let Some(stripped) = feats_raw.strip_suffix(" (*)") {
            feats_raw = stripped.trim();
        } else if feats_raw == "(*)" {
            feats_raw = "";
        }
        let entry = map.entry(crate_id).or_default();
        for feat in feats_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.insert(feat.to_owned());
        }
    }
    map
}

fn exact_version_req_without_build_metadata(version: &str) -> String {
    let base = version.split('+').next().unwrap_or(version).trim();
    format!("={base}")
}

fn compute_unified_feature_plan(
    tools_graph: &BTreeMap<CrateId, BTreeSet<String>>,
    foxhound_graph: &BTreeMap<CrateId, BTreeSet<String>>,
    collie_graph: &BTreeMap<CrateId, BTreeSet<String>>,
    workspace_crates: &BTreeSet<String>,
) -> UnifiedFeaturePlan {
    let mut unifier_deps = Vec::new();
    let mut patched_workspace_crates = BTreeSet::new();

    let mut relevant_ids: BTreeSet<&CrateId> = BTreeSet::new();
    relevant_ids.extend(foxhound_graph.keys());
    relevant_ids.extend(collie_graph.keys());

    for id in relevant_ids {
        if workspace_crates.contains(&id.name) {
            // `goodfetch-workspace-hack` is a real dependency of the patched
            // `goodfetch-*` crates and compiles as a root-workspace member
            // (`opt-level = 0`), so it must receive the same patched-crate
            // profile override; only unified-workspace members (`foxhound`,
            // `collie`) and `goodfetch-dev-workspace-hack` are excluded.
            if id.name != "goodfetch-foxhound"
                && id.name != "goodfetch-collie"
                && id.name != "goodfetch-dev-workspace-hack"
            {
                patched_workspace_crates.insert(id.name.clone());
            }
            continue;
        }
        let Some(target_features) = tools_graph.get(id) else {
            continue;
        };
        if target_features.is_empty() {
            continue;
        }
        // Include any crate whose feature set in `collie` OR `foxhound`
        // differs from `tools_graph` (including foxhound-only crates absent
        // from `collie_graph`, because unifying `collie`'s features can
        // transitively pull them into `staged_collie`'s build).
        let collie_differs = collie_graph.get(id) != Some(target_features);
        let foxhound_differs = foxhound_graph.get(id) != Some(target_features);
        if collie_differs || foxhound_differs {
            unifier_deps.push(UnifierDep {
                name: id.name.clone(),
                version_req: exact_version_req_without_build_metadata(&id.version),
                features: target_features.iter().cloned().collect(),
            });
        }
    }

    UnifiedFeaturePlan {
        unifier_deps,
        patched_workspace_crates,
    }
}

fn query_cargo_tree_normal_features(
    env: &TestEnv,
    workspace_root: &Path,
    target: Option<&str>,
    zig_cache_root: Option<&Path>,
    packages: &[&str],
) -> BTreeMap<CrateId, BTreeSet<String>> {
    let mut cmd = build_cargo(env, workspace_root, target, zig_cache_root);
    cmd.args(["tree", "--offline", "--locked", "--manifest-path"])
        .arg(workspace_root.join("Cargo.toml"))
        .args([
            "-e",
            "normal,no-proc-macro",
            "--prefix",
            "none",
            "-f",
            "{p} | {f}",
        ]);
    if let Some(triple) = target {
        cmd.args(["--target", triple]);
    }
    for pkg in packages {
        cmd.args(["-p", pkg]);
    }
    cmd.args(["--features", "executable"]);
    let output = cmd.output().expect("cargo tree runs offline");
    assert!(
        output.status.success(),
        "cargo tree failed for {packages:?}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    parse_cargo_tree_normal_features(&String::from_utf8_lossy(&output.stdout))
}

/// Computes the target feature-unification plan and patched workspace crate
/// set by comparing `xtask test-tools build`'s default-workspace feature graph
/// (`cargo build --bin ... --features executable`, with no `-p` so Cargo
/// unifies across all default workspace members) against standalone
/// `goodfetch-foxhound` and `goodfetch-collie`.
fn resolve_unified_feature_plan(
    env: &TestEnv,
    workspace_root: &Path,
    target: Option<&str>,
    zig_cache_root: Option<&Path>,
    workspace_crates: &BTreeSet<String>,
) -> UnifiedFeaturePlan {
    let tools_graph =
        query_cargo_tree_normal_features(env, workspace_root, target, zig_cache_root, &[]);
    let foxhound_graph = query_cargo_tree_normal_features(
        env,
        workspace_root,
        target,
        zig_cache_root,
        &["goodfetch-foxhound"],
    );
    let collie_graph = query_cargo_tree_normal_features(
        env,
        workspace_root,
        target,
        zig_cache_root,
        &["goodfetch-collie"],
    );
    compute_unified_feature_plan(
        &tools_graph,
        &foxhound_graph,
        &collie_graph,
        workspace_crates,
    )
}

fn write_feature_unifier_crate(dir: &Path, deps: &[UnifierDep]) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let mut manifest = String::from(
        "[package]\nname = \"goodfetch-package-consumer-unifier\"\nversion = \"0.0.0\"\n\
         edition = \"2024\"\npublish = false\n\n[dependencies]\n",
    );
    for (index, dep) in deps.iter().enumerate() {
        let pkg = serde_json::to_string(&dep.name).unwrap();
        let ver = serde_json::to_string(&dep.version_req).unwrap();
        let feats = serde_json::to_string(&dep.features).unwrap();
        let _ = writeln!(
            manifest,
            "dep_{index:03} = {{ package = {pkg}, version = {ver}, default-features = false, features = {feats} }}"
        );
    }
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "").unwrap();
}

/// Staged build-script filename written alongside `build.rs` inside
/// `staged_collie`:
/// - `build.rs` is copied verbatim so `crates/goodfetch-collie/build.rs`'s
///   `cargo::rerun-if-changed=build.rs` stays Fresh across steps 2 and 3
///   (preventing 2x–3x `goodfetch-collie` / `goodfetch-foxhound` rebuilds).
/// - `package.build = "staged_build.rs"` gives the staged build script a
///   distinct Cargo unit hash from the root workspace's `crates/goodfetch-collie`
///   `build.rs`, so its `OUT_DIR/build_info.json` never clobbers the prebuilt
///   workspace build script's `OUT_DIR`.
const STAGED_COLLIE_BUILD_SCRIPT: &str = "staged_build.rs";

/// Parent-relative directories referenced by `include_str!` / `#[path]` inside
/// workspace crates under `crates/`. Linked alongside `crates/` and `vendor/`
/// so Windows (where Win32 lexically collapses `..` before traversing junctions)
/// resolves every cross-directory include cleanly even on cold compiles.
const ANCILLARY_WORKSPACE_DIRS: [&str; 4] =
    ["compat", "conformance", "test-support", "proving-ground"];

/// Joins a forward-slash relative path from `Cargo.toml` onto `base` using
/// native path components so Windows paths never mix `\` and `/` (which breaks
/// `mklink /J` and verbatim-stripped tool invocations).
fn join_rel_path(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for segment in rel.split('/').filter(|seg| !seg.is_empty()) {
        out.push(segment);
    }
    out
}

/// Creates a directory link at `link` pointing to `target`, returning `true`
/// when `link` resolves as a directory.
///
/// Uses Unix symlinks on Unix; on Windows tries `symlink_dir` first and falls
/// back to an unprivileged NTFS directory junction (`cmd /D /C mklink /J`).
/// Returns `false` if linking is unsupported or refused so the caller can fall
/// back cleanly to absolute checkout paths.
#[cfg(unix)]
fn try_create_dir_link(target: &Path, link: &Path) -> bool {
    if std::os::unix::fs::symlink(target, link).is_err() {
        return false;
    }
    if link.is_dir() {
        return true;
    }
    remove_dir_link(link);
    false
}

#[cfg(windows)]
fn try_create_dir_link(target: &Path, link: &Path) -> bool {
    let target = strip_verbatim_prefix(target.to_path_buf());
    let link = strip_verbatim_prefix(link.to_path_buf());
    if std::fs::symlink_metadata(&link).is_ok() {
        return false;
    }
    if std::os::windows::fs::symlink_dir(&target, &link).is_ok() && link.is_dir() {
        return true;
    }
    // Remove any broken or partial reparse point before falling back to `mklink /J`.
    remove_dir_link(&link);
    let ok = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .is_ok_and(|output| output.status.success());
    if ok && link.is_dir() {
        return true;
    }
    remove_dir_link(&link);
    false
}

#[cfg(not(any(unix, windows)))]
fn try_create_dir_link(_target: &Path, _link: &Path) -> bool {
    false
}

fn remove_dir_link(link: &Path) {
    #[cfg(unix)]
    let _ = std::fs::remove_file(link);
    #[cfg(windows)]
    let _ = std::fs::remove_dir(link);
    #[cfg(not(any(unix, windows)))]
    let _ = link;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnifiedWorkspaceLayout {
    /// Checkout `crates/<member>`, `vendor`, and ancillary parent-relative
    /// fixture dirs are linked into `unified_root` so Cargo sees the exact
    /// same workspace-relative `crates/...` and `vendor/...` paths (and member
    /// profiles) as the root checkout.
    Linked {
        linked_crate_members: Vec<String>,
        excluded_dirs: Vec<String>,
    },
    /// Fallback when directory links cannot be created (e.g. a non-NTFS
    /// Windows volume without Developer Mode): reference checkout crates and
    /// `vendor/` by absolute path and override workspace-crate profiles.
    AbsoluteFallback,
}

impl UnifiedWorkspaceLayout {
    fn staged_collie_rel_dir(&self) -> &'static str {
        match self {
            Self::Linked { .. } => "crates/goodfetch-collie",
            Self::AbsoluteFallback => "goodfetch-collie",
        }
    }

    fn collie_unifier_rel_path(&self) -> &'static str {
        match self {
            Self::Linked { .. } => "../../feature-unifier",
            Self::AbsoluteFallback => "../feature-unifier",
        }
    }
}

fn collect_linkable_workspace_crate_paths(root_doc: &toml::Table) -> Vec<String> {
    let mut paths = BTreeSet::new();
    if let Some(deps) = root_doc
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        for (name, value) in deps {
            if name == "goodfetch-collie" || name == "goodfetch-foxhound" {
                continue;
            }
            if let Some(rel) = value
                .as_table()
                .and_then(|table| table.get("path"))
                .and_then(toml::Value::as_str)
            {
                paths.insert(rel.to_owned());
            }
        }
    }
    paths.into_iter().collect()
}

fn rollback_unified_links(unified_root: &Path, links: &[PathBuf]) {
    for link in links.iter().rev() {
        remove_dir_link(link);
        let mut cursor = link.parent();
        while let Some(parent) = cursor {
            if parent == unified_root || !parent.starts_with(unified_root) {
                break;
            }
            if std::fs::remove_dir(parent).is_err() {
                break;
            }
            cursor = parent.parent();
        }
    }
}

fn link_unified_workspace_trees(
    unified_root: &Path,
    workspace_root: &Path,
    root_doc: &toml::Table,
) -> (UnifiedWorkspaceLayout, Vec<PathBuf>) {
    let crate_rel_paths = collect_linkable_workspace_crate_paths(root_doc);
    let mut created_links: Vec<PathBuf> = Vec::new();
    let mut linked_crate_members = Vec::new();
    let mut excluded_dirs = Vec::new();

    for rel in &crate_rel_paths {
        let target = join_rel_path(workspace_root, rel);
        if !target.is_dir() {
            rollback_unified_links(unified_root, &created_links);
            return (UnifiedWorkspaceLayout::AbsoluteFallback, Vec::new());
        }
        let link = join_rel_path(unified_root, rel);
        if let Some(parent) = link.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            rollback_unified_links(unified_root, &created_links);
            return (UnifiedWorkspaceLayout::AbsoluteFallback, Vec::new());
        }
        if !try_create_dir_link(&target, &link) {
            rollback_unified_links(unified_root, &created_links);
            return (UnifiedWorkspaceLayout::AbsoluteFallback, Vec::new());
        }
        created_links.push(link);
        linked_crate_members.push(rel.clone());
    }

    let vendor_target = workspace_root.join("vendor");
    if vendor_target.is_dir() {
        let vendor_link = unified_root.join("vendor");
        if !try_create_dir_link(&vendor_target, &vendor_link) {
            rollback_unified_links(unified_root, &created_links);
            return (UnifiedWorkspaceLayout::AbsoluteFallback, Vec::new());
        }
        created_links.push(vendor_link);
        excluded_dirs.push("vendor".to_owned());
    }

    for dir in ANCILLARY_WORKSPACE_DIRS {
        let target = workspace_root.join(dir);
        if !target.is_dir() {
            continue;
        }
        let link = unified_root.join(dir);
        if !try_create_dir_link(&target, &link) {
            rollback_unified_links(unified_root, &created_links);
            return (UnifiedWorkspaceLayout::AbsoluteFallback, Vec::new());
        }
        created_links.push(link);
        if matches!(dir, "conformance" | "proving-ground") {
            excluded_dirs.push(dir.to_owned());
        }
    }

    (
        UnifiedWorkspaceLayout::Linked {
            linked_crate_members,
            excluded_dirs,
        },
        created_links,
    )
}

/// Generates a staged `goodfetch-collie` manifest inside the unified workspace
/// whose `lib` and `bin` paths point directly at the checkout's unmodified
/// `crates/goodfetch-collie/` sources (so `include_str!` paths into `docs/`
/// and `test-support/` keep resolving) while copying `build.rs` into the staged
/// directory (so `rerun-if-changed=build.rs` stays Fresh across steps 2 and 3)
/// and attaching the feature unifier crate so `collie`, `consumer`, and
/// unpacked `goodfetch-foxhound` share one unified feature graph.
fn stage_collie_manifest(
    collie_manifest_toml: &str,
    collie_src_dir: &Path,
    unifier_rel_path: &str,
) -> String {
    let mut doc: toml::Table = toml::from_str(collie_manifest_toml).unwrap();
    if let Some(pkg) = doc.get_mut("package").and_then(toml::Value::as_table_mut) {
        pkg.insert(
            "build".to_owned(),
            toml::Value::String(STAGED_COLLIE_BUILD_SCRIPT.to_owned()),
        );
        pkg.remove("readme");
        pkg.insert("autobenches".to_owned(), toml::Value::Boolean(false));
        pkg.insert("autoexamples".to_owned(), toml::Value::Boolean(false));
        pkg.insert("autotests".to_owned(), toml::Value::Boolean(false));
    }

    let mut lib_table = toml::Table::new();
    lib_table.insert(
        "path".to_owned(),
        toml::Value::String(
            join_rel_path(collie_src_dir, "src/lib.rs")
                .to_string_lossy()
                .into_owned(),
        ),
    );
    doc.insert("lib".to_owned(), toml::Value::Table(lib_table));

    if let Some(bins) = doc.get_mut("bin").and_then(toml::Value::as_array_mut) {
        for bin in bins {
            if let Some(table) = bin.as_table_mut()
                && let Some(rel) = table.get("path").and_then(toml::Value::as_str)
            {
                table.insert(
                    "path".to_owned(),
                    toml::Value::String(
                        join_rel_path(collie_src_dir, rel)
                            .to_string_lossy()
                            .into_owned(),
                    ),
                );
            }
        }
    }

    doc.remove("dev-dependencies");
    doc.remove("bench");
    doc.remove("example");
    if let Some(targets) = doc.get_mut("target").and_then(toml::Value::as_table_mut) {
        for (_, target_entry) in targets.iter_mut() {
            if let Some(table) = target_entry.as_table_mut() {
                table.remove("dev-dependencies");
            }
        }
    }

    let deps = doc
        .entry("dependencies".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("goodfetch-collie [dependencies] is a table");
    let mut unifier = toml::Table::new();
    unifier.insert(
        "path".to_owned(),
        toml::Value::String(unifier_rel_path.to_owned()),
    );
    deps.insert(
        "goodfetch-package-consumer-unifier".to_owned(),
        toml::Value::Table(unifier),
    );

    toml::to_string(&doc).unwrap()
}

struct UnifiedWorkspaceInputs<'a> {
    env: &'a TestEnv,
    unified_root: &'a Path,
    unpacked: &'a Path,
    workspace_root: &'a Path,
    prebuilt_target: Option<&'a str>,
    zig_cache_root: Option<&'a Path>,
    root_doc: &'a toml::Table,
    patches: &'a BTreeMap<String, String>,
    patched_workspace_crates: &'a BTreeSet<String>,
    host_env: &'a BTreeMap<String, String>,
    unifier_deps: &'a [UnifierDep],
}

struct UnifiedWorkspace {
    manifest_path: PathBuf,
    staged_collie: PathBuf,
    unified_root: PathBuf,
    created_links: Vec<PathBuf>,
}

impl Drop for UnifiedWorkspace {
    fn drop(&mut self) {
        rollback_unified_links(&self.unified_root, &self.created_links);
        self.created_links.clear();
    }
}

fn render_unified_workspace_manifest(
    root_doc: &toml::Table,
    workspace_root: &Path,
    unpacked_member: &str,
    patches: &BTreeMap<String, String>,
    patched_workspace_crates: &BTreeSet<String>,
    host_env: &BTreeMap<String, String>,
    layout: &UnifiedWorkspaceLayout,
) -> String {
    let staged_collie_rel = layout.staged_collie_rel_dir();
    let mut members = vec![
        toml::Value::String("consumer".to_owned()),
        toml::Value::String("feature-unifier".to_owned()),
        toml::Value::String(staged_collie_rel.to_owned()),
        toml::Value::String(unpacked_member.to_owned()),
    ];
    if let UnifiedWorkspaceLayout::Linked {
        linked_crate_members,
        ..
    } = layout
    {
        for member in linked_crate_members {
            members.push(toml::Value::String(member.clone()));
        }
    }

    // Carry `[workspace.package]`, `[workspace.dependencies]`, and
    // `[workspace.lints]` so `staged_collie` and linked workspace members'
    // `.workspace = true` inheritance matches the root workspace verbatim.
    let mut ws_table = toml::Table::new();
    ws_table.insert("resolver".to_owned(), toml::Value::String("3".to_owned()));
    ws_table.insert("members".to_owned(), toml::Value::Array(members));
    if let UnifiedWorkspaceLayout::Linked { excluded_dirs, .. } = layout
        && !excluded_dirs.is_empty()
    {
        ws_table.insert(
            "exclude".to_owned(),
            toml::Value::Array(
                excluded_dirs
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
    }

    if let Some(root_ws) = root_doc.get("workspace").and_then(toml::Value::as_table) {
        for key in ["package", "lints"] {
            if let Some(val) = root_ws.get(key) {
                ws_table.insert(key.to_owned(), val.clone());
            }
        }
        if let Some(deps) = root_ws.get("dependencies").and_then(toml::Value::as_table) {
            let mut rewritten = deps.clone();
            for (name, value) in &mut rewritten {
                if let Some(table) = value.as_table_mut()
                    && let Some(rel) = table.get("path").and_then(toml::Value::as_str)
                {
                    let resolved = if name == "goodfetch-collie" {
                        staged_collie_rel.to_owned()
                    } else if name == "goodfetch-foxhound" {
                        unpacked_member.to_owned()
                    } else {
                        match layout {
                            UnifiedWorkspaceLayout::Linked { .. } => rel.to_owned(),
                            UnifiedWorkspaceLayout::AbsoluteFallback => {
                                join_rel_path(workspace_root, rel)
                                    .to_string_lossy()
                                    .into_owned()
                            }
                        }
                    };
                    table.insert("path".to_owned(), toml::Value::String(resolved));
                }
            }
            ws_table.insert("dependencies".to_owned(), toml::Value::Table(rewritten));
        }
    }

    let mut root_wrapper = toml::Table::new();
    root_wrapper.insert("workspace".to_owned(), toml::Value::Table(ws_table));
    let mut manifest_text = toml::to_string(&root_wrapper).unwrap();
    manifest_text.push('\n');
    let profiles = match layout {
        UnifiedWorkspaceLayout::Linked { .. } => {
            serialize_profiles_for_workspace(root_doc, &BTreeSet::new(), host_env)
        }
        UnifiedWorkspaceLayout::AbsoluteFallback => {
            serialize_profiles_for_workspace(root_doc, patched_workspace_crates, host_env)
        }
    };
    manifest_text.push_str(&profiles);
    manifest_text.push_str("\n[patch.crates-io]\n");

    let mut unified_patches = BTreeMap::new();
    for (name, rel) in patches {
        let resolved = match layout {
            UnifiedWorkspaceLayout::Linked { .. } => rel.clone(),
            UnifiedWorkspaceLayout::AbsoluteFallback => join_rel_path(workspace_root, rel)
                .to_string_lossy()
                .into_owned(),
        };
        unified_patches.insert(name.clone(), resolved);
    }
    unified_patches.insert("goodfetch-collie".to_owned(), staged_collie_rel.to_owned());
    append_patch_entries(&mut manifest_text, &unified_patches);
    manifest_text
}

fn write_unified_workspace(inputs: &UnifiedWorkspaceInputs<'_>) -> UnifiedWorkspace {
    let consumer_dir = inputs.unified_root.join("consumer");
    let unifier_dir = inputs.unified_root.join("feature-unifier");

    write_feature_unifier_crate(&unifier_dir, inputs.unifier_deps);

    let unpacked_stem = inputs
        .unpacked
        .file_name()
        .expect("unpacked crate has folder name")
        .to_string_lossy();
    let unpacked_member = format!("unpacked/{unpacked_stem}");

    std::fs::create_dir_all(consumer_dir.join("src")).unwrap();
    let consumer_dep_path = serde_json::to_string(&format!("../{unpacked_member}")).unwrap();
    std::fs::write(
        consumer_dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"goodfetch-foxhound-consumer\"\nversion = \"0.0.0\"\n\
             edition = \"2024\"\npublish = false\n\n\
             [dependencies]\ngoodfetch-foxhound = {{ path = {consumer_dep_path}, features = [\"executable\"] }}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        consumer_dir.join("src/main.rs"),
        "fn main() {\n\
         \x20   let _crawl = goodfetch_foxhound::Crawl::new();\n\
         \x20   let _options = goodfetch_foxhound::ConnectOptions::default();\n\
         \x20   println!(\"goodfetch-foxhound-consumer ok\");\n\
         }\n",
    )
    .unwrap();

    let (layout, created_links) =
        link_unified_workspace_trees(inputs.unified_root, inputs.workspace_root, inputs.root_doc);

    let staged_collie = join_rel_path(inputs.unified_root, layout.staged_collie_rel_dir());
    let manifest_path = inputs.unified_root.join("Cargo.toml");
    // Construct the RAII guard immediately so every checkout symlink/junction
    // is unlinked even if staging or `cargo metadata` panics below (before
    // `TestEnv::drop` keeps the test folder on failure).
    let unified = UnifiedWorkspace {
        manifest_path,
        staged_collie,
        unified_root: inputs.unified_root.to_path_buf(),
        created_links,
    };

    std::fs::create_dir_all(&unified.staged_collie).unwrap();
    let collie_src_dir = join_rel_path(inputs.workspace_root, "crates/goodfetch-collie");
    let collie_build_rs = collie_src_dir.join("build.rs");
    std::fs::copy(&collie_build_rs, unified.staged_collie.join("build.rs")).unwrap();
    std::fs::copy(
        &collie_build_rs,
        unified.staged_collie.join(STAGED_COLLIE_BUILD_SCRIPT),
    )
    .unwrap();
    let collie_manifest_raw = std::fs::read_to_string(collie_src_dir.join("Cargo.toml")).unwrap();
    let staged_collie_manifest = stage_collie_manifest(
        &collie_manifest_raw,
        &collie_src_dir,
        layout.collie_unifier_rel_path(),
    );
    std::fs::write(
        unified.staged_collie.join("Cargo.toml"),
        staged_collie_manifest,
    )
    .unwrap();

    let manifest_text = render_unified_workspace_manifest(
        inputs.root_doc,
        inputs.workspace_root,
        &unpacked_member,
        inputs.patches,
        inputs.patched_workspace_crates,
        inputs.host_env,
        &layout,
    );

    std::fs::write(&unified.manifest_path, manifest_text).unwrap();
    std::fs::copy(
        inputs.workspace_root.join("Cargo.lock"),
        inputs.unified_root.join("Cargo.lock"),
    )
    .unwrap();

    // Reconcile the copied workspace `Cargo.lock` once for the unified
    // workspace (adding `consumer`, `feature-unifier`, and the unpacked
    // `goodfetch-foxhound` package while preserving every locked crates.io
    // version) so all three `--offline --locked` commands share one lockfile.
    let metadata = build_cargo(
        inputs.env,
        inputs.workspace_root,
        inputs.prebuilt_target,
        inputs.zig_cache_root,
    )
    .args([
        "metadata",
        "--offline",
        "--format-version",
        "1",
        "--manifest-path",
    ])
    .arg(&unified.manifest_path)
    .output()
    .expect("cargo metadata reconciles unified Cargo.lock");
    assert!(
        metadata.status.success(),
        "cargo metadata failed for unified workspace:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&metadata.stdout),
        String::from_utf8_lossy(&metadata.stderr),
    );

    unified
}

fn append_patch_entries(text: &mut String, patches: &BTreeMap<String, String>) {
    for (name, target) in patches {
        let escaped = serde_json::to_string(target).unwrap();
        let _ = writeln!(text, "{name} = {{ path = {escaped} }}");
    }
}

/// Strips Windows' `\\?\` / `\\?\UNC\` verbatim path prefix so tools such as
/// `CMake` (`btls-sys`) and `MSBuild` (`CMD.EXE`) do not reject canonicalized
/// workspace paths.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

fn should_forward_build_env(key: &str) -> bool {
    matches!(
        key,
        "CARGO"
            | "GOODFETCH_REAL_CARGO"
            | "CARGO_TARGET_DIR"
            | "CARGO_INCREMENTAL"
            | "RUSTC_WRAPPER"
            | "GOODFETCH_SCCACHE"
            | "CARGO_BUILD_JOBS"
            | "CMAKE_C_COMPILER_LAUNCHER"
            | "CMAKE_CXX_COMPILER_LAUNCHER"
            | "XDG_RUNTIME_DIR"
            | "CARGO_ZIGBUILD_ZIG_PATH"
            | "GOODFETCH_MUSL_LINK_TARGET"
            | "VCINSTALLDIR"
            | "VCToolsInstallDir"
            | "RUSTFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "MACOSX_DEPLOYMENT_TARGET"
            | "SDKROOT"
            | "DEVELOPER_DIR"
    ) || key.starts_with("CARGO_PROFILE_CI_TEST_")
        || key.starts_with("CARGO_PROFILE_TEST_")
        || key.starts_with("CARGO_PROFILE_DEV_")
        || key.starts_with("SCCACHE_")
        || key.starts_with("CC_")
        || key.starts_with("CXX_")
        || key.starts_with("AR_")
        || key.starts_with("CFLAGS")
        || key.starts_with("CXXFLAGS")
        || key.starts_with("CMAKE_GENERATOR")
        || key.starts_with("CMAKE_TOOLCHAIN_FILE")
        || (key.starts_with("CARGO_TARGET_")
            && (key.ends_with("_RUSTFLAGS") || key.ends_with("_LINKER")))
}

fn cc_wrapper_includes_fpic(cc_value: Option<&str>) -> bool {
    let Some(path) = cc_value.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    std::fs::read(path).is_ok_and(|bytes| {
        bytes.starts_with(b"#!") && String::from_utf8_lossy(&bytes).contains("-fPIC")
    })
}

fn append_fpic_flag(existing: Option<&str>) -> String {
    match existing.map(str::trim).filter(|value| !value.is_empty()) {
        Some(current)
            if current
                .split_whitespace()
                .any(|flag| flag == "-fPIC" || flag == "-fpic") =>
        {
            current.to_owned()
        }
        Some(current) => format!("{current} -fPIC"),
        None => "-fPIC".to_owned(),
    }
}

/// Space-free temporary cache directories for `zig` and `cargo-zigbuild`
/// (`ZIG_GLOBAL_CACHE_DIR`, `ZIG_LOCAL_CACHE_DIR`, `CARGO_ZIGBUILD_CACHE_DIR`).
///
/// `TestEnv` intentionally puts spaces and non-ASCII characters in `HOME` and
/// `XDG_CACHE_HOME`. On `linux-*-musl`, `ci/musl/link-cc` captures Zig's
/// unquoted `ZIG_VERBOSE_LINK=1` `ld.lld` command line and splits it on
/// whitespace, so any space in Zig's cache path breaks linking (`libc.a`,
/// `rcrt1.o`, etc.). Using a dedicated space-free temp directory cleaned up on
/// drop avoids whitespace splitting while preserving `TestEnv` isolation from
/// the host user's caches.
struct SpaceFreeZigCache {
    root: tempfile::TempDir,
}

impl SpaceFreeZigCache {
    fn new() -> Self {
        let mut candidates = vec![std::env::temp_dir()];
        #[cfg(unix)]
        candidates.push(PathBuf::from("/tmp"));
        candidates.push(PathBuf::from(env!("CARGO_TARGET_TMPDIR")));
        Self::in_candidates(&candidates)
    }

    fn in_candidates(candidates: &[PathBuf]) -> Self {
        let parent = space_free_temp_parent(candidates);
        let root = tempfile::Builder::new()
            .prefix("gf-zig-cache-")
            .tempdir_in(&parent)
            .unwrap_or_else(|err| {
                panic!("create space-free zig cache in {}: {err}", parent.display())
            });
        let create_subdir = |subdir: &str| {
            let dir = root.path().join(subdir);
            std::fs::create_dir_all(&dir)
                .unwrap_or_else(|err| panic!("create zig cache dir {}: {err}", dir.display()));
        };
        create_subdir("global");
        create_subdir("local");
        create_subdir("zigbuild");
        Self { root }
    }

    fn root_path(&self) -> &Path {
        self.root.path()
    }
}

fn space_free_temp_parent(candidates: &[PathBuf]) -> PathBuf {
    for candidate in candidates {
        if !candidate.as_os_str().is_empty()
            && !candidate.to_string_lossy().chars().any(char::is_whitespace)
            && candidate.is_dir()
        {
            return candidate.clone();
        }
    }
    std::env::temp_dir()
}

fn uses_zig_musl_toolchain(
    host_env: &BTreeMap<String, String>,
    prebuilt_target: Option<&str>,
) -> bool {
    prebuilt_target.is_some_and(|target| target.ends_with("-linux-musl"))
        || host_env
            .get("GOODFETCH_MUSL_LINK_TARGET")
            .is_some_and(|target| !target.trim().is_empty())
        || host_env
            .get("CARGO_ZIGBUILD_ZIG_PATH")
            .is_some_and(|path| !path.trim().is_empty())
}

fn compute_build_cargo_env(
    host_env: &BTreeMap<String, String>,
    workspace_root: &Path,
    prebuilt_target: Option<&str>,
    zig_cache_root: Option<&Path>,
) -> BTreeMap<String, OsString> {
    let mut out = BTreeMap::new();
    for (key, value) in host_env {
        if should_forward_build_env(key) {
            out.insert(key.clone(), OsString::from(value));
        }
    }
    let is_prebuilt_ci_test = prebuilt_target.is_some();
    if !is_prebuilt_ci_test {
        // Keep incremental compilation off even on volume-backed slots:
        // `shared_target` starts cold on a fresh worktree, and `-C incremental`
        // bypasses `sccache` for path/workspace crates even under
        // `SCCACHE_ALLOW_INCREMENTAL=1`.
        out.insert("CARGO_INCREMENTAL".to_owned(), OsString::from("0"));
        // Preserve host `CARGO_PROFILE_DEV_DEBUG` (e.g. `line-tables-only` on the
        // gate and slot hosts) so workspace crates hit `sccache`; fall back to
        // `0` and `split-debuginfo=off` when unset so debug binaries stay small
        // and link quickly without generating dSYM/split-debuginfo bundles.
        // In prebuilt `ci-test` mode we NEVER inject these defaults when unset
        // because they invalidate the cell's `dev` build-script / proc-macro
        // fingerprints and force cold rebuilds of `btls-sys` / `libduckdb-sys`.
        if !host_env.contains_key("CARGO_PROFILE_DEV_DEBUG") {
            out.insert("CARGO_PROFILE_DEV_DEBUG".to_owned(), OsString::from("0"));
        }
        if !host_env.contains_key("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO") {
            out.insert(
                "CARGO_PROFILE_DEV_SPLIT_DEBUGINFO".to_owned(),
                OsString::from("off"),
            );
        }
    }
    if let Some(target) = prebuilt_target
        && target.ends_with("-linux-musl")
    {
        let target_snake = target.replace('-', "_");
        let cc_key = format!("CC_{target_snake}");
        if !cc_wrapper_includes_fpic(host_env.get(&cc_key).map(String::as_str)) {
            let cflags_key = format!("CFLAGS_{target_snake}");
            let existing = host_env.get(&cflags_key).map(String::as_str);
            out.insert(cflags_key, OsString::from(append_fpic_flag(existing)));
        }
        let cxx_key = format!("CXX_{target_snake}");
        if !cc_wrapper_includes_fpic(host_env.get(&cxx_key).map(String::as_str)) {
            let cxxflags_key = format!("CXXFLAGS_{target_snake}");
            let existing = host_env.get(&cxxflags_key).map(String::as_str);
            out.insert(cxxflags_key, OsString::from(append_fpic_flag(existing)));
        }
    }
    if uses_zig_musl_toolchain(host_env, prebuilt_target)
        && let Some(cache_root) = zig_cache_root
    {
        out.insert(
            "ZIG_GLOBAL_CACHE_DIR".to_owned(),
            cache_root.join("global").into_os_string(),
        );
        out.insert(
            "ZIG_LOCAL_CACHE_DIR".to_owned(),
            cache_root.join("local").into_os_string(),
        );
        out.insert(
            "CARGO_ZIGBUILD_CACHE_DIR".to_owned(),
            cache_root.join("zigbuild").into_os_string(),
        );
    }
    let launcher = workspace_root.join("ci/compiler-launcher.sh");
    if launcher.is_file() {
        if !host_env.contains_key("CMAKE_C_COMPILER_LAUNCHER") {
            out.insert(
                "CMAKE_C_COMPILER_LAUNCHER".to_owned(),
                launcher.clone().into_os_string(),
            );
        }
        if !host_env.contains_key("CMAKE_CXX_COMPILER_LAUNCHER") {
            out.insert(
                "CMAKE_CXX_COMPILER_LAUNCHER".to_owned(),
                launcher.into_os_string(),
            );
        }
    }
    out
}

/// Starts `cargo_command` with the running host's compiler-cache, debug-level,
/// and linker settings so building `goodfetch-foxhound` and `goodfetch-collie`
/// outside the checkout reuses the host's `sccache` and linker instead of
/// compiling DuckDB and BoringSSL cold.
fn build_cargo(
    env: &TestEnv,
    workspace_root: &Path,
    prebuilt_target: Option<&str>,
    zig_cache_root: Option<&Path>,
) -> std::process::Command {
    let mut cmd = cargo_command(env);
    for name in CARGO_RUN_VARIABLES {
        cmd.env_remove(name);
    }
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    for (key, value) in
        compute_build_cargo_env(&host_env, workspace_root, prebuilt_target, zig_cache_root)
    {
        cmd.env(key, value);
    }
    // `cargo_command` rewrites `HOME` into the test's temp folder and strips
    // XDG directories, hiding the host's `sccache` config (`basedirs`) and
    // disk cache unless we pass `SCCACHE_CONF` and `SCCACHE_DIR` explicitly.
    forward_sccache_host_paths(&mut cmd);
    cmd
}

fn forward_sccache_host_paths(cmd: &mut std::process::Command) {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    if std::env::var_os("SCCACHE_CONF").is_none() {
        let config_candidates = sccache_config_candidates(home.as_deref());
        if let Some(config) = config_candidates.into_iter().find(|path| path.is_file()) {
            cmd.env("SCCACHE_CONF", config);
        }
    }
    if std::env::var_os("SCCACHE_DIR").is_none()
        && let Some(cache_dir) = default_sccache_dir(home.as_deref())
        && cache_dir.is_dir()
    {
        cmd.env("SCCACHE_DIR", cache_dir);
    }
}

fn sccache_config_candidates(home: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(xdg).join("sccache/config"));
    }
    if let Some(home) = home {
        let home = Path::new(home);
        if cfg!(target_os = "macos") {
            candidates.push(home.join("Library/Application Support/Mozilla.sccache/config"));
        }
        candidates.push(home.join(".config/sccache/config"));
    }
    candidates
}

fn default_sccache_dir(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("sccache"));
    }
    let home = Path::new(home?);
    if cfg!(target_os = "macos") {
        Some(home.join("Library/Caches/Mozilla.sccache"))
    } else {
        Some(home.join(".cache/sccache"))
    }
}

fn copy_tree(from: &Path, to: &Path) {
    if from.is_file() {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::copy(from, to).unwrap();
        return;
    }
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        let dst = to.join(entry.file_name());
        copy_tree(&src, &dst);
    }
}

/// Unpacks a `.crate` gzip-compressed tar archive into `into`, returning the
/// extracted `<name>-<version>` directory.
fn unpack_crate(crate_file: &Path, into: &Path) -> PathBuf {
    std::fs::create_dir_all(into).unwrap();
    let file = File::open(crate_file).unwrap();
    let mut decoder = GzDecoder::new(file);
    let mut tar_bytes = Vec::new();
    decoder.read_to_end(&mut tar_bytes).unwrap();

    let mut offset = 0usize;
    let mut pax_path: Option<String> = None;
    let mut gnu_long_name: Option<String> = None;

    while offset + 512 <= tar_bytes.len() {
        let header = &tar_bytes[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&byte| byte == 0) {
            break;
        }
        let typeflag = header[156];
        let size = parse_octal(&header[124..136]);
        let data_end = offset + size;
        let data = &tar_bytes[offset..data_end];
        let padded = size.div_ceil(512) * 512;
        offset += padded;

        match typeflag {
            b'x' => {
                pax_path = parse_pax_path(data);
            }
            b'L' => {
                let raw = String::from_utf8_lossy(data);
                gnu_long_name = Some(raw.trim_end_matches('\0').to_owned());
            }
            b'g' => {}
            b'5' => {
                let rel = entry_path(header, pax_path.take(), gnu_long_name.take());
                std::fs::create_dir_all(into.join(rel)).unwrap();
            }
            b'0' | 0 => {
                let rel = entry_path(header, pax_path.take(), gnu_long_name.take());
                let dest = into.join(rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(dest, data).unwrap();
            }
            _ => {
                pax_path = None;
                gnu_long_name = None;
            }
        }
    }

    let stem = crate_file
        .file_stem()
        .expect("crate file has stem")
        .to_os_string();
    into.join(stem)
}

fn parse_octal(field: &[u8]) -> usize {
    let text = String::from_utf8_lossy(field);
    let trimmed = text.trim_matches(|ch: char| ch == '\0' || ch == ' ');
    if trimmed.is_empty() {
        0
    } else {
        usize::from_str_radix(trimmed, 8).expect("valid tar octal size")
    }
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data).ok()?;
    for line in text.lines() {
        if let Some((_, rest)) = line.split_once(' ')
            && let Some(path) = rest.strip_prefix("path=")
        {
            return Some(path.to_owned());
        }
    }
    None
}

fn entry_path(header: &[u8], pax: Option<String>, gnu: Option<String>) -> String {
    if let Some(path) = pax.or(gnu) {
        return path;
    }
    let name = cstr(&header[0..100]);
    let prefix = cstr(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn cstr(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

#[test]
fn prebuilt_artifacts_guard_restores_foxhound_binary_and_removes_stray_consumer_on_drop() {
    let env = TestEnv::new();
    let ci_test_dir = env.folder().join("ci-test");
    std::fs::create_dir_all(&ci_test_dir).unwrap();
    let collie_bin = ci_test_dir.join(format!("goodfetch-collie{}", std::env::consts::EXE_SUFFIX));
    let foxhound_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_dsym = ci_test_dir.join("goodfetch-foxhound-consumer.dSYM");
    std::fs::write(&collie_bin, b"real-git-commit-sha-collie").unwrap();
    std::fs::write(&foxhound_bin, b"real-git-commit-sha-binary").unwrap();

    {
        let _guard =
            PrebuiltArtifactsGuard::for_dir(ci_test_dir.clone(), env.folder().join("backup"));
        std::fs::write(&collie_bin, b"clobbered-staged-collie").unwrap();
        std::fs::write(&foxhound_bin, b"clobbered-unpacked-binary").unwrap();
        std::fs::write(&consumer_bin, b"stray-consumer").unwrap();
        std::fs::create_dir_all(&consumer_dsym).unwrap();
    }

    assert_eq!(
        std::fs::read(&collie_bin).unwrap(),
        b"real-git-commit-sha-collie",
        "PrebuiltArtifactsGuard must restore the original prebuilt collie executable on drop"
    );
    assert_eq!(
        std::fs::read(&foxhound_bin).unwrap(),
        b"real-git-commit-sha-binary",
        "PrebuiltArtifactsGuard must restore the original prebuilt executable on drop"
    );
    assert!(
        !consumer_bin.exists(),
        "PrebuiltArtifactsGuard must remove stray goodfetch-foxhound-consumer binary on drop"
    );
    assert!(
        !consumer_dsym.exists(),
        "PrebuiltArtifactsGuard must remove stray goodfetch-foxhound-consumer.dSYM on drop"
    );
}

#[test]
fn prebuilt_artifacts_guard_restores_binaries_and_removes_stray_consumer_on_panic() {
    let env = TestEnv::new();
    let ci_test_dir = env.folder().join("ci-test");
    std::fs::create_dir_all(&ci_test_dir).unwrap();
    let collie_bin = ci_test_dir.join(format!("goodfetch-collie{}", std::env::consts::EXE_SUFFIX));
    let foxhound_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_dsym = ci_test_dir.join("goodfetch-foxhound-consumer.dSYM");
    std::fs::write(&collie_bin, b"real-git-commit-sha-collie").unwrap();
    std::fs::write(&foxhound_bin, b"real-git-commit-sha-binary").unwrap();
    let backup_dir = env.folder().join("backup");

    let outcome = std::panic::catch_unwind(|| {
        let _guard = PrebuiltArtifactsGuard::for_dir(ci_test_dir.clone(), backup_dir.clone());
        std::fs::write(&collie_bin, b"clobbered-staged-collie").unwrap();
        std::fs::write(&foxhound_bin, b"clobbered-unpacked-binary").unwrap();
        std::fs::write(&consumer_bin, b"stray-consumer").unwrap();
        std::fs::create_dir_all(&consumer_dsym).unwrap();
        panic!("simulated cargo install failure");
    });

    let payload = outcome.expect_err("closure must unwind via panic");
    assert_eq!(
        payload.downcast_ref::<&str>().copied(),
        Some("simulated cargo install failure")
    );
    assert_eq!(
        std::fs::read(&collie_bin).unwrap(),
        b"real-git-commit-sha-collie",
        "PrebuiltArtifactsGuard must restore the original prebuilt collie executable on panic"
    );
    assert_eq!(
        std::fs::read(&foxhound_bin).unwrap(),
        b"real-git-commit-sha-binary",
        "PrebuiltArtifactsGuard must restore the original prebuilt foxhound executable on panic"
    );
    assert!(
        !consumer_bin.exists(),
        "PrebuiltArtifactsGuard must remove stray goodfetch-foxhound-consumer binary on panic"
    );
    assert!(
        !consumer_dsym.exists(),
        "PrebuiltArtifactsGuard must remove stray goodfetch-foxhound-consumer.dSYM on panic"
    );
}

#[test]
fn serialize_profiles_sets_opt_level_zero_only_for_patched_workspace_crates_and_tracks_debug_env() {
    let root_text = std::fs::read_to_string(Path::new(WORKSPACE_ROOT).join("Cargo.toml")).unwrap();
    let root_doc: toml::Table = toml::from_str(&root_text).unwrap();
    let patched = BTreeSet::from(["goodfetch-engine".to_owned(), "goodfetch-page".to_owned()]);

    // CI Release suite sets CARGO_PROFILE_CI_TEST_DEBUG=0: patched workspace
    // crates get opt-level = 0 and debug = false while vendor/third-party keep
    // package."*" (opt-level = 1) and explicit opt-level = 3 overrides.
    let ci_env = BTreeMap::from([("CARGO_PROFILE_CI_TEST_DEBUG".to_owned(), "0".to_owned())]);
    let ci_toml = serialize_profiles_for_workspace(&root_doc, &patched, &ci_env);
    let ci_parsed: toml::Table = toml::from_str(&ci_toml).unwrap();
    let ci_pkg = ci_parsed["profile"]["ci-test"]["package"]
        .as_table()
        .unwrap();
    assert_eq!(ci_pkg["*"]["opt-level"].as_integer(), Some(1));
    assert_eq!(
        ci_pkg["goodfetch-engine"]["opt-level"].as_integer(),
        Some(0)
    );
    assert_eq!(ci_pkg["goodfetch-engine"]["debug"].as_bool(), Some(false));
    assert_eq!(ci_pkg["goodfetch-page"]["opt-level"].as_integer(), Some(0));
    assert!(!ci_pkg.contains_key("reqwest"));
    assert!(!ci_pkg.contains_key("libduckdb-sys"));

    // Without CARGO_PROFILE_CI_TEST_DEBUG, patched workspace crates inherit
    // [profile.ci-test].debug ("line-tables-only"), and local dev hosts with
    // CARGO_PROFILE_DEV_DEBUG=line-tables-only mirror it onto dev.package.<crate>.
    let local_env = BTreeMap::from([(
        "CARGO_PROFILE_DEV_DEBUG".to_owned(),
        "line-tables-only".to_owned(),
    )]);
    let local_toml = serialize_profiles_for_workspace(&root_doc, &patched, &local_env);
    let local_parsed: toml::Table = toml::from_str(&local_toml).unwrap();
    assert_eq!(
        local_parsed["profile"]["ci-test"]["package"]["goodfetch-engine"]["debug"].as_str(),
        Some("line-tables-only")
    );
    assert_eq!(
        local_parsed["profile"]["dev"]["package"]["goodfetch-engine"]["debug"].as_str(),
        Some("line-tables-only")
    );
    assert_eq!(
        local_parsed["profile"]["dev"]["package"]["*"]["debug"].as_bool(),
        Some(false)
    );
}

#[test]
fn parse_cargo_tree_and_compute_unified_features_strips_build_metadata_and_dedups_versions() {
    let tools_stdout = "\
goodfetch-foxhound v0.0.0 (/ws/crates/foxhound/goodfetch-foxhound) | executable\n\
goodfetch-collie v0.0.0 (/ws/crates/goodfetch-collie) | executable\n\
goodfetch-engine v0.0.0 (/ws/crates/goodfetch-engine) | \n\
goodfetch-workspace-hack v0.0.0 (/ws/crates/goodfetch-workspace-hack) | \n\
goodfetch-dev-workspace-hack v0.0.0 (/ws/crates/goodfetch-dev-workspace-hack) | \n\
aes-gcm v0.11.1 | aes,zeroize\n\
libc v0.2.191 | default,extra_traits,std (*)\n\
zstd-sys v2.1.2+zstd.1.5.7 | legacy,std,zdict_builder\n\
bytes v1.12.1 | default,serde,std\n\
only-in-proving-ground v0.1.0 | full\n";
    let foxhound_stdout = "\
goodfetch-foxhound v0.0.0 (/ws/crates/foxhound/goodfetch-foxhound) | executable\n\
goodfetch-collie v0.0.0 (/ws/crates/goodfetch-collie) | executable\n\
goodfetch-engine v0.0.0 (/ws/crates/goodfetch-engine) | \n\
goodfetch-workspace-hack v0.0.0 (/ws/crates/goodfetch-workspace-hack) | \n\
aes-gcm v0.11.1 | aes,zeroize\n\
libc v0.2.191 | default,extra_traits,std\n\
zstd-sys v2.1.2+zstd.1.5.7 | legacy,std,zdict_builder\n\
bytes v1.12.1 | default,std\n";
    let collie_stdout = "\
goodfetch-collie v0.0.0 (/ws/crates/goodfetch-collie) | executable\n\
goodfetch-engine v0.0.0 (/ws/crates/goodfetch-engine) | \n\
libc v0.2.191 | default,std (*)\n\
zstd-sys v2.1.2+zstd.1.5.7 | std\n\
bytes v1.12.1 | default,std\n";

    let tools = parse_cargo_tree_normal_features(tools_stdout);
    let foxhound = parse_cargo_tree_normal_features(foxhound_stdout);
    let collie = parse_cargo_tree_normal_features(collie_stdout);
    let workspace_crates = BTreeSet::from([
        "goodfetch-foxhound".to_owned(),
        "goodfetch-collie".to_owned(),
        "goodfetch-engine".to_owned(),
        "goodfetch-workspace-hack".to_owned(),
        "goodfetch-dev-workspace-hack".to_owned(),
    ]);

    let plan = compute_unified_feature_plan(&tools, &foxhound, &collie, &workspace_crates);
    assert_eq!(
        plan.patched_workspace_crates,
        BTreeSet::from([
            "goodfetch-engine".to_owned(),
            "goodfetch-workspace-hack".to_owned(),
        ]),
        "patched_workspace_crates must include goodfetch-workspace-hack and exclude unified members and dev-workspace-hack"
    );
    assert_eq!(
        plan.unifier_deps,
        vec![
            UnifierDep {
                name: "aes-gcm".to_owned(),
                version_req: "=0.11.1".to_owned(),
                features: vec!["aes".to_owned(), "zeroize".to_owned()],
            },
            UnifierDep {
                name: "bytes".to_owned(),
                version_req: "=1.12.1".to_owned(),
                features: vec!["default".to_owned(), "serde".to_owned(), "std".to_owned()],
            },
            UnifierDep {
                name: "libc".to_owned(),
                version_req: "=0.2.191".to_owned(),
                features: vec![
                    "default".to_owned(),
                    "extra_traits".to_owned(),
                    "std".to_owned(),
                ],
            },
            UnifierDep {
                name: "zstd-sys".to_owned(),
                version_req: "=2.1.2".to_owned(),
                features: vec![
                    "legacy".to_owned(),
                    "std".to_owned(),
                    "zdict_builder".to_owned(),
                ],
            },
        ],
    );
}

#[test]
fn stage_collie_manifest_rewrites_entry_paths_strips_dev_deps_and_adds_feature_unifier() {
    let collie_dir = Path::new(WORKSPACE_ROOT)
        .join("crates/goodfetch-collie")
        .canonicalize()
        .unwrap();
    let collie_dir = strip_verbatim_prefix(collie_dir);
    let raw = std::fs::read_to_string(collie_dir.join("Cargo.toml")).unwrap();
    let staged = stage_collie_manifest(&raw, &collie_dir, "../../feature-unifier");
    let parsed: toml::Table = toml::from_str(&staged).unwrap();

    assert_eq!(
        parsed["package"]["build"].as_str(),
        Some(STAGED_COLLIE_BUILD_SCRIPT)
    );
    assert_eq!(
        parsed["lib"]["path"].as_str(),
        Some(
            join_rel_path(&collie_dir, "src/lib.rs")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        parsed["bin"][0]["path"].as_str(),
        Some(
            join_rel_path(&collie_dir, "src/main.rs")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        parsed["dependencies"]["goodfetch-package-consumer-unifier"]["path"].as_str(),
        Some("../../feature-unifier")
    );
    assert!(!parsed.contains_key("dev-dependencies"));
    assert!(!parsed.contains_key("bench"));
    assert!(!parsed.contains_key("example"));
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for (cfg, entry) in targets {
            assert!(
                entry
                    .as_table()
                    .is_none_or(|table| !table.contains_key("dev-dependencies")),
                "target {cfg} still had dev-dependencies in staged collie manifest"
            );
        }
    }
}

#[test]
fn dir_link_resolves_target_and_teardown_preserves_target_contents() {
    let env = TestEnv::new();
    let target = env.folder().join("real-target");
    std::fs::create_dir_all(&target).unwrap();
    let sentinel = target.join("sentinel.txt");
    std::fs::write(&sentinel, "do-not-delete").unwrap();

    let container = env.folder().join("unified container");
    let link = join_rel_path(&container, "crates/foxhound/goodfetch-crawl");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();

    assert!(
        try_create_dir_link(&target, &link),
        "directory link creation should succeed on host OS"
    );
    assert_eq!(
        std::fs::read_to_string(link.join("sentinel.txt")).unwrap(),
        "do-not-delete"
    );

    // Removing the container tree (as TestEnv::Drop does) must remove only the
    // link and leave the target directory and its sentinel intact.
    std::fs::remove_dir_all(&container).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "do-not-delete",
        "teardown of unified container must never follow links into workspace"
    );
}

#[test]
fn try_create_dir_link_removes_broken_link_when_target_is_not_a_directory() {
    let env = TestEnv::new();
    let missing_target = env.folder().join("missing-target");
    let link = env.folder().join("broken-link");

    let created = try_create_dir_link(&missing_target, &link);

    assert!(
        !created,
        "link to nonexistent target must not report success"
    );
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "broken link must be removed before try_create_dir_link returns false"
    );
}

#[test]
fn unified_workspace_drop_unlinks_created_links_on_panic_while_preserving_targets_and_diagnostics()
{
    let env = TestEnv::new();
    let checkout = env.folder().join("checkout");
    let engine_src = join_rel_path(&checkout, "crates/goodfetch-engine");
    let crawl_src = join_rel_path(&checkout, "crates/foxhound/goodfetch-crawl");
    let vendor_src = checkout.join("vendor");
    let conformance_src = join_rel_path(&checkout, "conformance/mcp/fixture-server");
    let proving_ground_src = checkout.join("proving-ground");
    let compat_src = checkout.join("compat");
    std::fs::create_dir_all(&engine_src).unwrap();
    std::fs::create_dir_all(&crawl_src).unwrap();
    std::fs::create_dir_all(&vendor_src).unwrap();
    std::fs::create_dir_all(&conformance_src).unwrap();
    std::fs::create_dir_all(&proving_ground_src).unwrap();
    std::fs::create_dir_all(&compat_src).unwrap();
    std::fs::write(engine_src.join("sentinel.txt"), "engine-sentinel").unwrap();
    std::fs::write(crawl_src.join("sentinel.txt"), "crawl-sentinel").unwrap();
    std::fs::write(vendor_src.join("sentinel.txt"), "vendor-sentinel").unwrap();
    std::fs::write(
        conformance_src.join("Cargo.toml"),
        "[package]\nname = \"f\"\n",
    )
    .unwrap();
    std::fs::write(
        proving_ground_src.join("Cargo.toml"),
        "[package]\nname = \"p\"\n",
    )
    .unwrap();
    std::fs::write(compat_src.join("sentinel.txt"), "compat-sentinel").unwrap();

    let root_doc: toml::Table = toml::from_str(
        r#"
[workspace.dependencies]
goodfetch-engine = { path = "crates/goodfetch-engine" }
goodfetch-crawl = { path = "crates/foxhound/goodfetch-crawl" }
goodfetch-collie = { path = "crates/goodfetch-collie" }
goodfetch-foxhound = { path = "crates/foxhound/goodfetch-foxhound" }
"#,
    )
    .unwrap();

    let unified_root = env.folder().join("unified");
    let staged_collie = join_rel_path(&unified_root, "crates/goodfetch-collie");
    std::fs::create_dir_all(&staged_collie).unwrap();
    let manifest_path = unified_root.join("Cargo.toml");
    std::fs::write(&manifest_path, "[workspace]\n").unwrap();
    std::fs::write(staged_collie.join("Cargo.toml"), "[package]\n").unwrap();

    let (layout, created_links) = link_unified_workspace_trees(&unified_root, &checkout, &root_doc);
    assert_eq!(
        layout,
        UnifiedWorkspaceLayout::Linked {
            linked_crate_members: vec![
                "crates/foxhound/goodfetch-crawl".to_owned(),
                "crates/goodfetch-engine".to_owned(),
            ],
            excluded_dirs: vec![
                "vendor".to_owned(),
                "conformance".to_owned(),
                "proving-ground".to_owned(),
            ],
        }
    );
    assert_eq!(created_links.len(), 6);
    assert!(join_rel_path(&unified_root, "crates/goodfetch-engine").is_dir());
    assert!(join_rel_path(&unified_root, "crates/foxhound/goodfetch-crawl").is_dir());
    assert!(unified_root.join("vendor").is_dir());
    assert!(unified_root.join("conformance").is_dir());
    assert!(unified_root.join("proving-ground").is_dir());
    assert!(unified_root.join("compat").is_dir());

    let unified = UnifiedWorkspace {
        manifest_path: manifest_path.clone(),
        staged_collie: staged_collie.clone(),
        unified_root: unified_root.clone(),
        created_links,
    };
    let outcome = std::panic::catch_unwind(move || {
        let _guard = unified;
        panic!("simulated unified workspace build failure");
    });

    let payload = outcome.expect_err("closure must unwind via panic");
    assert_eq!(
        payload.downcast_ref::<&str>().copied(),
        Some("simulated unified workspace build failure")
    );
    assert!(
        std::fs::symlink_metadata(join_rel_path(&unified_root, "crates/goodfetch-engine")).is_err(),
        "UnifiedWorkspace::drop must unlink crates/goodfetch-engine"
    );
    assert!(
        std::fs::symlink_metadata(join_rel_path(
            &unified_root,
            "crates/foxhound/goodfetch-crawl"
        ))
        .is_err(),
        "UnifiedWorkspace::drop must unlink crates/foxhound/goodfetch-crawl"
    );
    assert!(
        !join_rel_path(&unified_root, "crates/foxhound").exists(),
        "UnifiedWorkspace::drop must prune empty link parent directories"
    );
    assert!(
        std::fs::symlink_metadata(unified_root.join("vendor")).is_err(),
        "UnifiedWorkspace::drop must unlink vendor"
    );
    assert!(
        std::fs::symlink_metadata(unified_root.join("conformance")).is_err(),
        "UnifiedWorkspace::drop must unlink conformance"
    );
    assert!(
        std::fs::symlink_metadata(unified_root.join("proving-ground")).is_err(),
        "UnifiedWorkspace::drop must unlink proving-ground"
    );
    assert!(
        std::fs::symlink_metadata(unified_root.join("compat")).is_err(),
        "UnifiedWorkspace::drop must unlink compat"
    );
    assert_eq!(
        std::fs::read_to_string(&manifest_path).unwrap(),
        "[workspace]\n",
        "UnifiedWorkspace::drop must preserve diagnostic workspace manifest"
    );
    assert_eq!(
        std::fs::read_to_string(staged_collie.join("Cargo.toml")).unwrap(),
        "[package]\n",
        "UnifiedWorkspace::drop must preserve staged collie diagnostic files"
    );
    assert_eq!(
        std::fs::read_to_string(engine_src.join("sentinel.txt")).unwrap(),
        "engine-sentinel",
        "UnifiedWorkspace::drop must never modify or delete linked target contents"
    );
    assert_eq!(
        std::fs::read_to_string(crawl_src.join("sentinel.txt")).unwrap(),
        "crawl-sentinel"
    );
    assert_eq!(
        std::fs::read_to_string(vendor_src.join("sentinel.txt")).unwrap(),
        "vendor-sentinel"
    );
    assert_eq!(
        std::fs::read_to_string(conformance_src.join("Cargo.toml")).unwrap(),
        "[package]\nname = \"f\"\n"
    );
    assert_eq!(
        std::fs::read_to_string(proving_ground_src.join("Cargo.toml")).unwrap(),
        "[package]\nname = \"p\"\n"
    );
    assert_eq!(
        std::fs::read_to_string(compat_src.join("sentinel.txt")).unwrap(),
        "compat-sentinel"
    );
}

#[test]
fn unified_workspace_manifest_uses_relative_members_when_linked_and_overrides_profiles_on_fallback()
{
    let root_path = strip_verbatim_prefix(
        Path::new(WORKSPACE_ROOT)
            .canonicalize()
            .expect("workspace root canonicalizes"),
    );
    let root_text = std::fs::read_to_string(root_path.join("Cargo.toml")).unwrap();
    let root_doc: toml::Table = toml::from_str(&root_text).unwrap();
    let patches = BTreeMap::from([
        (
            "goodfetch-engine".to_owned(),
            "crates/goodfetch-engine".to_owned(),
        ),
        ("reqwest".to_owned(), "vendor/reqwest".to_owned()),
    ]);
    let patched_crates = BTreeSet::from([
        "goodfetch-engine".to_owned(),
        "goodfetch-workspace-hack".to_owned(),
    ]);
    let ci_env = BTreeMap::from([("CARGO_PROFILE_CI_TEST_DEBUG".to_owned(), "0".to_owned())]);

    let linked_layout = UnifiedWorkspaceLayout::Linked {
        linked_crate_members: vec![
            "crates/goodfetch-engine".to_owned(),
            "crates/goodfetch-workspace-hack".to_owned(),
        ],
        excluded_dirs: vec!["vendor".to_owned(), "proving-ground".to_owned()],
    };
    let linked_toml = render_unified_workspace_manifest(
        &root_doc,
        &root_path,
        "unpacked/goodfetch-foxhound-0.0.0",
        &patches,
        &patched_crates,
        &ci_env,
        &linked_layout,
    );
    let linked_doc: toml::Table = toml::from_str(&linked_toml).unwrap();
    let members: Vec<&str> = linked_doc["workspace"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert!(members.contains(&"crates/goodfetch-collie"));
    assert!(members.contains(&"crates/goodfetch-engine"));
    assert!(members.contains(&"crates/goodfetch-workspace-hack"));
    assert!(members.contains(&"unpacked/goodfetch-foxhound-0.0.0"));
    let excluded: Vec<&str> = linked_doc["workspace"]["exclude"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert_eq!(excluded, vec!["vendor", "proving-ground"]);
    assert_eq!(
        linked_doc["workspace"]["dependencies"]["goodfetch-collie"]["path"].as_str(),
        Some("crates/goodfetch-collie")
    );
    assert_eq!(
        linked_doc["workspace"]["dependencies"]["goodfetch-foxhound"]["path"].as_str(),
        Some("unpacked/goodfetch-foxhound-0.0.0")
    );
    assert_eq!(
        linked_doc["workspace"]["dependencies"]["goodfetch-engine"]["path"].as_str(),
        Some("crates/goodfetch-engine")
    );
    assert_eq!(
        linked_doc["patch"]["crates-io"]["goodfetch-collie"]["path"].as_str(),
        Some("crates/goodfetch-collie")
    );
    assert_eq!(
        linked_doc["patch"]["crates-io"]["goodfetch-engine"]["path"].as_str(),
        Some("crates/goodfetch-engine")
    );
    assert_eq!(
        linked_doc["patch"]["crates-io"]["reqwest"]["path"].as_str(),
        Some("vendor/reqwest")
    );
    // Linked workspace members inherit root workspace profiles directly without
    // per-crate overrides.
    let linked_ci_pkg = linked_doc["profile"]["ci-test"]["package"]
        .as_table()
        .unwrap();
    assert!(!linked_ci_pkg.contains_key("goodfetch-engine"));
    assert!(!linked_ci_pkg.contains_key("goodfetch-workspace-hack"));

    // Fallback mode places staged collie at `goodfetch-collie`, uses absolute
    // checkout paths, and overrides workspace-crate profiles to match root.
    let fallback_toml = render_unified_workspace_manifest(
        &root_doc,
        &root_path,
        "unpacked/goodfetch-foxhound-0.0.0",
        &patches,
        &patched_crates,
        &ci_env,
        &UnifiedWorkspaceLayout::AbsoluteFallback,
    );
    let fallback_doc: toml::Table = toml::from_str(&fallback_toml).unwrap();
    assert!(
        !fallback_doc["workspace"]
            .as_table()
            .unwrap()
            .contains_key("exclude")
    );
    assert_eq!(
        fallback_doc["patch"]["crates-io"]["goodfetch-collie"]["path"].as_str(),
        Some("goodfetch-collie")
    );
    assert_eq!(
        fallback_doc["patch"]["crates-io"]["goodfetch-engine"]["path"].as_str(),
        Some(
            join_rel_path(&root_path, "crates/goodfetch-engine")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        fallback_doc["patch"]["crates-io"]["reqwest"]["path"].as_str(),
        Some(
            join_rel_path(&root_path, "vendor/reqwest")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        fallback_doc["profile"]["ci-test"]["package"]["goodfetch-engine"]["opt-level"].as_integer(),
        Some(0)
    );
    assert_eq!(
        fallback_doc["profile"]["ci-test"]["package"]["goodfetch-workspace-hack"]["opt-level"]
            .as_integer(),
        Some(0)
    );
}

#[test]
fn build_cargo_env_preserves_prebuilt_ci_test_fingerprints_and_handles_musl_fpic() {
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from(r"\\?\D:\a\goodfetch\goodfetch")),
        PathBuf::from(r"D:\a\goodfetch\goodfetch"),
    );
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\goodfetch")),
        PathBuf::from(r"\\server\share\goodfetch"),
    );
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from("/home/runner/work/goodfetch")),
        PathBuf::from("/home/runner/work/goodfetch"),
    );

    let env = TestEnv::new();
    let ws = env.folder().join("ws");
    std::fs::create_dir_all(ws.join("ci")).unwrap();
    let launcher = ws.join("ci/compiler-launcher.sh");
    std::fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();

    let host_env = BTreeMap::from([
        ("CARGO_PROFILE_DEV_DEBUG".to_owned(), "0".to_owned()),
        (
            "GOODFETCH_REAL_CARGO".to_owned(),
            "/usr/bin/cargo".to_owned(),
        ),
        ("CARGO_TARGET_DIR".to_owned(), "/tmp/target".to_owned()),
        ("VCINSTALLDIR".to_owned(), r"C:\VS\VC\".to_owned()),
        (
            "VCToolsInstallDir".to_owned(),
            r"C:\VS\VC\Tools\".to_owned(),
        ),
        ("CMAKE_GENERATOR".to_owned(), "Ninja".to_owned()),
        (
            "CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc".to_owned(),
            "/tmp/tc.cmake".to_owned(),
        ),
        ("CFLAGS".to_owned(), "-O2".to_owned()),
        ("CXXFLAGS".to_owned(), "-O2".to_owned()),
        ("RUSTFLAGS".to_owned(), "-C target-cpu=native".to_owned()),
        (
            "CARGO_ENCODED_RUSTFLAGS".to_owned(),
            "-C\x1fdebuginfo=0".to_owned(),
        ),
        ("MACOSX_DEPLOYMENT_TARGET".to_owned(), "14.0".to_owned()),
        ("SDKROOT".to_owned(), "/Library/SDK".to_owned()),
        (
            "DEVELOPER_DIR".to_owned(),
            "/Applications/Xcode.app".to_owned(),
        ),
    ]);

    let zig_cache = Path::new("/tmp/gf-zig-cache-test");

    // Prebuilt ci-test mode: NEVER inject unset dev split-debuginfo or incremental.
    let prebuilt = compute_build_cargo_env(
        &host_env,
        &ws,
        Some("aarch64-apple-darwin"),
        Some(zig_cache),
    );
    assert_eq!(
        prebuilt.get("CARGO_PROFILE_DEV_DEBUG"),
        Some(&OsString::from("0"))
    );
    assert!(!prebuilt.contains_key("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"));
    assert!(!prebuilt.contains_key("CARGO_INCREMENTAL"));
    assert!(!prebuilt.contains_key("ZIG_GLOBAL_CACHE_DIR"));
    assert!(!prebuilt.contains_key("ZIG_LOCAL_CACHE_DIR"));
    assert!(!prebuilt.contains_key("CARGO_ZIGBUILD_CACHE_DIR"));
    assert_eq!(
        prebuilt.get("GOODFETCH_REAL_CARGO"),
        Some(&OsString::from("/usr/bin/cargo"))
    );
    assert_eq!(
        prebuilt.get("CARGO_TARGET_DIR"),
        Some(&OsString::from("/tmp/target"))
    );
    assert_eq!(
        prebuilt.get("VCToolsInstallDir"),
        Some(&OsString::from(r"C:\VS\VC\Tools\"))
    );
    assert_eq!(
        prebuilt.get("CMAKE_GENERATOR"),
        Some(&OsString::from("Ninja"))
    );
    assert_eq!(
        prebuilt.get("CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc"),
        Some(&OsString::from("/tmp/tc.cmake"))
    );
    assert_eq!(
        prebuilt.get("SDKROOT"),
        Some(&OsString::from("/Library/SDK"))
    );
    assert_eq!(
        prebuilt.get("CMAKE_C_COMPILER_LAUNCHER"),
        Some(&launcher.clone().into_os_string())
    );
    assert_eq!(
        prebuilt.get("CMAKE_CXX_COMPILER_LAUNCHER"),
        Some(&launcher.into_os_string())
    );

    // Prebuilt ci-test mode also does not inject CARGO_PROFILE_DEV_DEBUG when unset.
    let prebuilt_empty = compute_build_cargo_env(
        &BTreeMap::new(),
        &ws,
        Some("x86_64-pc-windows-msvc"),
        Some(zig_cache),
    );
    assert!(!prebuilt_empty.contains_key("CARGO_PROFILE_DEV_DEBUG"));
    assert!(!prebuilt_empty.contains_key("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"));
    assert!(!prebuilt_empty.contains_key("CARGO_INCREMENTAL"));
    assert!(!prebuilt_empty.contains_key("ZIG_GLOBAL_CACHE_DIR"));

    // Local non-prebuilt mode keeps the fast sccache defaults.
    let local = compute_build_cargo_env(&BTreeMap::new(), &ws, None, Some(zig_cache));
    assert_eq!(local.get("CARGO_INCREMENTAL"), Some(&OsString::from("0")));
    assert_eq!(
        local.get("CARGO_PROFILE_DEV_DEBUG"),
        Some(&OsString::from("0"))
    );
    assert_eq!(
        local.get("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"),
        Some(&OsString::from("off"))
    );
    assert!(!local.contains_key("ZIG_GLOBAL_CACHE_DIR"));

    // Musl wrapper WITHOUT -fPIC: appends -fPIC to target CFLAGS/CXXFLAGS and
    // redirects Zig / cargo-zigbuild caches into the space-free temp directory.
    let cc_no_fpic = env.folder().join("zig-cc-no-fpic");
    std::fs::write(&cc_no_fpic, "#!/usr/bin/env bash\nexec zig cc \"$@\"\n").unwrap();
    let musl_without = compute_build_cargo_env(
        &BTreeMap::from([
            (
                "CC_x86_64_unknown_linux_musl".to_owned(),
                cc_no_fpic.to_string_lossy().into_owned(),
            ),
            (
                "CFLAGS_x86_64_unknown_linux_musl".to_owned(),
                "-O1".to_owned(),
            ),
        ]),
        &ws,
        Some("x86_64-unknown-linux-musl"),
        Some(zig_cache),
    );
    assert_eq!(
        musl_without.get("CFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-O1 -fPIC"))
    );
    assert_eq!(
        musl_without.get("CXXFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-fPIC"))
    );
    assert_eq!(
        musl_without.get("ZIG_GLOBAL_CACHE_DIR"),
        Some(&zig_cache.join("global").into_os_string())
    );
    assert_eq!(
        musl_without.get("ZIG_LOCAL_CACHE_DIR"),
        Some(&zig_cache.join("local").into_os_string())
    );
    assert_eq!(
        musl_without.get("CARGO_ZIGBUILD_CACHE_DIR"),
        Some(&zig_cache.join("zigbuild").into_os_string())
    );

    // Musl wrappers WITH -fPIC on both CC and CXX: leaves target CFLAGS/CXXFLAGS untouched.
    let cc_with_fpic = env.folder().join("zig-cc-with-fpic");
    std::fs::write(
        &cc_with_fpic,
        "#!/usr/bin/env bash\nexec zig cc -fPIC \"$@\"\n",
    )
    .unwrap();
    let cxx_with_fpic = env.folder().join("zig-cxx-with-fpic");
    std::fs::write(
        &cxx_with_fpic,
        "#!/usr/bin/env bash\nexec zig c++ -fPIC \"$@\"\n",
    )
    .unwrap();
    let musl_with = compute_build_cargo_env(
        &BTreeMap::from([
            (
                "CC_x86_64_unknown_linux_musl".to_owned(),
                cc_with_fpic.to_string_lossy().into_owned(),
            ),
            (
                "CXX_x86_64_unknown_linux_musl".to_owned(),
                cxx_with_fpic.to_string_lossy().into_owned(),
            ),
        ]),
        &ws,
        Some("x86_64-unknown-linux-musl"),
        Some(zig_cache),
    );
    assert!(!musl_with.contains_key("CFLAGS_x86_64_unknown_linux_musl"));
    assert!(!musl_with.contains_key("CXXFLAGS_x86_64_unknown_linux_musl"));
    assert_eq!(
        musl_with.get("ZIG_GLOBAL_CACHE_DIR"),
        Some(&zig_cache.join("global").into_os_string())
    );

    // Local musl toolchain (prebuilt_target = None with GOODFETCH_MUSL_LINK_TARGET)
    // also gets the space-free Zig cache overrides.
    let local_musl = compute_build_cargo_env(
        &BTreeMap::from([(
            "GOODFETCH_MUSL_LINK_TARGET".to_owned(),
            "aarch64-unknown-linux-musl".to_owned(),
        )]),
        &ws,
        None,
        Some(zig_cache),
    );
    assert_eq!(
        local_musl.get("ZIG_GLOBAL_CACHE_DIR"),
        Some(&zig_cache.join("global").into_os_string())
    );
    assert_eq!(
        local_musl.get("ZIG_LOCAL_CACHE_DIR"),
        Some(&zig_cache.join("local").into_os_string())
    );
    assert_eq!(
        local_musl.get("CARGO_ZIGBUILD_CACHE_DIR"),
        Some(&zig_cache.join("zigbuild").into_os_string())
    );
}

#[test]
fn cc_wrapper_fpic_requires_shebang_and_checks_cc_and_cxx_independently() {
    let env = TestEnv::new();
    let ws = env.folder().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // Native ELF binary containing "-fPIC" in .rodata must NOT count as a wrapper.
    let elf_cc = env.folder().join("gcc-elf");
    std::fs::write(&elf_cc, b"\x7fELF\x02\x01\x01\0rodata-fPIC\0").unwrap();
    let cxx_wrapper = env.folder().join("zig-cxx");
    std::fs::write(
        &cxx_wrapper,
        "#!/usr/bin/env bash\nexec zig c++ -fPIC \"$@\"\n",
    )
    .unwrap();

    let env_map = compute_build_cargo_env(
        &BTreeMap::from([
            (
                "CC_x86_64_unknown_linux_musl".to_owned(),
                elf_cc.to_string_lossy().into_owned(),
            ),
            (
                "CXX_x86_64_unknown_linux_musl".to_owned(),
                cxx_wrapper.to_string_lossy().into_owned(),
            ),
        ]),
        &ws,
        Some("x86_64-unknown-linux-musl"),
        None,
    );
    assert_eq!(
        env_map.get("CFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-fPIC"))
    );
    assert!(!env_map.contains_key("CXXFLAGS_x86_64_unknown_linux_musl"));
}

#[test]
fn space_free_zig_cache_skips_spaced_parents_and_cleans_up_on_drop() {
    let env = TestEnv::new();
    assert!(
        env.folder()
            .to_string_lossy()
            .chars()
            .any(char::is_whitespace),
        "TestEnv folder should contain spaces so candidate skipping is exercised"
    );
    let candidates = [env.folder().to_path_buf(), std::env::temp_dir()];
    let created_path: PathBuf;
    {
        let cache = SpaceFreeZigCache::in_candidates(&candidates);
        created_path = cache.root_path().to_path_buf();
        assert!(
            !created_path
                .to_string_lossy()
                .chars()
                .any(char::is_whitespace),
            "zig cache path must contain no whitespace: {}",
            created_path.display()
        );
        assert!(
            created_path.join("global").is_dir(),
            "missing zig cache subdir global under {}",
            created_path.display()
        );
        assert!(
            created_path.join("local").is_dir(),
            "missing zig cache subdir local under {}",
            created_path.display()
        );
        assert!(
            created_path.join("zigbuild").is_dir(),
            "missing zig cache subdir zigbuild under {}",
            created_path.display()
        );
    }
    assert!(
        !created_path.exists(),
        "SpaceFreeZigCache must remove {} on drop",
        created_path.display()
    );

    let unwind_path = {
        let cache = SpaceFreeZigCache::new();
        let path = cache.root_path().to_path_buf();
        let outcome = std::panic::catch_unwind(move || {
            let _guard = cache;
            panic!("simulated musl link failure");
        });
        assert!(outcome.is_err());
        path
    };
    assert!(
        !unwind_path.exists(),
        "SpaceFreeZigCache must remove {} on panic unwind",
        unwind_path.display()
    );
}
