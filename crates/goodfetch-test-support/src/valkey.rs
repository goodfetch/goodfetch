//! A Valkey server (or 3-node Cluster / Sentinel) for tests of the Politeness
//! store (ADRs 0053 and 0059): on Linux, the image `ci/valkey/image.toml` pins,
//! run through Docker or Podman with no network for single-node Unix-socket
//! tests and loopback host ports for restartable TCP, Cluster, and Sentinel
//! tests; on macOS, `valkey-server` from Homebrew. `ci/valkey/fetch.sh`
//! (`just fetch`) pulls the image before ADR 0043's deny; a missing image or
//! engine fails the test with the command that fixes it, never skips it. The
//! container or process is removed when the value drops.
#![expect(
    clippy::disallowed_methods,
    reason = "test support runs the container engine or local valkey-server and polls listeners on the real clock, outside any async worker and any simulated clock (ADR 0062)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test support reserves free loopback ports and probes Valkey's TCP listener outside any async worker or Simulation (ADR 0062)"
)]

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

mod resp;

use self::resp::{ProbeOutcome, probe_ping};
#[cfg(target_os = "linux")]
use self::resp::{probe_cluster_info, probe_sentinel_master};
#[cfg(target_os = "linux")]
use crate::container::{
    ContainerStartFailure, ContainerState, MAX_CONTAINER_BIND_ATTEMPTS, container_engine,
    container_logs, container_state, detached_run_args, force_remove_container,
    is_bind_conflict_text, offline_detached_run_args, retry_on_bind_conflict,
};
use crate::env::TestEnv;

/// The pin file of the image (Linux).
#[cfg(target_os = "linux")]
const IMAGE_FILE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ci/valkey/image.toml"
));

/// How long the server may take to listen or finish cluster/sentinel setup.
const START_DEADLINE: Duration = Duration::from_secs(20);

/// How often standalone Unix/TCP readiness is polled.
const LISTEN_POLL: Duration = Duration::from_millis(50);

/// How often Cluster and Sentinel readiness is probed over loopback TCP.
#[cfg(target_os = "linux")]
const READY_POLL: Duration = Duration::from_millis(125);

/// Outcome of polling until ready, early container exit, or deadline expiry.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum WaitOutcome {
    Ready,
    Exited {
        exit_code: Option<i32>,
        logs: String,
    },
    TimedOut {
        last_probe: String,
        logs: String,
    },
}

/// Polls `probe` until ready, checking `check_state` after each failed probe so
/// an early container exit fails immediately instead of waiting for `deadline`.
#[cfg(target_os = "linux")]
fn wait_for_readiness(
    deadline: Duration,
    poll: Duration,
    mut probe: impl FnMut() -> ProbeOutcome,
    mut check_state: impl FnMut() -> ContainerState,
    mut fetch_logs: impl FnMut() -> String,
) -> WaitOutcome {
    let started = Instant::now();
    loop {
        let last_probe = match probe() {
            ProbeOutcome::Ready => return WaitOutcome::Ready,
            ProbeOutcome::NotReady(detail) => detail,
        };
        if let ContainerState::Exited { exit_code } = check_state() {
            return WaitOutcome::Exited {
                exit_code,
                logs: fetch_logs(),
            };
        }
        if started.elapsed() >= deadline {
            return WaitOutcome::TimedOut {
                last_probe,
                logs: fetch_logs(),
            };
        }
        std::thread::sleep(poll);
    }
}

/// Maps a non-ready [`WaitOutcome`] into either a retryable bind conflict or a
/// fatal start failure.
#[cfg(target_os = "linux")]
fn classify_wait_outcome(label: &str, outcome: WaitOutcome) -> Result<(), ContainerStartFailure> {
    match outcome {
        WaitOutcome::Ready => Ok(()),
        WaitOutcome::Exited { exit_code, logs } => {
            let detail = format!("{label} container exited early (code {exit_code:?}): {logs}");
            if is_bind_conflict_text(&logs) {
                Err(ContainerStartFailure::BindConflict { detail })
            } else {
                Err(ContainerStartFailure::Fatal { detail })
            }
        }
        WaitOutcome::TimedOut { last_probe, logs } => Err(ContainerStartFailure::Fatal {
            detail: format!(
                "{label} did not become ready within {START_DEADLINE:?} (last probe: {last_probe}): {logs}"
            ),
        }),
    }
}

