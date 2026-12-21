//! Packaged-crate consumer and dual-Product Cargo root verification for
//! `goodfetch-foxhound` (issue 3647; ADRs 0069, 0090, 0094, 0095).
//!
//! Stages a publishable copy of `goodfetch-foxhound` (matching `xtask release
//! prepare` without modifying the checkout), packages it with `cargo package
//! --offline --no-verify`, unpacks the `.crate` archive outside the workspace,
//! builds and runs a temporary consumer binary against the unpacked crate,
//! installs both `goodfetch-collie` and the unpacked `goodfetch-foxhound`
//! crate into one Cargo root, and runs both executables.

use std::collections::BTreeMap;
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
        let exe_name = format!("goodfetch-foxhound{}", std::env::consts::EXE_SUFFIX);
        let mut backed_up = Vec::new();
        let src = ci_test_dir.join(&exe_name);
        if src.is_file() {
            std::fs::copy(&src, backup_dir.join(&exe_name))
                .expect("back up prebuilt goodfetch-foxhound executable");
            backed_up.push(exe_name);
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

    let (staged_manifest, patches, profiles) = stage_publishable_foxhound(&workspace_root, &work);
    let crate_file = package_crate(&env, &staged_manifest, &work.join("package target"));
    let unpacked = unpack_crate(&crate_file, &work.join("unpacked"));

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

    let cargo_root = work.join("cargo root");
    let consumer = work.join("consumer");
    write_consumer_project(&consumer, &unpacked, &workspace_root, &patches, &profiles);
    write_unpacked_install_workspace(&env, &unpacked, &workspace_root, &patches, &profiles);

    if let Some(prebuilt) = detect_prebuilt_ci_test(&workspace_root) {
        // Release suite cells keep `target/$TARGET/ci-test/{deps,build,.fingerprint}`
        // warm from the cell's `build` step (`ci/release/cell.sh`). Reuse it
        // sequentially so ~590 crates (including `libduckdb-sys` and `aws-lc-sys`)
        // do not cold-build twice on 2-vCPU runners without `sccache`, while
        // preserving the prebuilt `goodfetch-foxhound` binary's real git
        // `commit_sha` and cleaning up stray `goodfetch-foxhound-consumer` outputs.
        let mut prebuilt_guard =
            PrebuiltArtifactsGuard::new(&prebuilt, work.join("prebuilt-backup"));
        let prebuilt_target = Some(prebuilt.target.as_str());
        let collie_install = build_cargo(&env, &workspace_root, prebuilt_target)
            .args(["install", "--path"])
            .arg(workspace_root.join("crates/goodfetch-collie"))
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

        let build = build_cargo(&env, &workspace_root, prebuilt_target)
            .arg("build")
            .arg("--manifest-path")
            .arg(consumer.join("Cargo.toml"))
            .args([
                "--offline",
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

        let foxhound_install = build_cargo(&env, &workspace_root, prebuilt_target)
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

    // Keep the compiled artifacts under `CARGO_TARGET_TMPDIR` (matching
    // `goodfetch-collie`'s `init::projects` Rust starter test) so the ~590
    // dependencies stay warm across runs and match the workspace's `sccache`
    // profile flags instead of rebuilding DuckDB and BoringSSL from scratch.
    // `goodfetch-collie` and `goodfetch-foxhound` resolve distinct `libc`
    // feature sets (`nix` enables `libc/extra_traits` for Foxhound only), so
    // give each its own target subdir and run the independent `collie` install
    // concurrently with the consumer build instead of paying both serial chains
    // back to back.
    let shared_target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("foxhound-package-consumer");
    let foxhound_target = shared_target.join("foxhound");
    let collie_target = shared_target.join("collie");

    let collie_stdout_path = work.join("collie-install.stdout");
    let collie_stderr_path = work.join("collie-install.stderr");
    let collie_child = spawn_collie_install(
        &env,
        &workspace_root,
        &cargo_root,
        &collie_target,
        &collie_stdout_path,
        &collie_stderr_path,
    );

    // 1. Build and run a temporary consumer project against the unpacked `.crate`.
    // Enabling `executable` matches step 2's `cargo install --features executable`
    // feature graph so the ~590 dependencies compile once into `foxhound_target`
    // instead of twice with incompatible `tokio`/`reqwest` feature sets.
    let build = build_cargo(&env, &workspace_root, None)
        .arg("build")
        .arg("--manifest-path")
        .arg(consumer.join("Cargo.toml"))
        .args(["--offline", "--target-dir"])
        .arg(&foxhound_target)
        .output()
        .expect("cargo build consumer runs");
    assert!(
        build.status.success(),
        "temporary consumer build against unpacked goodfetch-foxhound .crate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr),
    );

    let consumer_bin = foxhound_target.join("debug").join(format!(
        "goodfetch-foxhound-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    command(&env, &consumer_bin)
        .assert()
        .success()
        .stdout("goodfetch-foxhound-consumer ok\n");

    // 2. Finish installing `goodfetch-collie` and then install unpacked
    // `goodfetch-foxhound` into the same Cargo root, reusing `foxhound_target`.
    let collie_status = collie_child
        .wait()
        .expect("cargo install goodfetch-collie completes");
    assert!(
        collie_status.success(),
        "cargo install goodfetch-collie failed:\nstdout: {}\nstderr: {}",
        std::fs::read_to_string(&collie_stdout_path).unwrap_or_default(),
        std::fs::read_to_string(&collie_stderr_path).unwrap_or_default(),
    );

    // Enclose the unmodified unpacked `.crate` in a temporary workspace carrying
    // `[patch.crates-io]`, `[profile.dev]`/`[profile.ci-test]`, and a `Cargo.lock`
    // synced from the workspace lockfile (keeping every crates.io version pinned
    // to Step 1 so `cargo install --locked` reuses `foxhound_target` instead of
    // re-resolving and recompiling ~590 crates a third time).
    let foxhound_install = build_cargo(&env, &workspace_root, None)
        .args(["install", "--path"])
        .arg(&unpacked)
        .args(["--features", "executable", "--root"])
        .arg(&cargo_root)
        .args(["--offline", "--locked", "--debug", "--target-dir"])
        .arg(&foxhound_target)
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

/// Stages a temporary single-member publishable workspace holding a copy of
/// `goodfetch-foxhound`, returning its manifest path, the `[patch.crates-io]`
/// map needed by standalone consumers and `cargo install`, and the workspace's
/// serialized `[profile.dev]` section.
fn stage_publishable_foxhound(
    workspace_root: &Path,
    work: &Path,
) -> (PathBuf, BTreeMap<String, PathBuf>, String) {
    let staged_ws = work.join("staged workspace");
    let staged_crate = staged_ws.join("goodfetch-foxhound");
    std::fs::create_dir_all(&staged_crate).unwrap();

    let root_text = std::fs::read_to_string(workspace_root.join("Cargo.toml")).unwrap();
    let mut root_doc: toml::Table = toml::from_str(&root_text).unwrap();
    let profiles = serialize_profiles(&root_doc);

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
    if let Some(deps) = workspace
        .get_mut("dependencies")
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in deps.iter_mut() {
            if let Some(table) = value.as_table_mut()
                && let Some(rel) = table.get("path").and_then(toml::Value::as_str)
            {
                let abs = workspace_root.join(rel);
                if name != "goodfetch-workspace-hack"
                    && name != "goodfetch-dev-workspace-hack"
                    && name != "goodfetch-foxhound"
                {
                    patches.insert(name.clone(), abs.clone());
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
                let abs = workspace_root.join(rel);
                patches.insert(name.clone(), abs.clone());
                table.insert(
                    "path".to_owned(),
                    toml::Value::String(abs.to_string_lossy().into_owned()),
                );
            }
        }
        for (name, abs) in &patches {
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

    (manifest_path, patches, profiles)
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

fn write_consumer_project(
    folder: &Path,
    unpacked: &Path,
    workspace_root: &Path,
    patches: &BTreeMap<String, PathBuf>,
    dev_profile: &str,
) {
    std::fs::create_dir_all(folder.join("src")).unwrap();
    let unpacked_str = serde_json::to_string(&unpacked.to_string_lossy()).unwrap();
    let mut manifest = format!(
        "[package]\nname = \"goodfetch-foxhound-consumer\"\nversion = \"0.0.0\"\n\
         edition = \"2024\"\npublish = false\n\n\
         [dependencies]\ngoodfetch-foxhound = {{ path = {unpacked_str}, features = [\"executable\"] }}\n\n\
         [workspace]\n\n{dev_profile}\n[patch.crates-io]\n"
    );
    append_patch_entries(&mut manifest, patches);
    std::fs::write(folder.join("Cargo.toml"), manifest).unwrap();
    std::fs::copy(workspace_root.join("Cargo.lock"), folder.join("Cargo.lock")).unwrap();
    std::fs::write(
        folder.join("src/main.rs"),
        "fn main() {\n\
         \x20   let _crawl = goodfetch_foxhound::Crawl::new();\n\
         \x20   let _options = goodfetch_foxhound::ConnectOptions::default();\n\
         \x20   println!(\"goodfetch-foxhound-consumer ok\");\n\
         }\n",
    )
    .unwrap();
}

fn write_unpacked_install_workspace(
    env: &TestEnv,
    unpacked: &Path,
    workspace_root: &Path,
    patches: &BTreeMap<String, PathBuf>,
    dev_profile: &str,
) {
    let parent = unpacked.parent().expect("unpacked crate has parent");
    let member = unpacked
        .file_name()
        .expect("unpacked crate has folder name")
        .to_string_lossy();
    let member_escaped = serde_json::to_string(&member).unwrap();
    let mut text = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [{member_escaped}]\n\n{dev_profile}\n[patch.crates-io]\n"
    );
    append_patch_entries(&mut text, patches);
    let manifest_path = parent.join("Cargo.toml");
    std::fs::write(&manifest_path, text).unwrap();
    std::fs::copy(workspace_root.join("Cargo.lock"), parent.join("Cargo.lock")).unwrap();
    // Reconcile the copied workspace `Cargo.lock` for the stripped
    // `goodfetch-foxhound` manifest (no `goodfetch-workspace-hack` or
    // `dev-dependencies`) while preserving every locked crates.io version so
    // `cargo install --locked` succeeds and shares `foxhound_target` with step 1.
    let metadata = cargo_command(env)
        .args([
            "metadata",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .output()
        .expect("cargo metadata reconciles unpacked Cargo.lock");
    assert!(
        metadata.status.success(),
        "cargo metadata failed for unpacked workspace:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&metadata.stdout),
        String::from_utf8_lossy(&metadata.stderr),
    );
}

fn append_patch_entries(text: &mut String, patches: &BTreeMap<String, PathBuf>) {
    for (name, target) in patches {
        let escaped = serde_json::to_string(&target.to_string_lossy()).unwrap();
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

fn compute_build_cargo_env(
    host_env: &BTreeMap<String, String>,
    workspace_root: &Path,
    prebuilt_target: Option<&str>,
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
) -> std::process::Command {
    let mut cmd = cargo_command(env);
    for name in CARGO_RUN_VARIABLES {
        cmd.env_remove(name);
    }
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    for (key, value) in compute_build_cargo_env(&host_env, workspace_root, prebuilt_target) {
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

fn spawn_collie_install(
    env: &TestEnv,
    workspace_root: &Path,
    cargo_root: &Path,
    collie_target: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> ChildGuard {
    ChildGuard::new(
        build_cargo(env, workspace_root, None)
            .args(["install", "--path"])
            .arg(workspace_root.join("crates/goodfetch-collie"))
            .args(["--features", "executable", "--root"])
            .arg(cargo_root)
            .args(["--offline", "--locked", "--debug", "--target-dir"])
            .arg(collie_target)
            .stdout(std::process::Stdio::from(
                File::create(stdout_path).unwrap(),
            ))
            .stderr(std::process::Stdio::from(
                File::create(stderr_path).unwrap(),
            ))
            .spawn()
            .expect("cargo install goodfetch-collie spawns"),
    )
}

/// Kills and reaps a background child process if the test unwinds early.
struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self.0.take().expect("child guard holds child until wait");
        child.wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
    let foxhound_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_bin = ci_test_dir.join(format!(
        "goodfetch-foxhound-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    let consumer_dsym = ci_test_dir.join("goodfetch-foxhound-consumer.dSYM");
    std::fs::write(&foxhound_bin, b"real-git-commit-sha-binary").unwrap();

    {
        let _guard =
            PrebuiltArtifactsGuard::for_dir(ci_test_dir.clone(), env.folder().join("backup"));
        std::fs::write(&foxhound_bin, b"clobbered-unpacked-binary").unwrap();
        std::fs::write(&consumer_bin, b"stray-consumer").unwrap();
        std::fs::create_dir_all(&consumer_dsym).unwrap();
    }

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

    // Prebuilt ci-test mode: NEVER inject unset dev split-debuginfo or incremental.
    let prebuilt = compute_build_cargo_env(&host_env, &ws, Some("aarch64-apple-darwin"));
    assert_eq!(
        prebuilt.get("CARGO_PROFILE_DEV_DEBUG"),
        Some(&OsString::from("0"))
    );
    assert!(!prebuilt.contains_key("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"));
    assert!(!prebuilt.contains_key("CARGO_INCREMENTAL"));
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
    let prebuilt_empty =
        compute_build_cargo_env(&BTreeMap::new(), &ws, Some("x86_64-pc-windows-msvc"));
    assert!(!prebuilt_empty.contains_key("CARGO_PROFILE_DEV_DEBUG"));
    assert!(!prebuilt_empty.contains_key("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"));
    assert!(!prebuilt_empty.contains_key("CARGO_INCREMENTAL"));

    // Local non-prebuilt mode keeps the fast sccache defaults.
    let local = compute_build_cargo_env(&BTreeMap::new(), &ws, None);
    assert_eq!(local.get("CARGO_INCREMENTAL"), Some(&OsString::from("0")));
    assert_eq!(
        local.get("CARGO_PROFILE_DEV_DEBUG"),
        Some(&OsString::from("0"))
    );
    assert_eq!(
        local.get("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO"),
        Some(&OsString::from("off"))
    );

    // Musl wrapper WITHOUT -fPIC: appends -fPIC to target CFLAGS/CXXFLAGS.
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
    );
    assert_eq!(
        musl_without.get("CFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-O1 -fPIC"))
    );
    assert_eq!(
        musl_without.get("CXXFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-fPIC"))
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
    );
    assert!(!musl_with.contains_key("CFLAGS_x86_64_unknown_linux_musl"));
    assert!(!musl_with.contains_key("CXXFLAGS_x86_64_unknown_linux_musl"));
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
    );
    assert_eq!(
        env_map.get("CFLAGS_x86_64_unknown_linux_musl"),
        Some(&OsString::from("-fPIC"))
    );
    assert!(!env_map.contains_key("CXXFLAGS_x86_64_unknown_linux_musl"));
}
