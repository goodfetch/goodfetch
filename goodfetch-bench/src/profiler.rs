//! Optional on-demand Flame Graph capture (`--profile`) using `samply` or the
//! host platform profiler (`perf` on Linux, `xctrace` on macOS) without bash or
//! POSIX shell assumptions (spec #4142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness invoking samply or platform profilers (STYLE.md)"
)]

use std::path::Path;
use std::process::{Command, Stdio};

use crate::schema::{ProfileArtifact, ProfileStatus};

/// Captures an on-demand CPU/off-CPU Flame Graph profile for `worker_program`
/// + `worker_args`, writing the persistent profile artifact under `output_dir`.
///
/// Prefers cross-platform `samply record --save-only`, falling back to native
/// platform profilers (`perf record` on Linux, `xcrun xctrace` on macOS) when
/// `samply` is absent, and reporting an honest [`ProfileStatus::Unavailable`]
/// artifact without panicking if no profiler is installed or the kernel denies
/// perf events.
#[must_use]
pub fn capture_profile(
    brick_id: &str,
    worker_program: &Path,
    worker_args: &[String],
    output_dir: &Path,
) -> ProfileArtifact {
    if let Err(err) = std::fs::create_dir_all(output_dir) {
        return ProfileArtifact {
            profiler: "samply".to_owned(),
            outcome: ProfileStatus::Unavailable {
                detail: format!(
                    "failed to create profile output directory `{}`: {err}",
                    output_dir.display()
                ),
            },
        };
    }

    let safe_name = brick_id.replace('/', "_");
    if probe_binary("samply", &["--version"]) {
        let out_path = output_dir.join(format!("{safe_name}.profile.json.gz"));
        return run_profiler_command(
            "samply",
            &out_path,
            Command::new("samply")
                .args(["record", "--save-only", "-o"])
                .arg(&out_path)
                .arg("--")
                .arg(worker_program)
                .args(worker_args),
        );
    }

    capture_platform_fallback(&safe_name, worker_program, worker_args, output_dir)
}

fn capture_platform_fallback(
    safe_name: &str,
    worker_program: &Path,
    worker_args: &[String],
    output_dir: &Path,
) -> ProfileArtifact {
    #[cfg(target_os = "linux")]
    {
        if probe_binary("perf", &["--version"]) {
            let out_path = output_dir.join(format!("{safe_name}.perf.data"));
            return run_profiler_command(
                "perf",
                &out_path,
                Command::new("perf")
                    .args(["record", "-g", "-o"])
                    .arg(&out_path)
                    .arg("--")
                    .arg(worker_program)
                    .args(worker_args),
            );
        }
    }

    #[cfg(target_os = "macos")]
    {
        if probe_binary("xcrun", &["xctrace", "version"]) {
            let out_path = output_dir.join(format!("{safe_name}.trace"));
            return run_profiler_command(
                "xctrace",
                &out_path,
                Command::new("xcrun")
                    .args([
                        "xctrace",
                        "record",
                        "--template",
                        "Time Profiler",
                        "--output",
                    ])
                    .arg(&out_path)
                    .arg("--launch")
                    .arg("--")
                    .arg(worker_program)
                    .args(worker_args),
            );
        }
    }

    let _ = (safe_name, worker_program, worker_args, output_dir);
    ProfileArtifact {
        profiler: "samply".to_owned(),
        outcome: ProfileStatus::Unavailable {
            detail: format!(
                "neither `samply` nor a native platform profiler is installed on {} PATH",
                std::env::consts::OS
            ),
        },
    }
}

fn run_profiler_command(
    profiler_name: &str,
    out_path: &Path,
    cmd: &mut Command,
) -> ProfileArtifact {
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();

    match status {
        Ok(out) if out.status.success() && out_path.exists() => ProfileArtifact {
            profiler: profiler_name.to_owned(),
            outcome: ProfileStatus::Captured {
                path: out_path.display().to_string(),
            },
        },
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("profiler exited non-zero without producing output")
                .to_owned();
            ProfileArtifact {
                profiler: profiler_name.to_owned(),
                outcome: ProfileStatus::Unavailable { detail },
            }
        }
        Err(err) => ProfileArtifact {
            profiler: profiler_name.to_owned(),
            outcome: ProfileStatus::Unavailable {
                detail: err.to_string(),
            },
        },
    }
}

fn probe_binary(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
