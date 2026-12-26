//! Shared container lifecycle helpers for Linux integration tests (ADRs 0059
//! and 0062): `OnceLock`-cached engine detection (`docker`/`podman`), canonical
//! `goodfetch.test=1` labeling, `--stop-timeout 1` and `--volumes` teardown,
//! early-exit inspection, published-port parsing, and bind-conflict retries.
#![expect(
    clippy::disallowed_methods,
    reason = "test support invokes docker/podman synchronously outside any async worker or Simulation (ADR 0062)"
)]

use std::process::Command;
use std::sync::OnceLock;

/// Label attached to every Rust test container so idle-container sweeps only
/// target Goodfetch test containers.
pub const TEST_CONTAINER_LABEL: &str = "goodfetch.test=1";

/// Stop timeout passed to container run (`--stop-timeout`) and Podman forced
/// removal (`-t`) so containers ignoring `SIGTERM` never stall teardown for
/// Podman's 10-second default.
pub const CONTAINER_STOP_TIMEOUT_SECS: &str = "1";

/// Maximum launch attempts when a host-networked or fixed-port container hits a
/// port-bind conflict (`EADDRINUSE`).
pub const MAX_CONTAINER_BIND_ATTEMPTS: usize = 3;

static ENGINE: OnceLock<&'static str> = OnceLock::new();

/// Environment variable set by `ci/egress/under-deny.sh` when running inside an
/// isolated Linux network namespace (`$NAMESPACE`), where Docker's host-netns
/// daemon publishes ports onto the host loopback instead of the namespace's
/// loopback.
const EGRESS_NETNS_ENV: &str = "GOODFETCH_EGRESS_NETNS";

/// Returns `true` when `value` enables isolated egress-netns container routing
/// (set, non-empty, and not `"0"`).
#[must_use]
fn prefer_podman_in_egress_netns(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "0"
    })
}

/// Container-engine probe order: prefers rootless `podman` inside an isolated
/// egress network namespace (so `-p 127.0.0.1::...` and `--network host` bind
/// directly on the namespace's loopback), and keeps `["docker", "podman"]`
/// everywhere else to match `ci/container.sh`.
#[must_use]
const fn engine_probe_order(prefer_podman: bool) -> [&'static str; 2] {
    if prefer_podman {
        ["podman", "docker"]
    } else {
        ["docker", "podman"]
    }
}

/// The container engine that answers on this host (`docker` or `podman`),
/// preferring rootless `podman` inside an isolated egress network namespace
/// (`GOODFETCH_EGRESS_NETNS`) and otherwise matching `ci/container.sh`'s probe
/// order, cached for the process lifetime.
///
/// # Panics
///
/// If neither `docker info` nor `podman info` succeeds.
#[must_use]
pub fn container_engine() -> &'static str {
    ENGINE.get_or_init(|| {
        let prefer_podman =
            prefer_podman_in_egress_netns(std::env::var(EGRESS_NETNS_ENV).ok().as_deref());
        engine_probe_order(prefer_podman)
            .into_iter()
            .find(|candidate| {
                Command::new(candidate)
                    .arg("info")
                    .output()
                    .is_ok_and(|output| output.status.success())
            })
            .expect("Docker or Podman answers (`docker info` / `podman info`)")
    })
}

fn egress_netns_active() -> bool {
    prefer_podman_in_egress_netns(std::env::var(EGRESS_NETNS_ENV).ok().as_deref())
}

fn detached_run_args_for(auto_remove: bool, egress_netns: bool) -> Vec<&'static str> {
    let mut args = vec!["run", "--detach"];
    if auto_remove {
        args.push("--rm");
    }
    args.extend([
        "--stop-timeout",
        CONTAINER_STOP_TIMEOUT_SECS,
        "--label",
        TEST_CONTAINER_LABEL,
    ]);
    if egress_netns {
        args.push("--dns=127.0.0.1");
    }
    args
}

/// Base arguments for `engine run` on a detached test container that has a
/// network of its own (published ports or `--network host`).
///
/// Always includes `--stop-timeout 1` and `--label goodfetch.test=1`, plus
/// `--dns=127.0.0.1` inside an isolated egress network namespace
/// (`GOODFETCH_EGRESS_NETNS`) so rootless Podman never falls back to Azure
/// Wireserver (`168.63.129.16`). Podman refuses `--dns` with `--network none`,
/// so never append `--network none` to these arguments. Pass
/// `auto_remove = false` when the caller restarts the container or inspects
/// logs after an early exit before removing it on `Drop`.
#[must_use]
pub fn detached_run_args(auto_remove: bool) -> Vec<&'static str> {
    detached_run_args_for(auto_remove, egress_netns_active())
}

