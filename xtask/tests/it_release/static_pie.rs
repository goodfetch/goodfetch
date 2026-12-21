//! `xtask static-pie`: each Product's executable built for a static musl
//! target is a static-PIE with packed relative relocations, so it loads at
//! a randomised base (ADR 0024's note of 2026-11-12). The files are ELF
//! images written here with the header fields, program headers and dynamic
//! entries the check reads, and no code.

use std::fmt::Write as _;

use rstest::rstest;

use crate::common::workspace::{Finding, Outcome, Workspace, finding};

const MUSL_X64: &str = "x86_64-unknown-linux-musl";
const MUSL_ARM64: &str = "aarch64-unknown-linux-musl";

/// `e_type`: an executable linked at a fixed base.
const ET_EXEC: u16 = 2;
/// `e_type`: a position-independent executable.
const ET_DYN: u16 = 3;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const DT_NEEDED: u64 = 1;
/// A static-PIE's flags entry, which the check does not read.
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DT_RELR: u64 = 36;

/// What a linked ELF executable says about how it loads.
struct Elf {
    kind: u16,
    interpreter: bool,
    /// The dynamic section's entries before its end; `None` for a file
    /// without the section.
    dynamic: Option<Vec<(u64, u64)>>,
}

impl Elf {
    /// What the static musl build links: position-independent, with no
    /// interpreter, no library and packed relocations.
    fn static_pie() -> Self {
        Self {
            kind: ET_DYN,
            interpreter: false,
            dynamic: Some(vec![(DT_FLAGS_1, 0x0800_0001), (DT_RELR, 0x2b8)]),
        }
    }

    /// A 64-bit little-endian image: the file header, the program headers,
    /// then each segment's bytes.
    fn bytes(&self) -> Vec<u8> {
        let mut segments: Vec<(u32, Vec<u8>)> = Vec::new();
        if self.interpreter {
            segments.push((PT_INTERP, b"/lib/ld-musl-x86_64.so.1\0".to_vec()));
        }
        if let Some(entries) = &self.dynamic {
            let mut dynamic = Vec::new();
            for (tag, value) in entries.iter().chain([&(0, 0)]) {
                dynamic.extend(tag.to_le_bytes());
                dynamic.extend(value.to_le_bytes());
            }
            segments.push((PT_DYNAMIC, dynamic));
        }
        let (header_size, program_header_size) = (64_u16, 56_u16);
        let count = u16::try_from(segments.len()).unwrap();

        let mut image = b"\x7fELF\x02\x01\x01".to_vec();
        image.resize(16, 0);
        image.extend(self.kind.to_le_bytes());
        image.extend(62_u16.to_le_bytes()); // e_machine
        image.extend(1_u32.to_le_bytes()); // e_version
        image.extend(0_u64.to_le_bytes()); // e_entry
        image.extend(u64::from(header_size).to_le_bytes()); // e_phoff
        image.extend(0_u64.to_le_bytes()); // e_shoff
        image.extend(0_u32.to_le_bytes()); // e_flags
        image.extend(header_size.to_le_bytes());
        image.extend(program_header_size.to_le_bytes());
        image.extend(count.to_le_bytes());
        image.extend([0; 6]); // no section headers

        let mut offset = u64::from(header_size) + u64::from(program_header_size * count);
        let mut contents = Vec::new();
        for (kind, bytes) in segments {
            let size = bytes.len() as u64;
            image.extend(kind.to_le_bytes());
            image.extend(4_u32.to_le_bytes()); // p_flags
            image.extend(offset.to_le_bytes());
            image.extend(offset.to_le_bytes()); // p_vaddr
            image.extend(offset.to_le_bytes()); // p_paddr
            image.extend(size.to_le_bytes()); // p_filesz
            image.extend(size.to_le_bytes()); // p_memsz
            image.extend(8_u64.to_le_bytes()); // p_align
            offset += size;
            contents.extend(bytes);
        }
        image.extend(contents);
        image
    }
}

