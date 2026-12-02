//! The early `CrossCompile` guard step in the `T1` and full gate forms
//! (ADR 0135; spec #4185, issue 4195; restored to `quick` and `batch` on
//! 2026-11-30 23:45Z): proves `xtask gate steps` schedules `cross-compile` in
//! the `quick`, `batch`, `all`, and `changed` forms (and omits it in `docs`),
//! and proves `ci/cross-compile.sh` fails red when a `tests/it/` integration
//! binary, a benchmark target, or a Windows/musl target-gated module fails to
//! compile.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use rstest::rstest;
use tempfile::TempDir;

use crate::affected::value;
use crate::workspace::{Workspace, repo_root};

fn minimal_workspace(
    lib_rs: &str,
    main_rs: &str,
    it_rs: &str,
    bench_rs: &str,
    example_rs: &str,
) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, content: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        "Cargo.toml",
        r#"[workspace]
members = ["sample"]
resolver = "3"
"#,
    );
    write(
        "sample/Cargo.toml",
        r#"[package]
name = "sample"
version = "0.0.0"
edition = "2024"

[[bench]]
name = "sample_bench"
harness = false
"#,
    );
    write("sample/src/lib.rs", lib_rs);
    write("sample/src/main.rs", main_rs);
    write("sample/tests/it.rs", it_rs);
    write("sample/benches/sample_bench.rs", bench_rs);
    write("sample/examples/sample_example.rs", example_rs);
    dir
}

fn run_cross_compile(workspace: &Path) -> std::process::Output {
    let script = repo_root().join("ci/cross-compile.sh");
    Command::new("bash")
        .arg(script)
        .current_dir(workspace)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .env_remove("CI")
        .env_remove("GOODFETCH_GATE_TIMING_FILE")
        .output()
        .expect("run ci/cross-compile.sh")
}

#[rstest]
#[case::quick("quick")]
#[case::t2("t2")]
#[case::batch("batch")]
#[case::all("all")]
#[case::changed("changed")]
fn gate_steps_include_cross_compile_before_lint(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["gate", "steps", "--form", form]);
    assert_eq!(outcome.code, 0, "form {form}: {}", outcome.stderr);
    let steps_raw = value(&outcome, "steps");
    let steps: Vec<&str> = steps_raw.split(' ').collect();
    let cross = steps
        .iter()
        .position(|step| *step == "cross-compile")
        .unwrap_or_else(|| panic!("form {form} missing cross-compile: {steps:?}"));
    let lint = steps
        .iter()
        .position(|step| *step == "lint")
        .unwrap_or_else(|| panic!("form {form} missing lint: {steps:?}"));
    assert!(
        cross < lint,
        "cross-compile must run before lint in form {form}: {steps:?}"
    );
    assert_eq!(value(&outcome, "cross-compile.just"), "cross-compile");
    assert_eq!(
        value(&outcome, "cross-compile.stage"),
        "quick-and-lint",
        "cross-compile must share the keep-going quick-and-lint stage in form {form}"
    );
    assert_eq!(
        value(&outcome, "lint.stage"),
        "quick-and-lint",
        "lint must share the keep-going quick-and-lint stage in form {form}"
    );
}

#[test]
fn gate_steps_omit_cross_compile_in_docs_form() {
    let workspace = Workspace::from_fixture("empty");

    let docs = workspace.xtask(&["gate", "steps", "--form", "docs"]);
    assert_eq!(docs.code, 0, "{}", docs.stderr);
    let docs_raw = value(&docs, "steps");
    let docs_steps: Vec<&str> = docs_raw.split(' ').collect();
    assert!(
        !docs_steps.contains(&"cross-compile"),
        "docs form must not run cross-compile: {docs_steps:?}"
    );
}

