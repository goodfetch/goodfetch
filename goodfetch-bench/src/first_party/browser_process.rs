//! Browser process evidence for the isolated first-party adapter worker.

use crate::types::{ProcessStartIdentity, SandboxCondition};

#[derive(Debug, Default)]
pub(super) struct BrowserObservation {
    pub(super) processes: Vec<ProcessStartIdentity>,
    pub(super) sandbox: SandboxCondition,
}

impl BrowserObservation {
    /// The browser can close before the crawl's run.finish reply. Observe it
    /// while that RPC is pending, stopping once the root has been identified.
    pub(super) async fn during<F: Future>(operation: F) -> (F::Output, Self) {
        #[cfg(target_os = "linux")]
        {
            tokio::pin!(operation);
            loop {
                tokio::select! {
                    biased;
                    result = &mut operation => return (result, Self::capture()),
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                        let observation = Self::capture();
                        if !observation.processes.is_empty() {
                            return (operation.await, observation);
                        }
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        (operation.await, Self::default())
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn capture() -> Self {
        Self::default()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn capture() -> Self {
        use crate::platform::linux::collect_proc_children_in_root;
        use crate::witness::rendered::read_process_start_identity;
        use std::path::Path;

        let root = std::process::id();
        let mut result = Self::default();
        for pid in collect_proc_children_in_root(Path::new("/proc"), root) {
            if pid == root {
                continue;
            }
            let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
                continue;
            };
            if !matches!(
                exe.file_name().and_then(|name| name.to_str()),
                Some("chrome" | "chrome-headless-shell" | "chromium")
            ) {
                continue;
            }
            let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let Some(sandbox) = root_sandbox(&cmdline) else {
                continue;
            };
            let Some(identity) = read_process_start_identity(pid) else {
                continue;
            };
            result.sandbox = if result.processes.is_empty() || result.sandbox == sandbox {
                sandbox
            } else {
                SandboxCondition::Incompatible {
                    reason: "browser processes used different sandbox settings".to_owned(),
                }
            };
            result.processes.push(identity);
        }
        result
    }
}

#[cfg(any(test, target_os = "linux"))]
fn root_sandbox(cmdline: &str) -> Option<SandboxCondition> {
    // Chromium can rewrite argv as a single process title.
    let mut args = cmdline.split(|c: char| c == '\0' || c.is_whitespace());
    if cmdline.trim_matches('\0').trim().is_empty()
        || args.clone().any(|arg| arg.starts_with("--type="))
    {
        return None;
    }
    if args.clone().any(|arg| arg == "--no-sandbox") {
        Some(SandboxCondition::Disabled)
    } else if args.any(|arg| {
        matches!(
            arg,
            "--disable-setuid-sandbox"
                | "--disable-seccomp-filter-sandbox"
                | "--disable-namespace-sandbox"
        )
    }) {
        Some(SandboxCondition::Reduced)
    } else {
        Some(SandboxCondition::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_uses_browser_root_arguments_only() {
        assert_eq!(root_sandbox("chrome\0--type=renderer\0--no-sandbox"), None);
        assert_eq!(root_sandbox("chrome --type=zygote --no-sandbox"), None);
        assert_eq!(root_sandbox(""), None);
        assert_eq!(
            root_sandbox("chrome\0--headless"),
            Some(SandboxCondition::Full)
        );
        assert_eq!(
            root_sandbox("chrome --disable-setuid-sandbox"),
            Some(SandboxCondition::Reduced)
        );
        assert_eq!(
            root_sandbox("chrome --disable-setuid-sandbox --no-sandbox"),
            Some(SandboxCondition::Disabled)
        );
    }
}