#[cfg(target_os = "linux")]
fn valkey_unix_run_args(folder: &Path, image: &str) -> Vec<String> {
    let mut args: Vec<String> = offline_detached_run_args(false)
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend([
        "--user".to_owned(),
        "0:0".to_owned(),
        "--entrypoint".to_owned(),
        "valkey-server".to_owned(),
        "--volume".to_owned(),
        format!("{}:/run/valkey", folder.display()),
        image.to_owned(),
        "--port".to_owned(),
        "0".to_owned(),
        "--unixsocket".to_owned(),
        "/run/valkey/valkey.sock".to_owned(),
        "--unixsocketperm".to_owned(),
        "777".to_owned(),
        "--save".to_owned(),
        String::new(),
        "--appendonly".to_owned(),
        "no".to_owned(),
    ]);
    args
}

#[cfg(target_os = "linux")]
fn valkey_tcp_run_args(port: u16, image: &str) -> Vec<String> {
    let mut args: Vec<String> = detached_run_args(false)
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend([
        "--network".to_owned(),
        "host".to_owned(),
        "--entrypoint".to_owned(),
        "valkey-server".to_owned(),
        image.to_owned(),
        "--bind".to_owned(),
        "127.0.0.1".to_owned(),
        "--port".to_owned(),
        port.to_string(),
        "--save".to_owned(),
        String::new(),
        "--appendonly".to_owned(),
        "no".to_owned(),
    ]);
    args
}

#[cfg(target_os = "linux")]
fn valkey_cluster_script(ports: [u16; 3]) -> String {
    let [p0, p1, p2] = ports;
    format!(
        concat!(
            "set -e; ",
            "trap 'exit 0' TERM INT; ",
            "for p in {p0} {p1} {p2}; do ",
            "  mkdir -p /tmp/node-$p; ",
            "  valkey-server --dir /tmp/node-$p --bind 127.0.0.1 --port $p ",
            "    --cluster-enabled yes --cluster-config-file nodes.conf ",
            "    --cluster-node-timeout 2000 ",
            "    --cluster-announce-ip 127.0.0.1 --cluster-announce-port $p ",
            "    --cluster-announce-bus-port $((p + 10000)) ",
            "    --save '' --appendonly no & ",
            "  eval \"pid_$p=\\$!\"; ",
            "done; ",
            "for p in {p0} {p1} {p2}; do ",
            "  eval \"pid=\\$pid_$p\"; ",
            "  i=0; ready=0; ",
            "  while [ \"$i\" -lt 100 ]; do ",
            "    if valkey-cli -h 127.0.0.1 -p $p ping >/dev/null 2>&1; then ",
            "      ready=1; break; ",
            "    fi; ",
            "    if ! kill -0 \"$pid\" 2>/dev/null || grep -q ') Z ' \"/proc/$pid/stat\" 2>/dev/null; then ",
            "      echo \"valkey-server on port $p exited early\" >&2; ",
            "      exit 1; ",
            "    fi; ",
            "    i=$((i + 1)); ",
            "    sleep 0.05; ",
            "  done; ",
            "  if [ \"$ready\" -ne 1 ]; then ",
            "    echo \"valkey-server on port $p did not answer PING after 100 attempts\" >&2; ",
            "    exit 1; ",
            "  fi; ",
            "done; ",
            "valkey-cli --cluster create 127.0.0.1:{p0} 127.0.0.1:{p1} 127.0.0.1:{p2} ",
            "  --cluster-replicas 0 --cluster-yes; ",
            "while :; do sleep 3600 & wait $!; done"
        ),
        p0 = p0,
        p1 = p1,
        p2 = p2,
    )
}

#[cfg(target_os = "linux")]
fn valkey_cluster_run_args(ports: [u16; 3], image: &str) -> Vec<String> {
    let mut args: Vec<String> = detached_run_args(false)
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend([
        "--network".to_owned(),
        "host".to_owned(),
        "--entrypoint".to_owned(),
        "sh".to_owned(),
        image.to_owned(),
        "-c".to_owned(),
        valkey_cluster_script(ports),
    ]);
    args
}

#[cfg(target_os = "linux")]
fn valkey_sentinel_script(primary_port: u16, sentinel_port: u16, service: &str) -> String {
    format!(
        concat!(
            "set -e; ",
            "valkey-server --bind 127.0.0.1 --port {primary_port} ",
            "  --save '' --appendonly no & ",
            "primary_pid=$!; ",
            "i=0; ready=0; ",
            "while [ \"$i\" -lt 100 ]; do ",
            "  if valkey-cli -h 127.0.0.1 -p {primary_port} ping >/dev/null 2>&1; then ",
            "    ready=1; break; ",
            "  fi; ",
            "  if ! kill -0 \"$primary_pid\" 2>/dev/null || grep -q ') Z ' \"/proc/$primary_pid/stat\" 2>/dev/null; then ",
            "    echo \"valkey-server primary on port {primary_port} exited early\" >&2; ",
            "    exit 1; ",
            "  fi; ",
            "  i=$((i + 1)); ",
            "  sleep 0.05; ",
            "done; ",
            "if [ \"$ready\" -ne 1 ]; then ",
            "  echo \"valkey-server primary on port {primary_port} did not answer PING\" >&2; ",
            "  exit 1; ",
            "fi; ",
            "cat > /tmp/sentinel.conf <<'EOF'\n",
            "bind 127.0.0.1\n",
            "port {sentinel_port}\n",
            "sentinel monitor {service} 127.0.0.1 {primary_port} 1\n",
            "sentinel down-after-milliseconds {service} 5000\n",
            "sentinel failover-timeout {service} 10000\n",
            "EOF\n",
            "exec valkey-sentinel /tmp/sentinel.conf"
        ),
        primary_port = primary_port,
        sentinel_port = sentinel_port,
        service = service,
    )
}

