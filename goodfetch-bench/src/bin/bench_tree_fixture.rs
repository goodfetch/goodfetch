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

use std::io::{BufRead as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureMode {
    Parent,
    Child,
    Warm,
    WarmWorker,
    #[cfg(unix)]
    SessionGroup,
}

#[derive(Debug)]
struct Args {
    mode: FixtureMode,
    new_pgroup: bool,
    leak_child: bool,
    pid_file: Option<PathBuf>,
    alloc_mib: usize,
    cpu_ms: u64,
    hold_ms: u64,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut mode = FixtureMode::Parent;
        let mut new_pgroup = false;
        let mut leak_child = false;
        let mut pid_file = None;
        let mut alloc_mib = 4usize;
        let mut cpu_ms = 50u64;
        let mut hold_ms = 200u64;

        let mut iter = std::env::args().skip(1);
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "--child" => mode = FixtureMode::Child,
                #[cfg(unix)]
                "--session-pgroup" => mode = FixtureMode::SessionGroup,
                #[cfg(unix)]
                "--warm" if mode == FixtureMode::SessionGroup => {}
                "--warm" => mode = FixtureMode::Warm,
                "--warm-worker" => mode = FixtureMode::WarmWorker,
                "--new-pgroup" => new_pgroup = true,
                "--leak-child" => leak_child = true,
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
            mode,
            new_pgroup,
            leak_child,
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

fn spawn_fixture_child(
    exe: &std::path::Path,
    alloc_mib: usize,
    cpu_ms: u64,
    hold_ms: u64,
    new_pgroup: bool,
) -> Result<std::process::Child, std::io::Error> {
    let mut cmd = Command::new(exe);
    cmd.arg("--child")
        .arg("--alloc-mib")
        .arg(alloc_mib.to_string())
        .arg("--cpu-ms")
        .arg(cpu_ms.to_string())
        .arg("--hold-ms")
        .arg(hold_ms.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    if new_pgroup {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = new_pgroup;
    cmd.spawn()
}

fn handle_warm_run(
    exe: &std::path::Path,
    args: &Args,
    msg: &serde_json::Value,
    leaked_children: &mut Vec<std::process::Child>,
    resident: &mut Vec<u8>,
) -> Result<serde_json::Value, ExitCode> {
    let id = msg
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let extra = msg
        .get("spec")
        .and_then(|s| s.get("extra"))
        .and_then(serde_json::Value::as_object);
    let alloc_mib = extra
        .and_then(|e| e.get("child_alloc_mib"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(args.alloc_mib);
    let cpu_ms = extra
        .and_then(|e| e.get("child_cpu_ms"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(args.cpu_ms);
    let hold_ms = extra
        .and_then(|e| e.get("child_hold_ms"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(args.hold_ms);
    let new_pgroup = extra
        .and_then(|e| e.get("child_new_pgroup"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(args.new_pgroup);
    let leak_child = extra
        .and_then(|e| e.get("leak_child"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(args.leak_child);
    let pid_file = extra
        .and_then(|e| e.get("pid_file"))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .or_else(|| args.pid_file.clone());

    let started = Instant::now();
    if args.mode == FixtureMode::WarmWorker {
        if let Some(path) = pid_file {
            std::fs::write(path, format!("{}\n", std::process::id()))
                .map_err(|_| ExitCode::from(5))?;
        }
        *resident = allocate_and_touch(alloc_mib);
        std::hint::black_box(burn_cpu(cpu_ms));
        std::thread::sleep(Duration::from_millis(hold_ms));
    } else {
        let Ok(mut child) = spawn_fixture_child(exe, alloc_mib, cpu_ms, hold_ms, new_pgroup) else {
            return Err(ExitCode::from(4));
        };
        if let Some(path) = pid_file {
            let _ = std::fs::write(path, format!("{}\n", child.id()));
        }
        if leak_child {
            // Let child touch memory and settle, then return done while child stays alive.
            std::thread::sleep(Duration::from_millis(120));
            leaked_children.push(child);
        } else {
            let _ = child.wait();
        }
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(serde_json::json!({
        "type": "done",
        "id": id,
        "result": {
            "ok": true,
            "pages_fetched": 1,
            "items": [],
            "browser_launched": false,
            "elapsed_ms": elapsed_ms,
        }
    }))
}

fn run_warm_loop(args: &Args) -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(3);
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let ready = serde_json::json!({
        "type": "ready",
        "protocol": 1,
        "pid": std::process::id(),
    });
    if writeln!(stdout, "{ready}").is_err() || stdout.flush().is_err() {
        return ExitCode::from(7);
    }

    let mut leaked_children: Vec<std::process::Child> = Vec::new();
    let mut resident = Vec::new();
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        match msg.get("type").and_then(serde_json::Value::as_str) {
            Some("quit") => {
                // Intentionally drop handles without killing leaked children so
                // the harness must detect surviving descendants and terminate them.
                std::mem::forget(leaked_children);
                return ExitCode::SUCCESS;
            }
            Some("run") => {
                match handle_warm_run(&exe, args, &msg, &mut leaked_children, &mut resident) {
                    Ok(done) => {
                        if writeln!(stdout, "{done}").is_err() || stdout.flush().is_err() {
                            return ExitCode::from(8);
                        }
                    }
                    Err(code) => return code,
                }
            }
            _ => {}
        }
    }
    std::mem::forget(leaked_children);
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let Ok(args) = Args::parse() else {
        return ExitCode::from(2);
    };

    #[cfg(unix)]
    if args.mode == FixtureMode::SessionGroup {
        use std::os::unix::process::CommandExt as _;
        // The worker owns the protocol pipes from ready through quit. Its parent
        // stays in the original group and reaps it before the session closes.
        let Ok(exe) = std::env::current_exe() else {
            return ExitCode::from(3);
        };
        return match Command::new(exe)
            .arg("--warm-worker")
            .process_group(0)
            .status()
        {
            Ok(status) if status.success() => ExitCode::SUCCESS,
            _ => ExitCode::from(4),
        };
    }

    if matches!(args.mode, FixtureMode::Warm | FixtureMode::WarmWorker) {
        return run_warm_loop(&args);
    }

    if args.mode == FixtureMode::Child {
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
    let Ok(mut child) = spawn_fixture_child(
        &exe,
        args.alloc_mib,
        args.cpu_ms,
        args.hold_ms,
        args.new_pgroup,
    ) else {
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