#[test]
fn cross_compile_passes_on_clean_workspace() {
    let workspace = minimal_workspace(
        r#"
pub fn answer() -> u32 { 42 }

#[cfg(windows)]
pub fn windows_only() -> u32 { 1 }

#[cfg(target_env = "musl")]
pub fn musl_only() -> u32 { 2 }
"#,
        "fn main() { let _ = sample::answer(); }\n",
        "#[test]\nfn it_compiles() { assert_eq!(sample::answer(), 42); }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "fn main() { let _ = sample::answer(); }\n",
    );

    let output = run_cross_compile(workspace.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "expected clean workspace to pass\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stdout.contains("== cross-compile[host-check]:"),
        "redundant host-check must be removed:\n{stdout}"
    );
    assert!(
        !stdout.contains("== cross-compile[benches]:"),
        "no-op benches subcheck must be removed:\n{stdout}"
    );
    let markers = [
        "== cross-compile[host-tests]:",
        "== cross-compile[host-benches-examples]:",
        "== cross-compile[linux-musl]:",
        "== cross-compile[windows]:",
    ];
    let positions: Vec<usize> = markers
        .iter()
        .map(|marker| {
            stdout
                .find(marker)
                .unwrap_or_else(|| panic!("missing `{marker}` in stdout:\n{stdout}"))
        })
        .collect();
    for pair in positions.windows(2) {
        assert!(
            pair[0] < pair[1],
            "cross-compile sub-checks must appear in deterministic order: {positions:?}\n{stdout}"
        );
    }
}

#[test]
fn cross_compile_emits_named_phase_timings_with_start_and_end_epochs() {
    let workspace = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "#[test]\nfn it_compiles() { assert_eq!(sample::answer(), 42); }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "fn main() { let _ = sample::answer(); }\n",
    );
    let timing_file = workspace.path().join("timing.tsv");
    let script = repo_root().join("ci/cross-compile.sh");
    let output = Command::new("bash")
        .arg(script)
        .current_dir(workspace.path())
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.path().join("target"))
        .env("GOODFETCH_GATE_TIMING_FILE", &timing_file)
        .env_remove("CI")
        .output()
        .expect("run ci/cross-compile.sh");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read_to_string(&timing_file).expect("timing file written");
    let mut seen: Vec<(String, String)> = Vec::new();
    for line in raw.lines().filter(|l| l.starts_with("phase\t")) {
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 7, "expected 7 TSV columns in `{line}`");
        let t0: u64 = cols[4].parse().expect("start epoch");
        let t1: u64 = cols[5].parse().expect("end epoch");
        assert!(t1 >= t0, "end epoch < start epoch in `{line}`");
        seen.push((cols[1].to_owned(), cols[6].to_owned()));
    }
    for (phase, name) in [
        ("link", "host-tests"),
        ("compile", "host-benches-examples"),
        ("compile", "linux-musl"),
        ("compile", "windows"),
    ] {
        assert!(
            seen.iter().any(|(p, n)| p == phase && n == name),
            "missing ({phase}, {name}) in {seen:?}"
        );
    }
    for removed in ["host-check", "benches"] {
        assert!(
            !seen.iter().any(|(_, n)| n == removed),
            "removed subcheck `{removed}` still emitted in {seen:?}"
        );
    }
}