#[cfg(target_os = "linux")]
fn valkey_sentinel_run_args(
    primary_port: u16,
    sentinel_port: u16,
    service: &str,
    image: &str,
) -> Vec<String> {
    let mut args: Vec<String> = detached_run_args(false)
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend([
        "--network".to_owned(),
        "host".to_owned(),
        "--entrypoint".to_owned(),
        "sh".to_owned(),
        image.to_owned(),
        "-c".to_owned(),
        valkey_sentinel_script(primary_port, sentinel_port, service),
    ]);
    args
}

/// How a [`Valkey`] test instance is reached.
enum ValkeyEndpoint {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

/// Creates a short temporary folder under `/tmp` for Valkey's Unix socket so
/// the socket path stays well below macOS's 104-byte (`SUN_LEN`) and Linux's
/// 108-byte limits even when `$TMPDIR` + test name is long (for example
/// `/var/folders/...` on macOS).
fn short_unix_socket_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("gf-vk-")
        .tempdir_in("/tmp")
        .expect("a short Unix socket folder under /tmp is made")
}

/// A Valkey server (container on Linux, Homebrew process on macOS), until
/// the value drops.
pub struct Valkey {
    #[cfg(target_os = "linux")]
    engine: &'static str,
    #[cfg(target_os = "linux")]
    container: String,
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
    endpoint: ValkeyEndpoint,
    /// Short `/tmp` folder holding the Unix socket; dropped after `Drop::drop`
    /// stops the container or process.
    _socket_dir: Option<tempfile::TempDir>,
}

impl Valkey {
    /// Starts a server listening on a Unix socket in a short `/tmp` folder
    /// (staying within macOS's 104-byte `SUN_LEN` limit) that is removed when
    /// the [`Valkey`] value drops.
    ///
    /// # Panics
    ///
    /// If no container engine or Homebrew `valkey-server` answers, the image
    /// is missing, or the server does not listen within its deadline.
    #[must_use]
    pub fn start(_env: &TestEnv) -> Self {
        let socket_dir = short_unix_socket_dir();
        let folder = socket_dir.path();

        #[cfg(target_os = "linux")]
        let valkey = {
            let engine = container_engine();
            let image = image();
            // The server runs as the container's root, so that it may create its
            // socket in a folder the test's user owns, under rootless Podman
            // and Docker alike; the socket is open to every user of the host,
            // as the folder is the test's own.
            let mut permissions = std::fs::metadata(folder)
                .expect("the socket's folder exists")
                .permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o777);
            std::fs::set_permissions(folder, permissions).expect("the socket's folder opens");
            let args = valkey_unix_run_args(folder, &image);
            let output = run(Command::new(engine).args(&args));
            assert!(
                output.status.success(),
                "{engine} cannot start {image}: {}; `ci/valkey/fetch.sh` pulls it",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let socket = folder.join("valkey.sock");
            Self {
                engine,
                container: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                endpoint: ValkeyEndpoint::Unix(socket),
                _socket_dir: Some(socket_dir),
            }
        };

        #[cfg(target_os = "macos")]
        let valkey = {
            let socket = folder.join("valkey.sock");
            let child = spawn_macos_unix(&socket);
            Self {
                child: Some(child),
                endpoint: ValkeyEndpoint::Unix(socket),
                _socket_dir: Some(socket_dir),
            }
        };

        valkey.wait_listening();
        valkey
    }