/// Base arguments for `engine run` on a detached test container that runs
/// offline: the same as [`detached_run_args`] plus `--network none`, and never
/// a DNS option, which Podman refuses with `--network none`. This builder owns
/// both halves, so callers add neither a network nor a DNS option.
#[cfg(target_os = "linux")]
#[must_use]
pub(crate) fn offline_detached_run_args(auto_remove: bool) -> Vec<&'static str> {
    let mut args = detached_run_args_for(auto_remove, false);
    args.extend(["--network", "none"]);
    args
}

/// Base arguments for `engine run` on a foreground ephemeral test container.
///
/// Foreground containers are offline one-shot runs (`--network none`), so these
/// arguments never carry a DNS option: Podman refuses `--dns` with
/// `--network none`. A caller that gives one a network adds its own DNS option.
#[must_use]
pub fn foreground_run_args() -> Vec<&'static str> {
    vec![
        "run",
        "--rm",
        "--stop-timeout",
        CONTAINER_STOP_TIMEOUT_SECS,
        "--label",
        TEST_CONTAINER_LABEL,
    ]
}

/// Force-removes a test container and its anonymous volumes, passing Podman's
/// `-t 1` stop timeout without breaking Docker (`docker rm` rejects `-t` and
/// sends `SIGKILL` immediately under `--force`).
pub fn force_remove_container(engine: &str, container: &str) {
    if engine == "podman" {
        let _removed = Command::new(engine)
            .args([
                "rm",
                "--force",
                "--volumes",
                "-t",
                CONTAINER_STOP_TIMEOUT_SECS,
                container,
            ])
            .output();
    } else {
        let _removed = Command::new(engine)
            .args(["rm", "--force", "--volumes", container])
            .output();
    }
}

/// Observed lifecycle state of a detached container from `engine inspect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    Exited { exit_code: Option<i32> },
    Unknown,
}

/// Parses the `{{.State.Running}} {{.State.ExitCode}}` output of `inspect`.
#[must_use]
pub fn parse_container_state(raw: &str) -> ContainerState {
    let mut parts = raw.split_whitespace();
    match parts.next() {
        Some("true") => ContainerState::Running,
        Some("false") => {
            let exit_code = parts.next().and_then(|code| code.parse::<i32>().ok());
            ContainerState::Exited { exit_code }
        }
        _ => ContainerState::Unknown,
    }
}

/// Queries whether `container` is still running or has already exited.
#[must_use]
pub fn container_state(engine: &str, container: &str) -> ContainerState {
    let Ok(output) = Command::new(engine)
        .args([
            "inspect",
            "--format",
            "{{.State.Running}} {{.State.ExitCode}}",
            container,
        ])
        .output()
    else {
        return ContainerState::Unknown;
    };
    if !output.status.success() {
        return ContainerState::Unknown;
    }
    parse_container_state(&String::from_utf8_lossy(&output.stdout))
}

/// Captures combined stdout and stderr from `engine logs <container>`.
#[must_use]
pub fn container_logs(engine: &str, container: &str) -> String {
    Command::new(engine)
        .args(["logs", container])
        .output()
        .map_or_else(
            |_| String::new(),
            |output| {
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            },
        )
}

/// Returns `true` when `text` (container stderr or logs) reports a local TCP
/// port-bind conflict that can succeed on a retry with a fresh port.
#[must_use]
pub fn is_bind_conflict_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("address already in use")
        || lower.contains("address in use")
        || lower.contains("eaddrinuse")
        || lower.contains("port is already allocated")
        || lower.contains("could not create server tcp listening socket")
}

/// Parses the host port from the first line of `engine port <id> <port>/tcp`.
#[must_use]
pub fn parse_published_port(raw: &str) -> Option<u16> {
    raw.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .rsplit(':')
        .next()?
        .trim()
        .parse::<u16>()
        .ok()
}

