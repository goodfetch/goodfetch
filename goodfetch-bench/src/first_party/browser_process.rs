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
    pub(super) async fn snapshot(engine_pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        {
            let owner =
                TaskOwner::root_on_cores(BlockingPolicy::Threads, std::num::NonZeroUsize::MIN);
            let _cancel = owner.token().clone().drop_guard();
            let observation =
                Self::sample(&owner, move |owner| Self::capture(owner, engine_pid)).await;
            owner.wait().await;
            observation
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = engine_pid;
            Self::default()
        }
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
    pub(super) fn capture(_: &TaskStarter, _: u32) -> Self {
        Self::default()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn capture(owner: &TaskStarter, engine_pid: u32) -> Self {
        Self::capture_in(owner, std::path::Path::new("/proc"), engine_pid)
    }

    #[cfg(target_os = "linux")]
    fn capture_in(owner: &TaskStarter, proc_root: &std::path::Path, root: u32) -> Self {
        use crate::platform::linux::collect_proc_children_in_root;
        use crate::witness::rendered::identity_from_stat;

        let mut result = Self::default();
        if root == 0 || owner.is_cancelled() {
            return result;
        }
        for pid in collect_proc_children_in_root(proc_root, root) {
            if owner.is_cancelled() {
                break;
            }
            if pid == root {
                continue;
            }
            let process = proc_root.join(pid.to_string());
            let Ok(exe) = std::fs::read_link(process.join("exe")) else {
                continue;
            };
            if !matches!(
                exe.file_name().and_then(|name| name.to_str()),
                Some("chrome" | "chrome-headless-shell" | "chromium")
            ) {
                continue;
            }
            let Ok(cmdline) = std::fs::read_to_string(process.join("cmdline")) else {
                continue;
            };
            chromium::observe(&mut result, &cmdline, || {
                // A newly forked child can still have the browser's executable
                // and exact argv, even after it has moved to its own process group.
                let stat = std::fs::read_to_string(process.join("stat")).ok()?;
                (crate::platform::linux::parse_ppid_from_stat(&stat) == Some(root))
                    .then(|| identity_from_stat(proc_root, pid, &stat))
            });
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
        // Chromium can rewrite argv as a single process title. When argv is
        // intact, spaces inside a profile path must not create extra flags.
        let title = !cmdline.trim_end_matches('\0').contains('\0');
        let mut args = cmdline.split(|c: char| c == '\0' || (title && c.is_whitespace()));
        if !args.clone().any(|arg| arg == "--remote-debugging-pipe")
            || !args.clone().any(|arg| {
                arg.strip_prefix("--user-data-dir=")
                    .is_some_and(|path| !path.is_empty())
            })
            || args
                .clone()
                .any(|arg| arg == "--version" || arg.starts_with("--type="))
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn only_direct_launches_count_even_when_a_fork_inherits_the_browser_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path();
        std::fs::create_dir_all(proc_root.join("sys/kernel/random")).unwrap();
        std::fs::write(
            proc_root.join("sys/kernel/random/boot_id"),
            "example-boot\n",
        )
        .unwrap();
        let chrome = |pid: u32, parent: u32| {
            let path = proc_root.join(pid.to_string());
            std::fs::create_dir(&path).unwrap();
            std::os::unix::fs::symlink("/opt/chrome", path.join("exe")).unwrap();
            std::fs::write(
                path.join("cmdline"),
                "chrome\0--remote-debugging-pipe\0--user-data-dir=/tmp/browser\0",
            )
            .unwrap();
            // The fork may already be a group leader before exec.
            std::fs::write(
                path.join("stat"),
                format!("{pid} (chrome (test)) S {parent} {pid} 1 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 8 0 12345 0 0"),
            )
            .unwrap();
        };
        chrome(101, 42);
        chrome(102, 101);
        chrome(103, 42);
        let owner = TaskOwner::root_on_cores(BlockingPolicy::Threads, std::num::NonZeroUsize::MIN);
        let observed = BrowserObservation::capture_in(&owner, proc_root, 42);
        owner.wait().await;
        let mut roots = observed.processes;
        roots.sort_by_key(|identity| identity.pid);
        assert_eq!(
            roots,
            [101, 103].map(|pid| ProcessStartIdentity {
                pid,
                start_time_ticks: Some(12345),
                boot_id: Some("example-boot".into()),
            })
        );
        assert_eq!(observed.sandbox, SandboxCondition::Full);
    }

    fn observe_browser(arguments: &str) -> BrowserObservation {
        let mut observed = BrowserObservation::default();
        chromium::observe(&mut observed, arguments, || {
            Some(ProcessStartIdentity {
                pid: 123,
                start_time_ticks: Some(456),
                boot_id: None,
            })
        });
        observed
    }

    #[rstest::rstest]
    #[case::sandbox("--no-sandbox")]
    #[case::type_flag("--type=utility")]
    fn a_profile_argument_cannot_change_browser_flags(#[case] suffix: &str) {
        let arguments =
            format!("chrome\0--remote-debugging-pipe\0--user-data-dir=/tmp/a {suffix}\0");
        let observed = observe_browser(&arguments);
        assert_eq!(observed.sandbox, SandboxCondition::Full);
    }

    #[rstest::rstest]
    #[case::renderer(
        "chrome\0--remote-debugging-pipe\0--user-data-dir=/tmp/browser\0--type=renderer\0--no-sandbox",
        SandboxCondition::Unknown,
        0
    )]
    #[case::zygote(
        "chrome --remote-debugging-pipe --user-data-dir=/tmp/browser --type=zygote --no-sandbox",
        SandboxCondition::Unknown,
        0
    )]
    #[case::missing_command("", SandboxCondition::Unknown, 0)]
    #[case::headless_root(
        "chrome\0--remote-debugging-pipe\0--user-data-dir=/tmp/browser\0--headless",
        SandboxCondition::Full,
        1
    )]
    #[case::reduced(
        "chrome --remote-debugging-pipe --user-data-dir=/tmp/browser --disable-setuid-sandbox",
        SandboxCondition::Reduced,
        1
    )]
    #[case::disabled_takes_precedence(
        "chrome --remote-debugging-pipe --user-data-dir=/tmp/browser --disable-setuid-sandbox --no-sandbox",
        SandboxCondition::Disabled,
        1
    )]
    #[case::version_probe("chrome\0--version\0", SandboxCondition::Unknown, 0)]
    #[case::unrelated_chrome("chrome\0--headless", SandboxCondition::Unknown, 0)]
    #[case::missing_profile("chrome\0--remote-debugging-pipe\0", SandboxCondition::Unknown, 0)]
    fn sandbox_uses_browser_root_arguments_only(
        #[case] arguments: &str,
        #[case] expected: SandboxCondition,
        #[case] roots: usize,
    ) {
        let observed = observe_browser(arguments);

        assert_eq!(observed.sandbox, expected);
        assert_eq!(observed.processes.len(), roots);
    }
}