    /// Starts a restartable Valkey server listening on a free loopback TCP
    /// port (`127.0.0.1:<port>`), suitable for Toxiproxy routing and mid-run
    /// container stop/restart outage tests (ADRs 0053 and 0060).
    ///
    /// # Panics
    ///
    /// If no container engine or Homebrew `valkey-server` answers, the image
    /// is missing, or the server does not listen within its deadline.
    #[must_use]
    pub fn start_tcp(_env: &TestEnv) -> Self {
        #[cfg(target_os = "linux")]
        {
            let engine = container_engine();
            let image = image();
            retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |_attempt| {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .expect("a free loopback TCP port is available for Valkey");
                let addr = listener.local_addr().expect("bound listener has addr");
                drop(listener);

                let args = valkey_tcp_run_args(addr.port(), &image);
                let output = run(Command::new(engine).args(&args));
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    let detail = format!(
                        "{engine} cannot start TCP {image}: {stderr}; `ci/valkey/fetch.sh` pulls it"
                    );
                    return Err(if is_bind_conflict_text(&stderr) {
                        ContainerStartFailure::BindConflict { detail }
                    } else {
                        ContainerStartFailure::Fatal { detail }
                    });
                }
                let valkey = Self {
                    engine,
                    container: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                    endpoint: ValkeyEndpoint::Tcp(addr),
                    _socket_dir: None,
                };
                let outcome = valkey.wait_listening_outcome();
                classify_wait_outcome("Valkey TCP", outcome)?;
                Ok(valkey)
            })
            .unwrap_or_else(|failure| panic!("{}", failure.detail()))
        }

        #[cfg(target_os = "macos")]
        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .expect("a free loopback TCP port is available for Valkey");
            let addr = listener.local_addr().expect("bound listener has addr");
            drop(listener);
            let port = addr.port().to_string();
            let child = spawn_macos_tcp(&port);
            let valkey = Self {
                child: Some(child),
                endpoint: ValkeyEndpoint::Tcp(addr),
                _socket_dir: None,
            };
            valkey.wait_listening();
            valkey
        }
    }

    /// The URL the `redis` client connects to.
    #[must_use]
    pub fn url(&self) -> String {
        match &self.endpoint {
            ValkeyEndpoint::Unix(socket) => format!("redis+unix://{}", socket.display()),
            ValkeyEndpoint::Tcp(addr) => format!("redis://{addr}"),
        }
    }

    /// The loopback TCP address when started via [`Valkey::start_tcp`].
    #[must_use]
    pub fn addr(&self) -> Option<SocketAddr> {
        match &self.endpoint {
            ValkeyEndpoint::Unix(_) => None,
            ValkeyEndpoint::Tcp(addr) => Some(*addr),
        }
    }

    /// Stops the Valkey container/process mid-run without removing it, so
    /// [`Valkey::restart`] can start it again at the same endpoint (ADR 0060).
    ///
    /// # Panics
    ///
    /// If stopping the container fails.
    pub fn stop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            let output = run(Command::new(self.engine).args(["stop", "-t", "1", &self.container]));
            assert!(
                output.status.success(),
                "{} stop failed: {}",
                self.engine,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            if let ValkeyEndpoint::Unix(socket) = &self.endpoint {
                let _ = std::fs::remove_file(socket);
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let ValkeyEndpoint::Unix(socket) = &self.endpoint {
                let _ = std::fs::remove_file(socket);
            }
        }
    }

    /// Starts a previously stopped Valkey container/process again and waits
    /// until it is listening (ADR 0060).
    ///
    /// # Panics
    ///
    /// If starting fails or Valkey does not listen within its deadline.
    pub fn restart(&mut self) {
        #[cfg(target_os = "linux")]
        {
            let output = run(Command::new(self.engine).args(["start", &self.container]));
            assert!(
                output.status.success(),
                "{} start failed: {}",
                self.engine,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        #[cfg(target_os = "macos")]
        {
            let child = match &self.endpoint {
                ValkeyEndpoint::Unix(socket) => spawn_macos_unix(socket),
                ValkeyEndpoint::Tcp(addr) => spawn_macos_tcp(&addr.port().to_string()),
            };
            self.child = Some(child);
        }
        self.wait_listening();
    }

    /// The server's `INFO` of `section`, read with `valkey-cli`, so a test
    /// checks what the server saw.
    ///
    /// # Panics
    ///
    /// If `valkey-cli` fails.
    #[must_use]
    pub fn info(&self, section: &str) -> String {
        #[cfg(target_os = "linux")]
        let output = match &self.endpoint {
            ValkeyEndpoint::Unix(_) => run(Command::new(self.engine)
                .args(["exec", &self.container, "valkey-cli", "-s"])
                .args(["/run/valkey/valkey.sock", "INFO", section])),
            ValkeyEndpoint::Tcp(addr) => run(Command::new(self.engine).args([
                "exec",
                &self.container,
                "valkey-cli",
                "-h",
                "127.0.0.1",
                "-p",
                &addr.port().to_string(),
                "INFO",
                section,
            ])),
        };
        #[cfg(target_os = "macos")]
        let output = match &self.endpoint {
            ValkeyEndpoint::Unix(socket) => run(Command::new("valkey-cli")
                .arg("-s")
                .arg(socket)
                .args(["INFO", section])),
            ValkeyEndpoint::Tcp(addr) => run(Command::new("valkey-cli").args([
                "-h",
                "127.0.0.1",
                "-p",
                &addr.port().to_string(),
                "INFO",
                section,
            ])),
        };
        assert!(
            output.status.success(),
            "valkey-cli INFO {section}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        String::from_utf8_lossy(&output.stdout).replace('\r', "")
    }

    fn probe_endpoint(&self) -> ProbeOutcome {
        match &self.endpoint {
            ValkeyEndpoint::Unix(socket) => {
                if socket.exists() {
                    ProbeOutcome::Ready
                } else {
                    ProbeOutcome::NotReady(format!(
                        "unix socket {} not created yet",
                        socket.display()
                    ))
                }
            }
            ValkeyEndpoint::Tcp(addr) => probe_ping(*addr),
        }
    }

    #[cfg(target_os = "linux")]
    fn wait_listening_outcome(&self) -> WaitOutcome {
        wait_for_readiness(
            START_DEADLINE,
            LISTEN_POLL,
            || self.probe_endpoint(),
            || container_state(self.engine, &self.container),
            || self.logs(),
        )
    }

    fn wait_listening(&self) {
        #[cfg(target_os = "linux")]
        {
            if let Err(failure) = classify_wait_outcome("Valkey", self.wait_listening_outcome()) {
                panic!("{}", failure.detail());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let started = Instant::now();
            loop {
                let last_probe = match self.probe_endpoint() {
                    ProbeOutcome::Ready => return,
                    ProbeOutcome::NotReady(detail) => detail,
                };
                assert!(
                    started.elapsed() < START_DEADLINE,
                    "Valkey did not listen within {START_DEADLINE:?} (last probe: {last_probe}): {}",
                    self.logs()
                );
                std::thread::sleep(LISTEN_POLL);
            }
        }
    }

    fn logs(&self) -> String {
        #[cfg(target_os = "linux")]
        {
            container_logs(self.engine, &self.container)
        }
        #[cfg(target_os = "macos")]
        {
            String::from("(valkey-server process)")
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_macos_unix(socket: &std::path::Path) -> std::process::Child {
    Command::new("valkey-server")
        .args(["--port", "0", "--unixsocket"])
        .arg(socket)
        .args([
            "--unixsocketperm",
            "700",
            "--save",
            "",
            "--appendonly",
            "no",
        ])
        .spawn()
        .expect("Homebrew `valkey-server` starts (`brew install valkey`)")
}

#[cfg(target_os = "macos")]
fn spawn_macos_tcp(port: &str) -> std::process::Child {
    Command::new("valkey-server")
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            port,
            "--save",
            "",
            "--appendonly",
            "no",
        ])
        .spawn()
        .expect("Homebrew `valkey-server` starts (`brew install valkey`)")
}

impl Drop for Valkey {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            force_remove_container(self.engine, &self.container);
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// A 3-primary Valkey Cluster in a container on loopback ports (Linux, ADR
/// 0059): every primary binds `127.0.0.1` on a free non-ephemeral port pair
/// `(port, port + 10000)` below Linux's ephemeral range and is removed when
/// dropped.
#[cfg(target_os = "linux")]
pub struct ValkeyCluster {
    engine: &'static str,
    container: String,
    ports: [u16; 3],
}

#[cfg(target_os = "linux")]
impl ValkeyCluster {
    /// Starts a 3-node Cluster on free loopback ports.
    ///
    /// # Panics
    ///
    /// If no container engine answers, the image is missing, or the Cluster
    /// does not reach `cluster_state:ok` within its deadline.
    #[must_use]
    pub fn start(_env: &TestEnv) -> Self {
        let engine = container_engine();
        let image = image();
        retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |_attempt| {
            let ports = pick_cluster_ports();
            let args = valkey_cluster_run_args(ports, &image);
            let output = run(Command::new(engine).args(&args));
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let detail = format!(
                    "{engine} cannot start Cluster {image}: {stderr}; `ci/valkey/fetch.sh` pulls it"
                );
                return Err(if is_bind_conflict_text(&stderr) {
                    ContainerStartFailure::BindConflict { detail }
                } else {
                    ContainerStartFailure::Fatal { detail }
                });
            }
            let cluster = Self {
                engine,
                container: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                ports,
            };
            let outcome = cluster.wait_ready_outcome();
            classify_wait_outcome("Valkey Cluster", outcome)?;
            Ok(cluster)
        })
        .unwrap_or_else(|failure| panic!("{}", failure.detail()))
    }

    /// The `redis://127.0.0.1:<port>` seed URLs of all three primaries.
    #[must_use]
    pub fn urls(&self) -> Vec<String> {
        self.ports
            .iter()
            .map(|port| format!("redis://127.0.0.1:{port}"))
            .collect()
    }

    fn wait_ready_outcome(&self) -> WaitOutcome {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.ports[0]));
        wait_for_readiness(
            START_DEADLINE,
            READY_POLL,
            || probe_cluster_info(addr),
            || container_state(self.engine, &self.container),
            || container_logs(self.engine, &self.container),
        )
    }
}

#[cfg(target_os = "linux")]
impl Drop for ValkeyCluster {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.container);
    }
}