/// Writes each Product's executable for `target` and the manifest naming
/// them, as a Release cell's `ci/release/size-manifest.sh` does.
fn write_executables(workspace: &Workspace, target: &str, contents: &[u8]) {
    let mut manifest = "profile = \"ci\"\n".to_owned();
    for product in ["collie", "foxhound"] {
        let path = format!("target/{target}/ci/goodfetch-{product}");
        workspace.write(&path, contents);
        write!(
            manifest,
            "\n[[file]]\nproduct = \"{product}\"\nkind = \"executable\"\ntarget = \"{target}\"\n\
             name = \"goodfetch-{product}\"\npath = \"{path}\"\n",
        )
        .unwrap();
    }
    workspace.write("dist/files.toml", manifest.as_bytes());
}

/// Runs the check as the cell that built for `target` does.
fn static_pie(workspace: &Workspace, target: &str) -> Outcome {
    workspace.xtask(&[
        "static-pie",
        "--target",
        target,
        "--files",
        "dist/files.toml",
    ])
}

/// The finding of `kind` on each Product's executable for `target`.
fn on_both_products(kind: &str, target: &str) -> Vec<Finding> {
    Vec::from(
        ["collie", "foxhound"]
            .map(|product| finding(kind, &format!("{product}/{target}/goodfetch-{product}"))),
    )
}

#[rstest]
fn static_pie_with_packed_relocations_passes(#[values(MUSL_X64, MUSL_ARM64)] target: &str) {
    let workspace = Workspace::from_fixture("empty");
    write_executables(&workspace, target, &Elf::static_pie().bytes());

    let outcome = static_pie(&workspace, target);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// What Zig's `cc` links when rustc asks it for a static-PIE: an executable
/// at a fixed base, with no dynamic section.
#[test]
fn executable_linked_at_a_fixed_base_fails() {
    let workspace = Workspace::from_fixture("empty");
    let fixed = Elf {
        kind: ET_EXEC,
        interpreter: false,
        dynamic: None,
    };
    write_executables(&workspace, MUSL_X64, &fixed.bytes());

    let outcome = static_pie(&workspace, MUSL_X64);

    assert_eq!(outcome.findings(), on_both_products("fixed-base", MUSL_X64));
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::with_an_interpreter(
    Elf { interpreter: true, ..Elf::static_pie() },
    "interpreter",
)]
#[case::needing_a_shared_library(
    Elf { dynamic: Some(vec![(DT_NEEDED, 1), (DT_RELR, 0x2b8)]), ..Elf::static_pie() },
    "shared-library",
)]
#[case::with_relocations_not_packed(
    Elf { dynamic: Some(vec![(DT_FLAGS_1, 0x0800_0001)]), ..Elf::static_pie() },
    "relocations-not-packed",
)]
#[case::with_no_dynamic_section(
    Elf { dynamic: None, ..Elf::static_pie() },
    "relocations-not-packed",
)]
fn position_independent_executable_that_is_no_packed_static_pie_fails(
    #[case] elf: Elf,
    #[case] kind: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    write_executables(&workspace, MUSL_ARM64, &elf.bytes());

    let outcome = static_pie(&workspace, MUSL_ARM64);

    assert_eq!(outcome.findings(), on_both_products(kind, MUSL_ARM64));
    assert_eq!(outcome.code, 1);
}

/// A musl cell whose manifest lacks a Product's executable for its target
/// fails: the check never passes on nothing.
#[test]
fn musl_cell_without_its_executables_fails() {
    let workspace = Workspace::from_fixture("empty");
    write_executables(&workspace, MUSL_X64, &Elf::static_pie().bytes());

    let outcome = static_pie(&workspace, MUSL_ARM64);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("no-executable", &format!("collie/{MUSL_ARM64}")),
            finding("no-executable", &format!("foxhound/{MUSL_ARM64}")),
        ]
    );
    assert_eq!(outcome.code, 1);
}