fn run_logged_cargo_cross_compile(
    root: &Path,
    path_env: &std::ffi::OsStr,
    cargo_log: &Path,
    ci: Option<&str>,
) -> Vec<String> {
    let _ = std::fs::remove_file(cargo_log);
    let mut command = Command::new("bash");
    command
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("GOODFETCH_GATE_TIMING_FILE");
    match ci {
        Some(value) => {
            command.env("CI", value);
        }
        None => {
            command.env_remove("CI");
        }
    }
    let out = command.output().expect("run ci/cross-compile.sh");
    assert!(
        out.status.success(),
        "run (CI={ci:?}) failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(cargo_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn cross_compile_aligns_host_tests_profile_with_ci_env() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo_log = root.join("cargo.log");
    let write_exec = |path: &Path, body: &str| {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_exec(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
            cargo_log.display()
        ),
    );
    write_exec(
        &stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    );
    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Local run (CI unset): default test profile, host-tests before host-benches-examples.
    let local_calls = run_logged_cargo_cross_compile(root, &path_env, &cargo_log, None);
    assert_eq!(
        local_calls.len(),
        4,
        "expected 4 cargo calls: {local_calls:?}"
    );
    assert!(
        local_calls[0].starts_with("test ")
            && local_calls[0].contains("--no-run")
            && !local_calls[0].contains("--profile"),
        "local host-tests should omit --profile: {:?}",
        local_calls[0]
    );
    assert!(
        local_calls[1].starts_with("check ")
            && local_calls[1].contains("--benches")
            && local_calls[1].contains("--examples"),
        "second call must be host-benches-examples: {:?}",
        local_calls[1]
    );

    // 2. CI run (CI=1): host-tests uses --profile ci-test.
    let ci_calls = run_logged_cargo_cross_compile(root, &path_env, &cargo_log, Some("1"));
    assert_eq!(ci_calls.len(), 4, "expected 4 cargo calls: {ci_calls:?}");
    assert!(
        ci_calls[0].starts_with("test ")
            && ci_calls[0].contains("--profile ci-test")
            && ci_calls[0].contains("--no-run"),
        "CI=1 host-tests must pass --profile ci-test: {:?}",
        ci_calls[0]
    );
}

#[rstest]
#[case::lib_error(
    "pub fn answer() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::bin_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::integration_test_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn broken_it() { let _: u32 = \"not a u32\"; }\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::benchmark_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n",
    "fn main() {}\n"
)]
#[case::example_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n"
)]
#[case::windows_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(windows)]\npub fn broken_win() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::musl_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(target_env = \"musl\")]\npub fn broken_musl() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
fn cross_compile_fails_on_planted_compile_errors(
    #[case] lib_rs: &str,
    #[case] main_rs: &str,
    #[case] it_rs: &str,
    #[case] bench_rs: &str,
    #[case] example_rs: &str,
) {
    let workspace = minimal_workspace(lib_rs, main_rs, it_rs, bench_rs, example_rs);

    let output = run_cross_compile(workspace.path());
    assert!(
        !output.status.success(),
        "expected planted compile error to fail cross-compile\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct StampFixture {
    dir: TempDir,
    stand_in: std::path::PathBuf,
    xdg_data: std::path::PathBuf,
    xwin_cache: std::path::PathBuf,
    docker_digest: std::path::PathBuf,
    zig_ver_file: std::path::PathBuf,
}

impl StampFixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = minimal_workspace(
            "pub fn answer() -> u32 { 42 }\n",
            "fn main() {}\n",
            "#[test]\nfn ok() {}\n",
            "fn main() {}\n",
            "fn main() {}\n",
        );
        let root = dir.path();
        let stand_in = root.join("stand-in");
        std::fs::create_dir_all(&stand_in).unwrap();

        let write_exec = |path: &Path, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        write_exec(&stand_in.join("cargo"), "#!/bin/sh\nexit 0\n");
        write_exec(
            &stand_in.join("rustc"),
            "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
        );

        let docker_digest = root.join("docker-digest");
        std::fs::write(&docker_digest, "sha256:digest-v1\n").unwrap();
        write_exec(
            &stand_in.join("docker"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  info) exit 0 ;;\n  image)\n    shift\n    if [ \"$1\" = \"inspect\" ]; then\n      for arg in \"$@\"; do\n        case \"$arg\" in\n          *'{{{{.Id}}}}'*) cat \"{}\"; exit 0 ;;\n        esac\n      done\n      exit 0\n    fi ;;\n  run) exit 0 ;;\nesac\nexit 0\n",
                docker_digest.display()
            ),
        );

        let toolchain_text =
            std::fs::read_to_string(repo_root().join("ci/musl/toolchain.sh")).unwrap();
        let extract_var = |name: &str| -> String {
            toolchain_text
                .lines()
                .find_map(|l| l.strip_prefix(&format!("export {name}=")))
                .unwrap()
                .trim()
                .to_owned()
        };
        let xdg_data = root.join("xdg-data");
        let musl_tc = xdg_data.join(format!(
            "goodfetch/musl-toolchain/zig-{}-cargo-zigbuild-{}",
            extract_var("ZIG_VERSION"),
            extract_var("CARGO_ZIGBUILD_VERSION")
        ));
        let zig_ver_file = root.join("zig-ver");
        std::fs::write(&zig_ver_file, "0.17.1-v1\n").unwrap();
        write_exec(
            &musl_tc.join("zig/zig"),
            &format!("#!/bin/sh\ncat \"{}\"\n", zig_ver_file.display()),
        );
        write_exec(
            &musl_tc.join("bin/cargo-zigbuild"),
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'cargo-zigbuild 0.24.1'; fi\nexit 0\n",
        );

        let xwin_cache = root.join("xwin-cache");
        std::fs::create_dir_all(xwin_cache.join("xwin")).unwrap();
        std::fs::write(
            xwin_cache.join("xwin/DONE"),
            b"arches=x86_64\nsdk=10.0.22621\n",
        )
        .unwrap();

        Self {
            dir,
            stand_in,
            xdg_data,
            xwin_cache,
            docker_digest,
            zig_ver_file,
        }
    }

    fn run(&self) -> std::process::Output {
        let path_env = std::env::join_paths(
            std::iter::once(self.stand_in.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        Command::new("bash")
            .arg(repo_root().join("ci/cross-compile.sh"))
            .current_dir(self.dir.path())
            .env("PATH", &path_env)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("GOODFETCH_XWIN_CACHE", &self.xwin_cache)
            .env("CARGO_TARGET_DIR", self.dir.path().join("target"))
            .env_remove("GOODFETCH_CROSS_COMPILE_DIRECT")
            .env_remove("GOODFETCH_GATE_TIMING_FILE")
            .output()
            .expect("run ci/cross-compile.sh")
    }
}

#[test]
fn cross_compile_stamp_invalidation_empties_only_mutated_target_directory() {
    let fixture = StampFixture::new();
    let root = fixture.dir.path();

    let out = fixture.run();
    assert!(
        out.status.success(),
        "initial run failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let musl_sentinel = root.join("target/x86_64-unknown-linux-musl/sentinel");
    let win_sentinel = root.join("target/windows-check/sentinel");
    let kennel_sentinel = root.join("target/aarch64-apple-darwin/sentinel");
    for s in [&musl_sentinel, &win_sentinel, &kennel_sentinel] {
        std::fs::create_dir_all(s.parent().unwrap()).unwrap();
        std::fs::write(s, b"keep").unwrap();
    }

    // Unchanged inputs preserve all sentinels.
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(win_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate musl zig version -> empties ONLY musl dir.
    std::fs::write(&fixture.zig_ver_file, "0.17.1-v2\n").unwrap();
    assert!(fixture.run().status.success());
    assert!(!musl_sentinel.exists());
    assert!(win_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate Windows container digest -> empties ONLY windows-check.
    std::fs::write(&musl_sentinel, b"keep").unwrap();
    std::fs::write(&fixture.docker_digest, "sha256:digest-v2\n").unwrap();
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(!win_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate xwin SDK cache xwin/DONE (real cargo-xwin marker) -> empties ONLY windows-check.
    std::fs::write(&win_sentinel, b"keep").unwrap();
    std::fs::write(
        fixture.xwin_cache.join("xwin/DONE"),
        b"arches=x86_64\nsdk=10.0.26100\n",
    )
    .unwrap();
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(!win_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Musl stamp includes Zig archive SHA-256 hashes from ci/musl/toolchain.sh.
    let musl_stamp_text = std::fs::read_to_string(
        root.join("target/x86_64-unknown-linux-musl/.goodfetch-input-stamp"),
    )
    .unwrap();
    assert!(
        musl_stamp_text.contains("zig_sha_x86_64=") && musl_stamp_text.contains("zig_sha_aarch64="),
        "musl stamp missing Zig archive SHA-256s:\n{musl_stamp_text}"
    );
}