/// Queries the host port published for `container_port` (e.g. `"9000/tcp"`).
///
/// # Panics
///
/// If `engine port` fails or prints no parseable host port.
#[must_use]
pub fn published_port(engine: &str, container: &str, container_port: &str) -> u16 {
    let output = Command::new(engine)
        .args(["port", container, container_port])
        .output()
        .expect("the container engine starts");
    assert!(
        output.status.success(),
        "{engine} port {container_port} failed: {}; logs: {}",
        String::from_utf8_lossy(&output.stderr).trim(),
        container_logs(engine, container)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_published_port(&stdout).unwrap_or_else(|| {
        panic!(
            "{engine} published no parseable port for {container_port} (stdout={stdout:?}): {}",
            container_logs(engine, container)
        )
    })
}

/// Failure classification for container launch attempts that can retry port
/// bind conflicts while failing fast on all other errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerStartFailure {
    BindConflict { detail: String },
    Fatal { detail: String },
}

impl ContainerStartFailure {
    /// Human-readable diagnostic detail.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::BindConflict { detail } | Self::Fatal { detail } => detail,
        }
    }
}

/// Runs `attempt` up to `max_attempts` times, retrying only on
/// [`ContainerStartFailure::BindConflict`] and returning immediately on
/// [`ContainerStartFailure::Fatal`].
///
/// # Errors
///
/// Returns the first fatal failure or the final bind-conflict failure after all
/// attempts are exhausted.
pub fn retry_on_bind_conflict<T>(
    max_attempts: usize,
    mut attempt: impl FnMut(usize) -> Result<T, ContainerStartFailure>,
) -> Result<T, ContainerStartFailure> {
    let limit = max_attempts.max(1);
    for index in 1..=limit {
        match attempt(index) {
            Ok(value) => return Ok(value),
            Err(ContainerStartFailure::BindConflict { detail }) if index < limit => {
                let _ = detail;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("invariant: loop runs at least once and returns on final iteration")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::detached_keep(detached_run_args(false), false, true)]
    #[case::detached_rm(detached_run_args(true), true, true)]
    #[case::foreground_rm(foreground_run_args(), true, false)]
    fn run_arg_builders_include_test_label_and_stop_timeout(
        #[case] args: Vec<&'static str>,
        #[case] expect_rm: bool,
        #[case] expect_detach: bool,
    ) {
        let label_pos = args
            .iter()
            .position(|arg| *arg == "--label")
            .expect("--label flag present");
        assert_eq!(args.get(label_pos + 1), Some(&TEST_CONTAINER_LABEL));

        let timeout_pos = args
            .iter()
            .position(|arg| *arg == "--stop-timeout")
            .expect("--stop-timeout flag present");
        assert_eq!(
            args.get(timeout_pos + 1),
            Some(&CONTAINER_STOP_TIMEOUT_SECS)
        );
        assert_eq!(args.contains(&"--rm"), expect_rm);
        assert_eq!(args.contains(&"--detach"), expect_detach);
    }

    #[test]
    fn parse_container_state_distinguishes_running_exited_and_unknown() {
        assert_eq!(parse_container_state("true 0\n"), ContainerState::Running);
        assert_eq!(
            parse_container_state("false 1\n"),
            ContainerState::Exited { exit_code: Some(1) }
        );
        assert_eq!(
            parse_container_state("false 0\n"),
            ContainerState::Exited { exit_code: Some(0) }
        );
        assert_eq!(
            parse_container_state("false\n"),
            ContainerState::Exited { exit_code: None }
        );
        assert_eq!(parse_container_state(""), ContainerState::Unknown);
        assert_eq!(parse_container_state("error"), ContainerState::Unknown);
    }

    #[test]
    fn bind_conflict_classifier_matches_engine_and_valkey_errors_only() {
        assert!(is_bind_conflict_text(
            "Could not create server TCP listening socket 127.0.0.1:41234: bind: Address already in use"
        ));
        assert!(is_bind_conflict_text(
            "Error: rootlessport listen tcp 127.0.0.1:41234: bind: address already in use"
        ));
        assert!(is_bind_conflict_text(
            "Bind for 127.0.0.1:41234 failed: port is already allocated"
        ));
        assert!(is_bind_conflict_text("failed with EADDRINUSE"));
        assert!(!is_bind_conflict_text(
            "Error: short-name did not resolve to an alias"
        ));
        assert!(!is_bind_conflict_text("Fatal config file error on line 2"));
    }

    #[test]
    fn bind_conflict_classifier_matches_musl_eaddrinuse_text() {
        assert!(is_bind_conflict_text("Address in use (os error 98)"));
    }

    #[test]
    fn retry_on_bind_conflict_retries_until_success_or_limit() {
        let mut seen = Vec::new();
        let value = retry_on_bind_conflict(3, |attempt| {
            seen.push(attempt);
            if attempt < 3 {
                Err(ContainerStartFailure::BindConflict {
                    detail: format!("conflict on {attempt}"),
                })
            } else {
                Ok("started")
            }
        })
        .expect("third attempt succeeds");
        assert_eq!(value, "started");
        assert_eq!(seen, vec![1, 2, 3]);

        let mut exhausted = Vec::new();
        let err = retry_on_bind_conflict::<()>(3, |attempt| {
            exhausted.push(attempt);
            Err(ContainerStartFailure::BindConflict {
                detail: format!("conflict on {attempt}"),
            })
        })
        .expect_err("exhausted retries fail");
        assert_eq!(exhausted, vec![1, 2, 3]);
        assert_eq!(
            err,
            ContainerStartFailure::BindConflict {
                detail: "conflict on 3".to_owned()
            }
        );
    }

    #[test]
    fn retry_on_bind_conflict_fails_immediately_on_non_bind_exit() {
        let mut attempts = 0;
        let err = retry_on_bind_conflict::<()>(3, |attempt| {
            attempts = attempt;
            Err(ContainerStartFailure::Fatal {
                detail: "bad config".to_owned(),
            })
        })
        .expect_err("fatal failure does not retry");
        assert_eq!(attempts, 1);
        assert_eq!(
            err,
            ContainerStartFailure::Fatal {
                detail: "bad config".to_owned()
            }
        );
    }

    #[test]
    fn parse_published_port_reads_ipv4_and_ipv6_bindings() {
        assert_eq!(parse_published_port("127.0.0.1:41234\n"), Some(41234));
        assert_eq!(parse_published_port("[::1]:54321\n"), Some(54321));
        assert_eq!(parse_published_port(""), None);
        assert_eq!(parse_published_port("127.0.0.1:notaport"), None);
    }

    #[test]
    fn engine_probe_order_prefers_podman_only_inside_egress_netns() {
        assert_eq!(engine_probe_order(false), ["docker", "podman"]);
        assert_eq!(engine_probe_order(true), ["podman", "docker"]);
        assert!(!prefer_podman_in_egress_netns(None));
        assert!(!prefer_podman_in_egress_netns(Some("")));
        assert!(!prefer_podman_in_egress_netns(Some("   ")));
        assert!(!prefer_podman_in_egress_netns(Some("0")));
        assert!(prefer_podman_in_egress_netns(Some("1")));
        assert!(prefer_podman_in_egress_netns(Some("true")));
    }

    #[test]
    fn detached_run_args_set_loopback_dns_only_under_egress_netns() {
        assert!(!detached_run_args_for(false, false).contains(&"--dns=127.0.0.1"));
        assert!(detached_run_args_for(false, true).contains(&"--dns=127.0.0.1"));
        assert!(detached_run_args_for(true, true).contains(&"--dns=127.0.0.1"));
    }

    /// Offline containers (`--network none`) never get `--dns`: Podman
    /// refuses the pair, whatever `GOODFETCH_EGRESS_NETNS` says. The offline
    /// detached builder adds `--network none` itself; foreground callers add
    /// their own.
    #[rstest::rstest]
    #[case::foreground(foreground_run_args(), 0)]
    #[cfg(target_os = "linux")]
    #[case::offline_detached_keep(offline_detached_run_args(false), 1)]
    #[cfg(target_os = "linux")]
    #[case::offline_detached_rm(offline_detached_run_args(true), 1)]
    fn offline_run_args_never_set_dns(
        #[case] args: Vec<&'static str>,
        #[case] expected_network_none: usize,
    ) {
        assert!(
            !args.iter().any(|arg| arg.starts_with("--dns")),
            "an offline container must not carry a DNS option: {args:?}"
        );
        let network_none = args
            .windows(2)
            .filter(|pair| pair[0] == "--network" && pair[1] == "none")
            .count();
        assert_eq!(network_none, expected_network_none, "{args:?}");
    }
}
