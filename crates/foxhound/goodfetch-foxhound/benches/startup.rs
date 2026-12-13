//! The startup of Foxhound's executable (ADRs 0071 and 0094), under
//! gungraun's Callgrind: an Attached engine over stdio answering `hello` and
//! exiting at the end of its input, `engine info` on the choice `engine:
//! "auto"` makes, its Daemon probe counted, and `goodfetch-foxhound
//! --version`. The probe, which reads the home's Daemon runtime file, is
//! the one the Rust SDK's `EngineChoice::Auto` runs before it links its
//! engine (ADR 0098).
//!
//! The Attached engine runs in gungraun's sandbox, on a Goodfetch home the
//! benchmark's setup makes there. Its user configuration gives the engine one
//! worker thread and one blocking thread (`governor.worker_threads` and
//! `governor.blocking_threads`) and an hour between the Resource governor's
//! samples (`governor.sample_interval`). As it starts, the engine hands the
//! sandbox probe's fork, the governor's first sample and the reads of its
//! input to blocking threads. On two workers and four blocking threads, the
//! defaults then, how much of that work ran before the end of its input
//! stopped the engine depended on timing, and Callgrind counts the probe's
//! forked child as a process of its own, so the count spread 13.74% across 20
//! runs (#2752).
//! On one blocking thread that work runs one piece at a time, and with an
//! hour between samples a slow run takes no second sample. A home of its own
//! also keeps the run off the user's Goodfetch home, whose list of installed
//! executables, which the engine reads and rewrites as it starts, every
//! executable run on the machine changes.
//!
//! On one thread of each kind, 2 of 20 runs still stood out, the spread
//! 1.63% (#2752). In one, the engine's last two threads ran their exit, each
//! about 40,000 instructions of mimalloc's teardown under glibc's
//! `__nptl_deallocate_tsd`, before the process ended, which on other runs
//! they do not reach. Callgrind leaves that function out with
//! `--toggle-collect`, which also starts every thread with counting off, and
//! gungraun passes its toggles after every other option, so
//! `--collect-atstart=yes` cannot turn it back on. Counting is turned on in
//! the functions that hold all of a thread's work instead: the loader's
//! `_dl_start` and `_dl_init`, then `__libc_start_main*` on the main thread,
//! and `start_thread` on each other thread, where `__nptl_deallocate_tsd`
//! turns it off again. Only the loader's entry, about 40 instructions, goes
//! uncounted. The spread fell to 0.02% across 20 runs of one build.
//!
//! Per ADR 0140's note of 2026-12-09, `version` collects inside `main`
//! (`--toggle-collect=main`) in its own `startup_code` gungraun group so
//! glibc ELF PIE dynamic-loader relocation (`_dl_relocate_object`) is
//! excluded from its Callgrind `Ir` and `xtask perf` admits it fresh without
//! comparing it against `5d900125ec`'s untoggled `startup::version` figure.
//! Dynamic-loader PIE relocation cost on glibc bench binaries is covered
//! instead by the shipped musl `DT_RELR` 10 ms hyperfine startup SLO
//! (`just targets`) and ADR 0057 binary size budgets. The multi-threaded
//! engine benchmarks (`attached_engine_answers_hello`, `engine_info_on_auto`)
//! stay in `startup` with `_dl_start` and `_dl_init` enabled so their
//! existing Callgrind counting window and low spread are preserved.
//! In the other, the probe forked early: the forked child's count starts
//! from Callgrind's counts of every thread at the fork, so an early fork
//! counts fewer instructions. No Callgrind option leaves those inherited
//! counts out; a fork early by 160,000 instructions came once in more
//! than 80 runs, the other early ones by under 30,000.

use std::path::{Path, PathBuf};

use goodfetch_protocol::formats::USER_CONFIGURATION;
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_client::HomeLayout;
use gungraun::prelude::*;
use gungraun::{Callgrind, Sandbox, Stdin, Stdio};

/// Foxhound's `hello`, then the end of input.
const HELLO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/benches/fixtures/hello.jsonl");

/// The Attached engine's Goodfetch home, in gungraun's sandbox.
const HOME: &str = "home";

