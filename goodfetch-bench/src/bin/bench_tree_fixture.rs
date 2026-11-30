//! Cross-platform parent-and-child workload fixture used by `HostBackend`
//! integration tests on Linux, macOS, and Windows (#4151).
//!
//! Spawns a real child process, touches a configurable amount of anonymous
//! memory, burns measurable CPU cycles, records the child's PID to a file when
//! `--pid-file` is passed, and holds the child alive for `--hold-ms` so tests
//! can verify external whole-tree accounting and zero-orphan atomic teardown.
#![expect(
    clippy::disallowed_methods,
    reason = "standalone test fixture executable using blocking std::fs, std::process, std::thread::sleep, and Instant (STYLE.md)"
)]

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Args {
    child: bool,
    pid_file: Option<PathBuf>,
    alloc_mib: usize,
    cpu_ms: u64,
    hold_ms: u64,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut child = false;
        let mut pid_file = None;
        let mut alloc_mib = 4usize;
        let mut cpu_ms = 50u64;
        let mut hold_ms = 200u64;

        let mut iter = std::env::args().skip(1);
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "--child" => child = true,
                "--pid-file" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "missing value for --pid-file".to_owned())?;
                    pid_file = Some(PathBuf::from(value));
                }
                "--alloc-mib" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "missing value for --alloc-mib".to_owned())?;
                    alloc_mib = value
                        .parse()
                        .map_err(|_| format!("invalid --alloc-mib `{value}`"))?;
                }
                "--cpu-ms" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "missing value for --cpu-ms".to_owned())?;
                    cpu_ms = value
                        .parse()
                        .map_err(|_| format!("invalid --cpu-ms `{value}`"))?;
                }
                "--hold-ms" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "missing value for --hold-ms".to_owned())?;
                    hold_ms = value
                        .parse()
                        .map_err(|_| format!("invalid --hold-ms `{value}`"))?;
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        Ok(Self {
            child,
            pid_file,
            alloc_mib,
            cpu_ms,
            hold_ms,
        })
    }
}

/// Allocates and touches `mib` MiB of private anonymous memory so the OS faults
/// every page in and counts it in resident/physical memory accounting.
fn allocate_and_touch(mib: usize) -> Vec<u8> {
    let bytes = mib.saturating_mul(1024 * 1024);
    let mut buffer = vec![0u8; bytes];
    let mut offset = 0usize;
    while offset < buffer.len() {
        buffer[offset] = u8::try_from((offset / 4096) & 0xFF).unwrap_or(1);
        offset += 4096;
    }
    std::hint::black_box(&buffer);
    buffer
}

/// Burns measurable user-space CPU cycles for `cpu_ms` milliseconds.
fn burn_cpu(cpu_ms: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_millis(cpu_ms);
    let mut acc: u64 = 0x9E37_79B9_7F4A_7C15;
    while Instant::now() < deadline {
        for _ in 0..4096 {
            acc = acc
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
        }
        std::hint::black_box(acc);
    }
    acc
}

fn main() -> ExitCode {
    let Ok(args) = Args::parse() else {
        return ExitCode::from(2);
    };

    if args.child {
        let buffer = allocate_and_touch(args.alloc_mib);
        let checksum = burn_cpu(args.cpu_ms);
        if args.hold_ms > 0 {
            std::thread::sleep(Duration::from_millis(args.hold_ms));
        }
        std::hint::black_box((buffer.len(), checksum));
        return ExitCode::SUCCESS;
    }

    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(3);
    };
    let Ok(mut child) = Command::new(exe)
        .arg("--child")
        .arg("--alloc-mib")
        .arg(args.alloc_mib.to_string())
        .arg("--cpu-ms")
        .arg(args.cpu_ms.to_string())
        .arg("--hold-ms")
        .arg(args.hold_ms.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ExitCode::from(4);
    };

    if let Some(pid_file) = &args.pid_file {
        let pid_text = format!("{}\n", child.id());
        if std::fs::write(pid_file, pid_text).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return ExitCode::from(5);
        }
    }

    let parent_buf = allocate_and_touch(args.alloc_mib.min(2));
    let parent_sum = burn_cpu(args.cpu_ms / 2);
    std::hint::black_box((parent_buf.len(), parent_sum));

    match child.wait() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        _ => ExitCode::from(6),
    }
}