/// A 1-primary + 1-sentinel Valkey Sentinel deployment in a container on
/// loopback ports (Linux, ADRs 0053 and 0059): removed when dropped.
#[cfg(target_os = "linux")]
pub struct ValkeySentinel {
    engine: &'static str,
    container: String,
    primary_port: u16,
    sentinel_port: u16,
    service: String,
}

#[cfg(target_os = "linux")]
impl ValkeySentinel {
    /// Starts a Valkey primary monitored by one Valkey Sentinel for `service`
    /// on free loopback ports.
    ///
    /// # Panics
    ///
    /// If no container engine answers, the image is missing, or Sentinel does
    /// not answer `SENTINEL get-master-addr-by-name <service>` within its
    /// deadline.
    #[must_use]
    pub fn start(_env: &TestEnv, service: &str) -> Self {
        let engine = container_engine();
        let image = image();
        retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |_attempt| {
            let primary_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .expect("a free loopback TCP port for Valkey primary");
            let sentinel_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .expect("a free loopback TCP port for Valkey sentinel");
            let primary_port = primary_listener
                .local_addr()
                .expect("bound primary listener has addr")
                .port();
            let sentinel_port = sentinel_listener
                .local_addr()
                .expect("bound sentinel listener has addr")
                .port();
            drop(primary_listener);
            drop(sentinel_listener);

            let args = valkey_sentinel_run_args(primary_port, sentinel_port, service, &image);
            let output = run(Command::new(engine).args(&args));
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let detail = format!(
                    "{engine} cannot start Sentinel {image}: {stderr}; `ci/valkey/fetch.sh` pulls it"
                );
                return Err(if is_bind_conflict_text(&stderr) {
                    ContainerStartFailure::BindConflict { detail }
                } else {
                    ContainerStartFailure::Fatal { detail }
                });
            }
            let sentinel = Self {
                engine,
                container: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                primary_port,
                sentinel_port,
                service: service.to_owned(),
            };
            let outcome = sentinel.wait_ready_outcome();
            classify_wait_outcome("Valkey Sentinel", outcome)?;
            Ok(sentinel)
        })
        .unwrap_or_else(|failure| panic!("{}", failure.detail()))
    }

    /// The `redis://127.0.0.1:<port>` URL of the Sentinel node.
    #[must_use]
    pub fn sentinel_url(&self) -> String {
        format!("redis://127.0.0.1:{}", self.sentinel_port)
    }

    /// The Sentinel port on `127.0.0.1`.
    #[must_use]
    pub const fn sentinel_port(&self) -> u16 {
        self.sentinel_port
    }

    /// The primary port on `127.0.0.1`.
    #[must_use]
    pub const fn primary_port(&self) -> u16 {
        self.primary_port
    }

    fn wait_ready_outcome(&self) -> WaitOutcome {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.sentinel_port));
        wait_for_readiness(
            START_DEADLINE,
            READY_POLL,
            || probe_sentinel_master(addr, &self.service, self.primary_port),
            || container_state(self.engine, &self.container),
            || container_logs(self.engine, &self.container),
        )
    }
}