/// Only the static musl build is held to it: the other targets' executables
/// are not read.
#[rstest]
fn executable_of_another_target_is_not_read(
    #[values(
        "x86_64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc"
    )]
    target: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    write_executables(&workspace, target, b"not an ELF image");

    let outcome = static_pie(&workspace, target);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::no_elf_image(b"not an ELF image".to_vec())]
#[case::cut_short(Elf::static_pie().bytes()[..80].to_vec())]
fn musl_executable_that_cannot_be_read_is_an_error(#[case] contents: Vec<u8>) {
    let workspace = Workspace::from_fixture("empty");
    write_executables(&workspace, MUSL_X64, &contents);

    let outcome = static_pie(&workspace, MUSL_X64);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
}

/// Regression test for `ci/release/cell.sh`'s `zig-cc` / `zig-cxx` wrappers:
/// `aws-lc-sys` passes `--target=x86_64-unknown-linux-musl` (and C/C++ build
/// scripts may pass any of the four `--target` / `-target` forms), which Zig
/// rejects with `UnknownOperatingSystem` unless stripped before delegating to
/// `cargo-zigbuild zig <cmd> -- -g -fno-sanitize=all -fPIC -target <zig_target>`
/// (so static-PIE musl links via `ci/musl/link-cc`, including `btls-sys`, also
/// pass without duplicate `_start` symbols or non-PIC relocations).
#[cfg(unix)]
#[rstest]
#[case::cc("cc", "x86_64-linux-musl", "x86_64-unknown-linux-musl")]
#[case::cxx("c++", "aarch64-linux-musl", "aarch64-unknown-linux-musl")]
fn musl_zig_cc_wrapper_strips_all_target_flag_forms_and_preserves_other_args(
    #[case] subcommand: &str,
    #[case] zig_target: &str,
    #[case] rust_target: &str,
) {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root");
    let cell_sh = repo_root.join("ci/release/cell.sh");
    let temp = tempfile::tempdir().expect("tempdir");

    // Place the stubs under a directory with spaces to verify `printf '%q'`.
    let zig_dir = temp.path().join("zig toolchain dir");
    std::fs::create_dir_all(&zig_dir).expect("create zig dir");
    let stub_cargo_zigbuild = zig_dir.join("cargo-zigbuild");
    let stub_zig = zig_dir.join("zig");
    std::fs::write(
        &stub_cargo_zigbuild,
        "#!/usr/bin/env bash\nprintf 'ZIG_CMD=%s\\n' \"$CARGO_ZIGBUILD_ZIG_COMMAND\"\nprintf 'ZIG_VER=%s\\n' \"$CARGO_ZIGBUILD_ZIG_VERSION\"\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\"; done\n",
    )
    .expect("write stub cargo-zigbuild");
    std::fs::set_permissions(&stub_cargo_zigbuild, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub cargo-zigbuild");

    let wrapper = temp.path().join("zig-wrapper");
    let generate = Command::new("bash")
        .arg(&cell_sh)
        .args(["write-zig-cc-wrapper"])
        .arg(&wrapper)
        .arg(&stub_cargo_zigbuild)
        .arg(&stub_zig)
        .args(["0.17.1", subcommand, zig_target])
        .output()
        .expect("generate zig wrapper");
    assert!(
        generate.status.success(),
        "wrapper generation failed: {}",
        String::from_utf8_lossy(&generate.stderr),
    );
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("chmod wrapper");

    let run = Command::new(&wrapper)
        .args([
            &format!("--target={rust_target}"),
            "-O2",
            &format!("-target={rust_target}"),
            "-I/tmp/dir with spaces",
            "--target",
            rust_target,
            "-DFOO=bar baz",
            "-target",
            rust_target,
            "-c",
            "input.c",
        ])
        .output()
        .expect("run generated wrapper");
    assert!(
        run.status.success(),
        "wrapper invocation failed: {}",
        String::from_utf8_lossy(&run.stderr),
    );
    let received: Vec<&str> = std::str::from_utf8(&run.stdout)
        .expect("utf-8 output")
        .lines()
        .collect();
    let expected_zig_cmd = format!("ZIG_CMD={}", stub_zig.display());
    assert_eq!(
        received,
        vec![
            expected_zig_cmd.as_str(),
            "ZIG_VER=0.17.1",
            "zig",
            subcommand,
            "--",
            "-g",
            "-fno-sanitize=all",
            "-fPIC",
            "-target",
            zig_target,
            "-O2",
            "-I/tmp/dir with spaces",
            "-DFOO=bar baz",
            "-c",
            "input.c",
        ]
    );

    // Stripping every argument must still succeed cleanly under `set -u`.
    let empty_run = Command::new(&wrapper)
        .args([&format!("--target={rust_target}")])
        .output()
        .expect("run wrapper with only target flag");
    assert!(
        empty_run.status.success(),
        "wrapper with only target flag failed: {}",
        String::from_utf8_lossy(&empty_run.stderr),
    );
    let empty_received: Vec<&str> = std::str::from_utf8(&empty_run.stdout)
        .expect("utf-8 output")
        .lines()
        .collect();
    assert_eq!(
        empty_received,
        vec![
            expected_zig_cmd.as_str(),
            "ZIG_VER=0.17.1",
            "zig",
            subcommand,
            "--",
            "-g",
            "-fno-sanitize=all",
            "-fPIC",
            "-target",
            zig_target,
        ]
    );
}

#[cfg(unix)]
fn write_executable(path: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, script).expect("write executable script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod executable");
}

