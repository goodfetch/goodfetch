//! Optional on-demand Flame Graph capture (`--profile`) using `samply` or the
//! host platform profiler without bash or POSIX assumptions (spec #4142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness invoking samply or platform profilers (STYLE.md)"
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::schema::ProfileArtifact;

/// Captures an on-demand CPU/off-CPU Flame Graph profile for `worker_program`
/// + `worker_args`, writing the profile artifact under `output_dir`.
///
/// Prefers cross-platform `samply record --save-only`; reports an honest
/// `unavailable` artifact without panicking if no profiler is installed or the
/// kernel denies perf events.
#[must_use]
pub fn capture_profile(
    brick_id: &str,
    worker_program: &Path,
    worker_args: &[String],
    output_dir: &Path,
) -> ProfileArtifact {
    let safe_name = brick_id.replace('/', "_");
    let out_path: PathBuf = output_dir.join(format!("{safe_name}.profile.json.gz"));

    if probe_samply() {
        let status = Command::new("samply")
            .args(["record", "--save-only", "-o"])
            .arg(&out_path)
            .arg("--")
            .arg(worker_program)
            .args(worker_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();

        match status {
            Ok(out) if out.status.success() && out_path.exists() => {
                return ProfileArtifact {
                    profiler: "samply".to_owned(),
                    status: "captured".to_owned(),
                    path: Some(out_path.display().to_string()),
                    detail: None,
                };
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr
                    .lines()
                    .next()
                    .unwrap_or("samply exited non-zero")
                    .trim()
                    .to_owned();
                return ProfileArtifact {
                    profiler: "samply".to_owned(),
                    status: "unavailable".to_owned(),
                    path: None,
                    detail: Some(detail),
                };
            }
            Err(err) => {
                return ProfileArtifact {
                    profiler: "samply".to_owned(),
                    status: "unavailable".to_owned(),
                    path: None,
                    detail: Some(err.to_string()),
                };
            }
        }
    }

    ProfileArtifact {
        profiler: "samply".to_owned(),
        status: "unavailable".to_owned(),
        path: None,
        detail: Some(
            "samply is not installed on PATH; install samply to capture cross-platform Flame Graphs"
                .to_owned(),
        ),
    }
}

fn probe_samply() -> bool {
    Command::new("samply")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