#[cfg(target_os = "linux")]
impl Drop for ValkeySentinel {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.container);
    }
}

/// Lowest port reserved for a Valkey Cluster primary (`17_000..22_000`).
/// Keeps every primary port and its `+ 10_000` cluster bus port
/// (`27_000..32_000`) disjoint and strictly below Linux's default ephemeral
/// range (`32_768..60_999`), avoiding `bind(0)` collisions under parallel test
/// runs.
#[cfg(target_os = "linux")]
const CLUSTER_PORT_BASE: u16 = 17_000;

/// Width of the Valkey Cluster primary port pool (`17_000..22_000`).
#[cfg(target_os = "linux")]
const CLUSTER_PORT_SPAN: u16 = 5_000;

/// Fixed offset Valkey adds to a primary port for its cluster bus socket.
#[cfg(target_os = "linux")]
const CLUSTER_BUS_OFFSET: u16 = 10_000;

/// Picks three distinct loopback ports in `17_000..22_000` whose cluster bus
/// ports (`port + 10_000`, in `27_000..32_000`) are also unbound.
#[cfg(target_os = "linux")]
fn pick_cluster_ports() -> [u16; 3] {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;

    let seed = RandomState::new().hash_one((std::process::id(), Instant::now()));
    let start_offset = u16::try_from(seed % u64::from(CLUSTER_PORT_SPAN))
        .expect("invariant: remainder modulo CLUSTER_PORT_SPAN fits in u16");

    let mut chosen = Vec::with_capacity(3);
    let mut held = Vec::with_capacity(6);
    for step in 0..CLUSTER_PORT_SPAN {
        if chosen.len() == 3 {
            break;
        }
        let port = CLUSTER_PORT_BASE + (start_offset + step) % CLUSTER_PORT_SPAN;
        let Ok(primary) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
            continue;
        };
        let Ok(bus) = TcpListener::bind((Ipv4Addr::LOCALHOST, port + CLUSTER_BUS_OFFSET)) else {
            continue;
        };
        chosen.push(port);
        held.push(primary);
        held.push(bus);
    }
    assert_eq!(
        chosen.len(),
        3,
        "could not reserve 3 free cluster port pairs in {CLUSTER_PORT_BASE}..{}",
        CLUSTER_PORT_BASE + CLUSTER_PORT_SPAN
    );
    drop(held);
    [chosen[0], chosen[1], chosen[2]]
}

