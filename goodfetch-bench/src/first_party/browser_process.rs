//! Browser process evidence for the isolated first-party adapter worker.

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::tasks::TaskStarter;
#[cfg(target_os = "linux")]
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use serde_json::Value;

use crate::types::{ProcessStartIdentity, SandboxCondition};

pub(super) fn browser_work(work: &CountedWork) -> u64 {
    work.read(Row::ContextsCreated)
        .saturating_add(work.read(Row::PageOpeningCommands))
}

pub(super) fn linked_browser_launched(work: &CountedWork, report_browser_time_ms: u64) -> bool {
    browser_work(work) > 0 || report_browser_time_ms > 0
}

#[derive(Debug, Default)]
pub(super) struct BrowserObservation {
    pub(super) processes: Vec<ProcessStartIdentity>,
    pub(super) sandbox: SandboxCondition,
}

impl BrowserObservation {
    pub(super) fn launched(&self, report_browser_time_ms: u64) -> bool {
        !self.processes.is_empty() || report_browser_time_ms > 0
    }

    pub(super) fn sandbox_for_report(&self, report: &Value) -> SandboxCondition {
        let disabled = report["weakened"].as_array().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry["key"] == "security.browser_sandbox" && entry["value"] == false)
        });
        if disabled {
            SandboxCondition::Disabled
        } else {
            self.sandbox.clone()
        }
    }

    /// Observe the browser while its page is still open, before Collie closes the run.
    pub(super) async fn snapshot() -> Self {
        #[cfg(target_os = "linux")]
        {
            let owner =
                TaskOwner::root_on_cores(BlockingPolicy::Threads, std::num::NonZeroUsize::MIN);
            let _cancel = owner.token().clone().drop_guard();
            let observation = Self::sample(&owner, Self::capture).await;
            owner.wait().await;
            observation
        }
        #[cfg(not(target_os = "linux"))]
        Self::default()
    }

    /// The browser can close before the crawl's run.finish reply. Observe it
    /// while that RPC is pending, stopping once the root has been identified.
    pub(super) async fn during<F: Future>(
        operation: F,
        scan: impl Fn(&TaskStarter) -> Self + Clone + Send + 'static,
    ) -> (F::Output, Self) {
        #[cfg(target_os = "linux")]
        {
            let owner =
                TaskOwner::root_on_cores(BlockingPolicy::Threads, std::num::NonZeroUsize::MIN);
            let _cancel = owner.token().clone().drop_guard();
            tokio::pin!(operation);
            let (reply, evidence) = loop {
                tokio::select! {
                    biased;
                    result = &mut operation => break (result, Self::default()),
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
                // Poll the response even while /proc is busy. An in-flight
                // scan may be the last one that sees the root before it exits.
                let sample = Self::sample(&owner, scan.clone());
                tokio::pin!(sample);
                let observation = tokio::select! {
                    biased;
                    result = &mut operation => break (result, sample.await),
                    observation = &mut sample => observation,
                };
                if !observation.processes.is_empty() {
                    break (operation.await, observation);
                }
            };
            let evidence = if evidence.processes.is_empty() {
                Self::sample(&owner, scan).await
            } else {
                evidence
            };
            owner.wait().await;
            (reply, evidence)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = scan;
            (operation.await, Self::default())
        }
    }

    #[cfg(target_os = "linux")]
    async fn sample(
        owner: &TaskStarter,
        scan: impl FnOnce(&TaskStarter) -> Self + Send + 'static,
    ) -> Self {
        let starter = owner.clone();
        owner.blocking(move || scan(&starter)).await
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn capture(_: &TaskStarter) -> Self {
        Self::default()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn capture(owner: &TaskStarter) -> Self {
        use crate::platform::linux::collect_proc_children_in_root;
        use crate::witness::rendered::read_process_start_identity;
        use std::path::Path;

        let root = std::process::id();
        let mut result = Self::default();
        if owner.is_cancelled() {
            return result;
        }
        for pid in collect_proc_children_in_root(Path::new("/proc"), root) {
            if owner.is_cancelled() {
                break;
            }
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
            chromium::observe(&mut result, &cmdline, || read_process_start_identity(pid));
        }
        result
    }
}

#[cfg(any(test, target_os = "linux"))]
mod chromium {
    //! Keep independently identified browser roots, ignoring Chromium subprocesses.

    use super::{BrowserObservation, ProcessStartIdentity, SandboxCondition};

    pub(super) fn observe(
        observed: &mut BrowserObservation,
        cmdline: &str,
        identity: impl FnOnce() -> Option<ProcessStartIdentity>,
    ) {
        let Some(sandbox) = root_sandbox(cmdline) else {
            return;
        };
        let Some(identity) = identity() else {
            return;
        };
        observed.sandbox = if observed.processes.is_empty() || observed.sandbox == sandbox {
            sandbox
        } else {
            SandboxCondition::Incompatible {
                reason: "browser processes used different sandbox settings".to_owned(),
            }
        };
        observed.processes.push(identity);
    }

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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pending_reply_progresses_during_a_scan_and_retains_its_evidence() {
        let driver = std::thread::current().id();
        let (ready, mut scanning) = tokio::sync::mpsc::channel(1);
        let finish = async move {
            let release: std::sync::mpsc::SyncSender<()> = scanning.recv().await.unwrap();
            release.send(()).unwrap();
            42
        };
        let scan = move |_: &TaskStarter| {
            assert_ne!(std::thread::current().id(), driver);
            let (release, resume) = std::sync::mpsc::sync_channel(1);
            ready.try_send(release).unwrap();
            resume
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            BrowserObservation {
                processes: vec![ProcessStartIdentity {
                    pid: 123,
                    start_time_ticks: Some(456),
                    boot_id: None,
                }],
                sandbox: SandboxCondition::Full,
            }
        };

        let (reply, observed) = BrowserObservation::during(finish, scan).await;

        assert_eq!(reply, 42);
        assert_eq!(observed.processes[0].pid, 123);
        assert_eq!(observed.processes[0].start_time_ticks, Some(456));
        assert_eq!(observed.sandbox, SandboxCondition::Full);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_the_pending_reply_signals_the_active_scan() {
        let (ready, mut scanning) = tokio::sync::mpsc::channel(1);
        let scan = move |owner: &TaskStarter| {
            let (release, resume) = std::sync::mpsc::sync_channel(1);
            ready.try_send((owner.child_token(), release)).unwrap();
            resume
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            BrowserObservation::default()
        };

        let (cancelled, release) = tokio::select! {
            _ = BrowserObservation::during(std::future::pending::<()>(), scan) => unreachable!(),
            started = scanning.recv() => started.unwrap(),
        };

        release.send(()).unwrap();
        assert!(cancelled.is_cancelled());
    }

    #[rstest::rstest]
    #[case::renderer("chrome\0--type=renderer\0--no-sandbox", SandboxCondition::Unknown, 0)]
    #[case::zygote("chrome --type=zygote --no-sandbox", SandboxCondition::Unknown, 0)]
    #[case::missing_command("", SandboxCondition::Unknown, 0)]
    #[case::headless_root("chrome\0--headless", SandboxCondition::Full, 1)]
    #[case::reduced("chrome --disable-setuid-sandbox", SandboxCondition::Reduced, 1)]
    #[case::disabled_takes_precedence(
        "chrome --disable-setuid-sandbox --no-sandbox",
        SandboxCondition::Disabled,
        1
    )]
    fn sandbox_uses_browser_root_arguments_only(
        #[case] arguments: &str,
        #[case] expected: SandboxCondition,
        #[case] roots: usize,
    ) {
        let mut observed = BrowserObservation::default();
        chromium::observe(&mut observed, arguments, || {
            Some(ProcessStartIdentity {
                pid: 123,
                start_time_ticks: Some(456),
                boot_id: None,
            })
        });

        assert_eq!(observed.sandbox, expected);
        assert_eq!(observed.processes.len(), roots);
    }
}
