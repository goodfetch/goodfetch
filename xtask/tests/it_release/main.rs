//! Seam A: `xtask`'s command line, run against fixture workspaces copied into
//! a temporary folder per test (spec #130, Testing Decisions).
#![expect(
    clippy::disallowed_methods,
    reason = "the harness copies fixtures with blocking std::fs and runs xtask as a process; it is no async crate"
)]

#[path = "../common/mod.rs"]
mod common;

mod browser_releases;
mod chromium_expectations;
mod chromium_gate;
mod chromium_package;
mod chromium_protocol;
mod chromium_regenerate;
mod chromium_surfaces;
#[cfg(unix)]
mod cross_compile;
mod deploy_templates;
mod fuzz_nightly;
mod image_pins;
mod kennel_manifest;
mod lazyfs_build;
mod notices;
mod os_services;
mod perf;
mod perf_ceilings;
mod perf_drift;
#[cfg(unix)]
mod perf_reference;
#[cfg(unix)]
mod perf_run;
mod perf_script;
#[cfg(unix)]
mod pgo;
mod plugin_index_workflows;
mod release;
mod release_assets;
mod release_benchmark;
mod release_build;
mod release_ceilings;
mod release_clean_up_pin;
mod release_cloud_run;
mod release_deploy_smoke;
mod release_digests;
#[cfg(unix)]
mod release_line;
mod release_nightly;
mod release_oci_helm;
mod release_package;
mod release_private_fuzz;
mod release_publish;
mod release_python_index;
mod release_rehearsal;
mod release_signing;
mod release_size_ci;
mod release_suite;
mod release_v8;
mod release_workflow;
mod rss;
mod runtimes;
mod seccomp;
mod semver_checks;
mod size;
mod skew_jobs;
mod skew_script;
mod static_pie;
mod targets;
mod tlc;
mod watchlist;

/// Resolves a POSIX `bash` executable. On Windows, bare `"bash"` resolves to
/// WSL's `C:\Windows\System32\bash.exe`, so locate Git Bash via
/// `git --exec-path` or its standard install locations first.
#[cfg(windows)]
pub(crate) fn bash_executable() -> std::path::PathBuf {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    if let Ok(out) = Command::new("git").arg("--exec-path").output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        for ancestor in Path::new(&raw).ancestors() {
            for rel in ["bin/bash.exe", "usr/bin/bash.exe"] {
                let candidate = ancestor.join(rel);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        for rel in ["Git/bin/bash.exe", "Git/usr/bin/bash.exe"] {
            let candidate = PathBuf::from(&pf).join(rel);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    for fixed in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
    ] {
        let candidate = PathBuf::from(fixed);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let dir_lower = dir.to_string_lossy().to_ascii_lowercase();
            if dir_lower.contains(r"\windows\system32") || dir_lower.contains(r"\windowsapps") {
                continue;
            }
            let candidate = dir.join("bash.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("bash")
}

#[cfg(not(windows))]
pub(crate) fn bash_executable() -> std::path::PathBuf {
    std::path::PathBuf::from("bash")
}