/// Environment variable through which `xtask perf` supplies an isolated
/// production-only `--profile bench --features executable` Foxhound binary
/// (free of `[dev-dependencies]` feature unification, #4437).
const STARTUP_BIN_ENV: &str = "GOODFETCH_PERF_STARTUP_FOXHOUND_BIN";

/// Resolves the Foxhound executable for all startup benchmarks: prefers the
/// isolated `--profile bench --features executable` binary supplied by
/// `xtask perf` via [`STARTUP_BIN_ENV`], falling back to
/// `CARGO_BIN_EXE_goodfetch-foxhound` only when unset (for standalone local
/// `cargo bench`, #4437).
#[expect(
    clippy::disallowed_methods,
    reason = "startup benchmark driver reads its xtask-supplied isolated binary path from the environment (ADR 0059, #4437)"
)]
fn startup_executable() -> PathBuf {
    match std::env::var_os(STARTUP_BIN_ENV) {
        Some(path) => {
            assert!(
                !path.is_empty(),
                "{STARTUP_BIN_ENV} is set but empty; pass an absolute path or unset it"
            );
            PathBuf::from(path)
        }
        None => PathBuf::from(env!("CARGO_BIN_EXE_goodfetch-foxhound")),
    }
}

/// Makes [`HOME`] in the sandbox, whose user configuration gives the engine
/// one thread of each kind and an hour between the governor's samples.
#[expect(
    clippy::disallowed_methods,
    reason = "a benchmark's setup writes its home before the measured run, on no async worker"
)]
fn pinned_home() {
    let layout = HomeLayout::of(Path::new(HOME));
    std::fs::create_dir_all(layout.per_major()).expect("invariant: the sandbox takes a folder");
    let configuration = format!(
        "version = \"{}\"\n\n[settings.governor]\nworker_threads = 1\nblocking_threads = 1\nsample_interval = 3600000\n",
        USER_CONFIGURATION.version
    );
    std::fs::write(layout.user_configuration(), configuration)
        .expect("invariant: the sandbox takes a file");
}

/// Shared Callgrind options for engine-starting startup benchmarks.
///
/// Counts from `_dl_start` / `_dl_init` through `__libc_start_main*` and
/// worker `start_thread` while leaving racy `__nptl_deallocate_tsd` teardown
/// uncounted (#2752).
fn engine_bench_config() -> BinaryBenchmarkConfig {
    let mut config = BinaryBenchmarkConfig::default();
    config
        .sandbox(Sandbox::new(true))
        .tool(Callgrind::with_args([
            "--toggle-collect=_dl_start",
            "--toggle-collect=_dl_init",
            "--toggle-collect=__libc_start_main*",
            "--toggle-collect=start_thread",
            "--toggle-collect=__nptl_deallocate_tsd",
        ]));
    config
}

#[binary_benchmark(
    setup = pinned_home(),
    config = engine_bench_config()
)]
fn attached_engine_answers_hello() -> gungraun::Command {
    gungraun::Command::new(startup_executable())
        .arg("attached-engine")
        .env(HOME_VARIABLE, HOME)
        .stdin(Stdin::from(Stdio::File(HELLO.into())))
        .build()
}

// `engine info` with no `--daemon` or `--attached`, the choice `engine:
// "auto"` makes: the Daemon probe reads the home's runtime file, finds no
// Daemon running, and the call runs on an Attached engine in the command's
// own process. gungraun's attribute takes no doc comment.
#[binary_benchmark(
    setup = pinned_home(),
    config = engine_bench_config()
)]
fn engine_info_on_auto() -> gungraun::Command {
    gungraun::Command::new(startup_executable())
        .args(["engine", "info", "--json"])
        .env(HOME_VARIABLE, HOME)
        .build()
}

#[binary_benchmark(
    setup = pinned_home(),
    config = BinaryBenchmarkConfig::default()
        .sandbox(Sandbox::new(true))
        .tool(Callgrind::with_args(["--toggle-collect=main"]))
)]
fn version() -> gungraun::Command {
    gungraun::Command::new(startup_executable())
        .arg("--version")
        .env(HOME_VARIABLE, HOME)
        .build()
}

binary_benchmark_group!(
    name = startup,
    benchmarks = [attached_engine_answers_hello, engine_info_on_auto]
);

binary_benchmark_group!(name = startup_code, benchmarks = [version]);

main!(binary_benchmark_groups = [startup, startup_code]);