/// `repository@digest` from the pin file.
#[cfg(target_os = "linux")]
fn image() -> String {
    let pin: toml::Table = toml::from_str(IMAGE_FILE).expect("ci/valkey/image.toml is TOML");
    let field = |name: &str| {
        pin.get(name)
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| panic!("ci/valkey/image.toml names its {name}"))
            .to_owned()
    };
    format!("{}@{}", field("repository"), field("digest"))
}

fn run(command: &mut Command) -> Output {
    command.output().expect("the container engine starts")
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::collections::HashSet;

    use crate::container::{CONTAINER_STOP_TIMEOUT_SECS, TEST_CONTAINER_LABEL};

    use super::*;

    #[test]
    fn pick_cluster_ports_returns_three_distinct_non_ephemeral_pairs() {
        const LINUX_EPHEMERAL_MIN: u16 = 32_768;

        let ports = pick_cluster_ports();
        let primaries: HashSet<u16> = ports.into_iter().collect();
        assert_eq!(
            primaries.len(),
            3,
            "primary ports must be distinct: {ports:?}"
        );

        let mut all_ports = primaries;
        for port in ports {
            assert!(
                (CLUSTER_PORT_BASE..CLUSTER_PORT_BASE + CLUSTER_PORT_SPAN).contains(&port),
                "primary port {port} must stay in {CLUSTER_PORT_BASE}..{}",
                CLUSTER_PORT_BASE + CLUSTER_PORT_SPAN
            );
            let bus = port + CLUSTER_BUS_OFFSET;
            assert!(
                bus < LINUX_EPHEMERAL_MIN,
                "cluster bus port {bus} must stay below Linux's ephemeral range ({LINUX_EPHEMERAL_MIN})"
            );
            assert!(
                all_ports.insert(bus),
                "cluster bus port {bus} must not collide with any primary or other bus port: {ports:?}"
            );
        }
        assert_eq!(all_ports.len(), 6);
    }

    #[test]
    fn wait_for_readiness_fails_fast_on_early_exit_and_captures_timeout_probe() {
        let started = Instant::now();
        let exited = wait_for_readiness(
            Duration::from_secs(10),
            Duration::from_millis(50),
            || ProbeOutcome::NotReady("connect refused".to_owned()),
            || ContainerState::Exited { exit_code: Some(1) },
            || "bind: Address already in use".to_owned(),
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "early exit must not wait for the readiness deadline"
        );
        assert_eq!(
            exited,
            WaitOutcome::Exited {
                exit_code: Some(1),
                logs: "bind: Address already in use".to_owned(),
            }
        );

        let timed_out = wait_for_readiness(
            Duration::from_millis(10),
            Duration::from_millis(5),
            || ProbeOutcome::NotReady("cluster_state:fail".to_owned()),
            || ContainerState::Running,
            || "still forming cluster".to_owned(),
        );
        assert_eq!(
            timed_out,
            WaitOutcome::TimedOut {
                last_probe: "cluster_state:fail".to_owned(),
                logs: "still forming cluster".to_owned(),
            }
        );
    }

    #[test]
    fn bind_conflict_exit_retries_while_non_bind_exit_fails_immediately() {
        let mut attempts = 0;
        let recovered = retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |attempt| {
            attempts = attempt;
            let outcome = if attempt < 2 {
                WaitOutcome::Exited {
                    exit_code: Some(1),
                    logs: "Could not create server TCP listening socket 127.0.0.1:41234: bind: Address already in use".to_owned(),
                }
            } else {
                WaitOutcome::Ready
            };
            classify_wait_outcome("Valkey TCP", outcome)?;
            Ok(attempt)
        });
        assert_eq!(recovered, Ok(2));
        assert_eq!(attempts, 2);

        let mut fatal_attempts = 0;
        let fatal = retry_on_bind_conflict(MAX_CONTAINER_BIND_ATTEMPTS, |attempt| {
            fatal_attempts = attempt;
            let outcome = WaitOutcome::Exited {
                exit_code: Some(1),
                logs: "Fatal error: unrecognized configuration directive".to_owned(),
            };
            classify_wait_outcome("Valkey TCP", outcome)
        });
        assert_eq!(fatal_attempts, 1);
        assert!(matches!(fatal, Err(ContainerStartFailure::Fatal { .. })));
    }

    #[rstest::rstest]
    #[case::unix(valkey_unix_run_args(
        Path::new("/tmp/valkey-sock"),
        "docker.io/valkey/valkey@sha256:deadbeef",
    ))]
    #[case::tcp(valkey_tcp_run_args(17_001, "docker.io/valkey/valkey@sha256:deadbeef"))]
    #[case::cluster(valkey_cluster_run_args(
        [17_001, 17_002, 17_003],
        "docker.io/valkey/valkey@sha256:deadbeef",
    ))]
    #[case::sentinel(valkey_sentinel_run_args(
        17_001,
        17_002,
        "mymaster",
        "docker.io/valkey/valkey@sha256:deadbeef",
    ))]
    fn valkey_run_arg_builders_attach_test_label_and_stop_timeout(#[case] args: Vec<String>) {
        let label_pos = args
            .iter()
            .position(|arg| arg == "--label")
            .expect("--label flag present");
        assert_eq!(
            args.get(label_pos + 1).map(String::as_str),
            Some(TEST_CONTAINER_LABEL)
        );
        let timeout_pos = args
            .iter()
            .position(|arg| arg == "--stop-timeout")
            .expect("--stop-timeout flag present");
        assert_eq!(
            args.get(timeout_pos + 1).map(String::as_str),
            Some(CONTAINER_STOP_TIMEOUT_SECS)
        );
    }

    /// Podman refuses `--dns` with `--network none` (`conflicting options`),
    /// so the offline Unix-socket container must never carry a DNS option,
    /// even inside the egress network namespace (`GOODFETCH_EGRESS_NETNS`).
    /// Only the offline builder adds `--network none`, so this fails with or
    /// without that variable if the caller switches builders.
    #[test]
    fn valkey_unix_run_args_never_pass_dns_to_an_offline_container() {
        let args = valkey_unix_run_args(
            Path::new("/tmp/valkey-sock"),
            "docker.io/valkey/valkey@sha256:deadbeef",
        );
        let network_none = args
            .windows(2)
            .filter(|pair| pair[0] == "--network" && pair[1] == "none")
            .count();
        assert_eq!(
            network_none, 1,
            "the Unix-socket container runs offline, with one network option: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("--dns")),
            "an offline container must not carry a DNS option: {args:?}"
        );
    }

    #[test]
    fn valkey_cluster_script_traps_sigterm_without_tail_dev_null() {
        let script = valkey_cluster_script([17_001, 17_002, 17_003]);
        assert!(
            script.contains("trap 'exit 0' TERM INT"),
            "cluster script must trap TERM so PID 1 exits cleanly"
        );
        assert!(
            !script.contains("tail -f /dev/null"),
            "cluster script must not exec tail -f /dev/null as PID 1"
        );
    }
}

#[cfg(test)]
mod socket_tests {
    use super::short_unix_socket_dir;

    #[test]
    fn short_unix_socket_dir_stays_under_darwin_sun_len_and_cleans_up_on_drop() {
        const DARWIN_SUN_LEN: usize = 104;

        let dir = short_unix_socket_dir();
        let path = dir.path().to_path_buf();
        let socket = path.join("valkey.sock");
        assert!(path.exists());
        assert!(
            socket.as_os_str().len() < DARWIN_SUN_LEN,
            "socket path {} ({} bytes) must fit Darwin SUN_LEN ({DARWIN_SUN_LEN})",
            socket.display(),
            socket.as_os_str().len()
        );
        drop(dir);
        assert!(
            !path.exists(),
            "socket dir {} must be removed on drop",
            path.display()
        );
    }
}