/// Regression tests for `ci/musl/cargo`'s `rustup` / `GOODFETCH_REAL_CARGO`
/// validation: a stub/foreign `rustup` outputting non-executable text (e.g.
/// `"another version"`) or empty output must neither poison `RUSTUP_TOOLCHAIN`
/// nor become `real_cargo`, and a self-referential `GOODFETCH_REAL_CARGO`
/// pointing at `ci/musl/cargo` must fall back to the real `cargo` binary
/// without recursing.
#[cfg(unix)]
#[rstest]
#[case::fake_rustup_bogus_text("printf 'another version\\n'", false)]
#[case::fake_rustup_empty("if [[ \"$1\" == show ]]; then printf 'bogus-toolchain\\n'; fi", false)]
#[case::self_loop_goodfetch_real_cargo("exit 1", true)]
fn musl_cargo_validates_real_cargo_and_rustup_before_exporting_toolchain(
    #[case] rustup_body: &str,
    #[case] set_self_loop_env: bool,
) {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root");
    let musl_cargo = repo_root.join("ci/musl/cargo");
    let temp = tempfile::tempdir().expect("tempdir");

    let stub_bin = temp.path().join("bin");
    let stub_rustup = stub_bin.join("rustup");
    write_executable(
        &stub_rustup,
        &format!("#!/usr/bin/env bash\n{rustup_body}\n"),
    );

    let stub_real_cargo = stub_bin.join("cargo");
    write_executable(
        &stub_real_cargo,
        "#!/usr/bin/env bash\nprintf 'CARGO=%s\\n' \"${CARGO:-}\"\nprintf 'RUSTUP_TOOLCHAIN=%s\\n' \"${RUSTUP_TOOLCHAIN:-}\"\nfor arg in \"$@\"; do printf 'ARG=%s\\n' \"$arg\"; done\n",
    );

    // Keep system utilities (`dirname`, `tr`, etc.) reachable after our stub bin.
    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_env = format!("{}:{system_path}", stub_bin.display());

    let mut cmd = Command::new(&musl_cargo);
    cmd.args(["metadata", "--no-deps"])
        .env("PATH", path_env)
        .env("HOME", temp.path())
        .env("CARGO_HOME", temp.path().join("cargo-home"))
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("GOODFETCH_REAL_CARGO");
    if set_self_loop_env {
        cmd.env("GOODFETCH_REAL_CARGO", &musl_cargo);
    }

    let output = cmd.output().expect("run ci/musl/cargo metadata");
    assert!(
        output.status.success(),
        "ci/musl/cargo failed (status {:?}): stdout={:?} stderr={:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .expect("utf-8 output")
        .lines()
        .collect();
    assert_eq!(
        lines,
        vec![
            format!("CARGO={}", stub_real_cargo.display()).as_str(),
            "RUSTUP_TOOLCHAIN=",
            "ARG=metadata",
            "ARG=--no-deps",
        ]
    );
}

/// Regression test for `ci/musl/cargo install`: `cargo install` targeting
/// `*-linux-musl` must route through `cargo-zigbuild install` with the musl
/// static-PIE linker env configured, rather than falling through to host
/// `cargo` (which lacks a `*-linux-musl-gcc` linker).
#[cfg(unix)]
#[test]
fn musl_cargo_routes_install_through_cargo_zigbuild() {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root");
    let musl_cargo = repo_root.join("ci/musl/cargo");
    let toolchain_sh = repo_root.join("ci/musl/toolchain.sh");
    let expected_linker = repo_root.join("ci/musl/link-cc");
    let temp = tempfile::tempdir().expect("tempdir");

    let xdg_data_home = temp.path().join("xdg-data");
    let tc_probe = Command::new("bash")
        .args([
            "-c",
            "source \"$1\" && printf '%s' \"$musl_toolchain\"",
            "_",
            toolchain_sh.to_str().expect("utf-8 path"),
        ])
        .env("XDG_DATA_HOME", &xdg_data_home)
        .output()
        .expect("probe musl_toolchain");
    assert!(tc_probe.status.success(), "toolchain.sh failed");
    let musl_toolchain = PathBuf::from(String::from_utf8(tc_probe.stdout).expect("utf-8"));

    let stub_zigbuild = musl_toolchain.join("bin/cargo-zigbuild");
    let stub_zig = musl_toolchain.join("zig/zig");
    write_executable(
        &stub_zigbuild,
        "#!/usr/bin/env bash\nprintf 'ZIG=%s\\n' \"${CARGO_ZIGBUILD_ZIG_PATH:-}\"\nprintf 'LINK_TARGET=%s\\n' \"${GOODFETCH_MUSL_LINK_TARGET:-}\"\nprintf 'LINKER=%s\\n' \"${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-}\"\nfor arg in \"$@\"; do printf 'ARG=%s\\n' \"$arg\"; done\n",
    );
    write_executable(&stub_zig, "#!/usr/bin/env bash\nexit 0\n");

    let stub_bin = temp.path().join("bin");
    let stub_real_cargo = stub_bin.join("cargo");
    write_executable(
        &stub_real_cargo,
        "#!/usr/bin/env bash\necho 'error: install must not bypass cargo-zigbuild' >&2\nexit 99\n",
    );

    let output = Command::new(&musl_cargo)
        .args([
            "--color=never",
            "install",
            "--locked",
            "--offline",
            "--target",
            MUSL_X64,
            "--path",
            ".",
        ])
        .env("XDG_DATA_HOME", &xdg_data_home)
        .env("GOODFETCH_REAL_CARGO", &stub_real_cargo)
        .output()
        .expect("run ci/musl/cargo install");
    assert!(
        output.status.success(),
        "ci/musl/cargo install failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .expect("utf-8 output")
        .lines()
        .collect();
    assert_eq!(
        lines,
        vec![
            format!("ZIG={}", stub_zig.display()).as_str(),
            format!("LINK_TARGET={MUSL_X64}").as_str(),
            format!("LINKER={}", expected_linker.display()).as_str(),
            "ARG=install",
            "ARG=--color=never",
            "ARG=--locked",
            "ARG=--offline",
            "ARG=--target",
            format!("ARG={MUSL_X64}").as_str(),
            "ARG=--path",
            "ARG=.",
        ]
    );
}

/// Regression test for `ci/release/cell.sh rust`: Stage 1 prebuilds
/// `goodfetch-plugin-sink-mongodb` into `target/$target/ci-test/` after
/// `cargo nextest archive`, so Stage 2 `rust` must export
/// `GOODFETCH_SINK_PROCESS_DIR` (converted via `cygpath -w` on Windows
/// `MINGW*/MSYS*/CYGWIN*`) so extracted test binaries find the prebuilt sink
/// through `default_search_dirs()` without falling back to a cold `cargo build`.
#[cfg(unix)]
#[rstest]
#[case::unix("linux-x64-gnu", "x86_64-unknown-linux-gnu", false)]
#[case::windows("windows-x64", "x86_64-pc-windows-msvc", true)]
fn cell_sh_rust_exports_goodfetch_sink_process_dir(
    #[case] cell: &str,
    #[case] target: &str,
    #[case] simulate_windows: bool,
) {
    use std::path::Path;
    use std::process::Command;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root");
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_root = std::fs::canonicalize(temp.path()).expect("canonicalize tempdir");

    let fake_cell_sh = fake_root.join("ci/release/cell.sh");
    std::fs::create_dir_all(fake_cell_sh.parent().expect("cell.sh parent"))
        .expect("create ci/release dir");
    std::fs::copy(repo_root.join("ci/release/cell.sh"), &fake_cell_sh).expect("copy cell.sh");

    write_executable(
        &fake_root.join("ci/order-seed.sh"),
        "#!/usr/bin/env bash\nprintf '12345\\n'\n",
    );
    if simulate_windows {
        write_executable(
            &fake_root.join("ci/host/msvc-path.sh"),
            "ensure_windows_msvc_path() { :; }\n",
        );
    }

    let ci_test_dir = fake_root.join(format!("target/{target}/ci-test"));
    std::fs::create_dir_all(&ci_test_dir).expect("create target/<target>/ci-test");
    std::fs::create_dir_all(fake_root.join("target/release-suite"))
        .expect("create target/release-suite");
    std::fs::write(
        fake_root.join("target/release-suite/quarantine.json"),
        r#"{"nextest":[]}"#,
    )
    .expect("write quarantine.json");

    let stub_bin = fake_root.join("stub-bin");
    write_executable(
        &stub_bin.join("cargo"),
        "#!/usr/bin/env bash\nprintf 'SINK_DIR=%s\\n' \"${GOODFETCH_SINK_PROCESS_DIR:-}\"\n",
    );
    if simulate_windows {
        write_executable(
            &stub_bin.join("uname"),
            "#!/usr/bin/env bash\nprintf 'MINGW64_NT-10.0\\n'\n",
        );
        write_executable(
            &stub_bin.join("cygpath"),
            "#!/usr/bin/env bash\nif [[ \"$1\" == \"-w\" ]]; then\n  printf 'WIN_W:%s\\n' \"$2\"\nelif [[ \"$1\" == \"-m\" ]]; then\n  printf 'WIN_M:%s\\n' \"$2\"\nelse\n  printf '%s\\n' \"$2\"\nfi\n",
        );
    }

    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_env = format!("{}:{system_path}", stub_bin.display());

    let output = Command::new("bash")
        .arg(&fake_cell_sh)
        .arg("rust")
        .env("PATH", path_env)
        .env("CELL", cell)
        .env("TARGET", target)
        .env("GOODFETCH_SKIP_DOCTESTS", "1")
        .env_remove("GOODFETCH_SINK_PROCESS_DIR")
        .output()
        .expect("run ci/release/cell.sh rust");
    assert!(
        output.status.success(),
        "cell.sh rust failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let sink_line = std::str::from_utf8(&output.stdout)
        .expect("utf-8 stdout")
        .lines()
        .find(|line| line.starts_with("SINK_DIR="))
        .expect("stub cargo prints SINK_DIR");
    let expected = if simulate_windows {
        format!("SINK_DIR=WIN_W:{}", ci_test_dir.display())
    } else {
        format!("SINK_DIR={}", ci_test_dir.display())
    };
    assert_eq!(sink_line, expected);
}
