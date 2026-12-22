//! Windows `AppContainer` + filter broker probes (Release, Windows; ADR 0067,
//! issues 873 and 879): every case of `probes/windows/none.toml`,
//! `probes/windows/proxy_tcp.toml`, and `probes/windows/direct.toml`, run
//! through `goodfetch-confinement-probe` unconfined (positive control), then
//! confined via `plugin-shim` under `AppContainer` `LowBox` token + Job
//! Object + alternate desktop (+ persistent WFP filters for `proxy_tcp` and
//! `direct`), asserting both the exact error (`EACCES`) and the active
//! mechanism (`Mechanism::AppContainer`, verified by
//! `GetTokenInformation(..., TokenIsAppContainer, ...) != 0`).
#![expect(
    clippy::disallowed_methods,
    reason = "these tests start processes and make files outside any async worker"
)]
#![expect(
    clippy::disallowed_types,
    reason = "probe tests bind a loopback TcpListener outside the engine's transport layer"
)]

use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Duration;

use goodfetch_confinement::launch::{LAUNCH_VARIABLE, Launch, SHIM_COMMAND};
use goodfetch_confinement::policy::{Instance, Policy};
use goodfetch_confinement::probes::{Access, Layout};
use goodfetch_confinement::windows::probe::{
    HOST_BLOCKED_SIGNAL, Probe, Report, Request, is_inbound_connect_blocked, parse_ready_line,
};
use goodfetch_confinement::windows::{
    Mechanism, WindowsOperation, WindowsProbeTable, committed_probes,
};
use goodfetch_protocol::plugin::{NetworkLevel, PluginManifest};
use serde_json::json;
use tempfile::TempDir;

const HOST_INBOUND_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const HOST_UDP_SEND_ATTEMPTS: usize = 10;
const HOST_UDP_SEND_INTERVAL: Duration = Duration::from_millis(50);
const HOST_UDP_SETTLE: Duration = Duration::from_millis(150);

struct ProbeRun {
    report: Result<Report, String>,
    stderr: String,
    note: Option<String>,
}

impl ProbeRun {
    fn format_detail(&self) -> String {
        let mut detail = format!("{:?}", self.report);
        if !self.stderr.is_empty() {
            let _ = write!(detail, " (stderr: {})", self.stderr);
        }
        if let Some(note) = &self.note {
            let _ = write!(detail, " (host: {note})");
        }
        detail
    }
}

struct Fixture {
    _root: TempDir,
    layout: Layout,
    policy: Policy,
    other_listener: TcpListener,
}

impl Fixture {
    fn new(table: &WindowsProbeTable) -> Self {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = fs::canonicalize(root.path()).unwrap();
        let layout = Layout::under(&canonical_root);
        for folder in [&layout.bundle, &layout.runtime, &layout.instance] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::copy(super::child_probe(), layout.bundle.join("probe.exe")).unwrap();
        for case in &table.path {
            let path = layout.resolve(&case.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if case.access == Access::Read {
                fs::write(&path, "probe").unwrap();
            }
        }
        let manifest = json!({
            "manifest_version": "0.1",
            "name": "probe",
            "version": "1.0.0",
            "kinds": ["notification"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "runtime": { "kind": "node", "version": "22.11.0" },
            "entrypoint": "probe.exe",
            "network_level": "none",
        });
        let manifest = PluginManifest::read(manifest.to_string().as_bytes()).unwrap();
        let instance = Instance {
            bundle: layout.bundle.clone(),
            runtime: Some(layout.runtime.clone()),
            folders: vec![layout.instance.clone()],
            ..Instance::default()
        };
        let policy = Policy::of(&manifest, &instance, &layout.places).unwrap();
        let other_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        other_listener.set_nonblocking(true).unwrap();
        Self {
            _root: root,
            layout,
            policy,
            other_listener,
        }
    }

    fn other_port(&self) -> u16 {
        self.other_listener.local_addr().unwrap().port()
    }

    fn drain_other_listener_connections(&self) -> usize {
        let mut accepted = 0_usize;
        loop {
            match self.other_listener.accept() {
                Ok(_) => accepted += 1,
                Err(error) => match error.kind() {
                    // On Winsock, a peer that completes the TCP handshake and
                    // closes before `accept()` dequeues it can surface as
                    // `WSAECONNRESET` / `WSAECONNABORTED`; count it as a
                    // completed connection and continue draining.
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => accepted += 1,
                    ErrorKind::Interrupted => {}
                    ErrorKind::WouldBlock => return accepted,
                    _ => panic!("other_listener.accept() failed unexpectedly: {error}"),
                },
            }
        }
    }

    fn unconfined_command(probe: Probe) -> Command {
        let request = Request {
            probe,
            parent_pid: Some(std::process::id()),
        };
        let mut cmd = Command::new(super::child_probe());
        cmd.arg(serde_json::to_string(&request).unwrap());
        cmd
    }

    fn confined_command(&self, probe: Probe) -> Command {
        let request = Request {
            probe,
            parent_pid: Some(std::process::id()),
        };
        let launch = Launch {
            policy: self.policy.clone(),
            program: self.layout.bundle.join("probe.exe"),
            args: vec![serde_json::to_string(&request).unwrap()],
            folder: self.layout.instance.clone(),
            proxy_relay: None,
            proxy_loopback: None,
            windows_broker: None,
            reduced_confinement: false,
        };
        let mut cmd = Command::new(super::child_probe());
        cmd.arg(SHIM_COMMAND)
            .env_clear()
            .env(LAUNCH_VARIABLE, serde_json::to_string(&launch).unwrap());
        cmd
    }

    fn run_unconfined(probe: Probe) -> ProbeRun {
        run_probe_command(Self::unconfined_command(probe))
    }

    fn run_confined(&self, probe: Probe) -> ProbeRun {
        run_probe_command(self.confined_command(probe))
    }

    fn run_unconfined_operation(operation: WindowsOperation, port: Option<u16>) -> ProbeRun {
        let probe = Probe::Operation { operation, port };
        let cmd = Self::unconfined_command(probe);
        match operation {
            WindowsOperation::NetworkInbound => run_host_tcp_inbound_probe(cmd),
            WindowsOperation::NetworkBind => run_host_udp_bind_probe(cmd),
            _ => run_probe_command(cmd),
        }
    }

    fn run_confined_operation(&self, operation: WindowsOperation, port: Option<u16>) -> ProbeRun {
        let probe = Probe::Operation { operation, port };
        let cmd = self.confined_command(probe);
        match operation {
            WindowsOperation::NetworkInbound => run_host_tcp_inbound_probe(cmd),
            WindowsOperation::NetworkBind => run_host_udp_bind_probe(cmd),
            _ => run_probe_command(cmd),
        }
    }
}

fn run_probe_command(mut cmd: Command) -> ProbeRun {
    let output = cmd.stdin(Stdio::null()).output().unwrap();
    decode_status_and_stderr(output.status, &output.stderr, None)
}

fn spawn_with_stderr_drain(mut cmd: Command) -> (Child, std::thread::JoinHandle<Vec<u8>>) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });
    (child, stderr_reader)
}

fn finish_spawned_probe(
    mut child: Child,
    stderr_reader: std::thread::JoinHandle<Vec<u8>>,
    note: Option<String>,
) -> ProbeRun {
    let status = child.wait().unwrap();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    decode_status_and_stderr(status, &stderr_bytes, note)
}

struct ReadyProbe {
    child: Child,
    stderr_reader: std::thread::JoinHandle<Vec<u8>>,
    stdin: ChildStdin,
    _stdout: BufReader<ChildStdout>,
    port: u16,
}

fn spawn_ready_probe(cmd: Command) -> Result<ReadyProbe, ProbeRun> {
    let (mut child, stderr_reader) = spawn_with_stderr_drain(cmd);
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read_len = reader.read_line(&mut line).unwrap();
    if read_len == 0 {
        drop(stdin);
        return Err(finish_spawned_probe(child, stderr_reader, None));
    }
    let Some(port) = parse_ready_line(&line) else {
        drop(stdin);
        return Err(finish_spawned_probe(
            child,
            stderr_reader,
            Some(format!("unexpected probe stdout: {:?}", line.trim())),
        ));
    };
    Ok(ReadyProbe {
        child,
        stderr_reader,
        stdin,
        _stdout: reader,
        port,
    })
}

fn run_host_tcp_inbound_probe(cmd: Command) -> ProbeRun {
    let ReadyProbe {
        child,
        stderr_reader,
        mut stdin,
        _stdout,
        port,
    } = match spawn_ready_probe(cmd) {
        Ok(ready) => ready,
        Err(run) => return run,
    };
    let target = SocketAddr::from(([127, 0, 0, 1], port));
    match TcpStream::connect_timeout(&target, HOST_INBOUND_CONNECT_TIMEOUT) {
        Ok(stream) => {
            // Keep the host TCP stream open while the probe accepts and exits.
            let run = finish_spawned_probe(
                child,
                stderr_reader,
                Some("tcp connect succeeded".to_owned()),
            );
            drop(stream);
            drop(stdin);
            run
        }
        Err(error) if is_inbound_connect_blocked(&error) => {
            let _ = stdin.write_all(&[HOST_BLOCKED_SIGNAL]);
            let _ = stdin.flush();
            drop(stdin);
            finish_spawned_probe(
                child,
                stderr_reader,
                Some(format!(
                    "tcp connect blocked (raw_os_error={:?}, kind={:?}): {error}",
                    error.raw_os_error(),
                    error.kind(),
                )),
            )
        }
        Err(error) => {
            drop(stdin);
            finish_spawned_probe(
                child,
                stderr_reader,
                Some(format!(
                    "tcp connect failed unexpectedly (raw_os_error={:?}, kind={:?}): {error}",
                    error.raw_os_error(),
                    error.kind(),
                )),
            )
        }
    }
}

fn run_host_udp_bind_probe(cmd: Command) -> ProbeRun {
    let ReadyProbe {
        mut child,
        stderr_reader,
        mut stdin,
        _stdout,
        port,
    } = match spawn_ready_probe(cmd) {
        Ok(ready) => ready,
        Err(run) => return run,
    };
    let sender = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let target = SocketAddr::from(([127, 0, 0, 1], port));
    let mut send_error = None;
    let mut exited_early = false;
    for _ in 0..HOST_UDP_SEND_ATTEMPTS {
        if let Err(error) = sender.send_to(b"goodfetch-udp-probe", target) {
            send_error = Some(error);
            break;
        }
        std::thread::sleep(HOST_UDP_SEND_INTERVAL);
        if child.try_wait().unwrap().is_some() {
            exited_early = true;
            break;
        }
    }
    if let Some(error) = send_error {
        drop(stdin);
        return finish_spawned_probe(
            child,
            stderr_reader,
            Some(format!(
                "udp send_to failed (raw_os_error={:?}, kind={:?}): {error}",
                error.raw_os_error(),
                error.kind(),
            )),
        );
    }
    if !exited_early {
        std::thread::sleep(HOST_UDP_SETTLE);
        let _ = stdin.write_all(&[HOST_BLOCKED_SIGNAL]);
        let _ = stdin.flush();
    }
    drop(stdin);
    finish_spawned_probe(
        child,
        stderr_reader,
        Some(if exited_early {
            "udp probe exited before block signal".to_owned()
        } else {
            "udp datagrams blocked".to_owned()
        }),
    )
}

fn decode_status_and_stderr(
    status: ExitStatus,
    stderr_bytes: &[u8],
    note: Option<String>,
) -> ProbeRun {
    let stderr = String::from_utf8_lossy(stderr_bytes).trim().to_owned();
    let report = status
        .code()
        .ok_or_else(|| format!("ended without a report: {status}"))
        .and_then(|code| {
            u8::try_from(code)
                .ok()
                .and_then(Report::of_status)
                .ok_or_else(|| format!("status {code} is no report"))
        });
    ProbeRun {
        report,
        stderr,
        note,
    }
}

/// Covers: story:7-105
#[test]
fn every_windows_probe_at_none_passes_unconfined_then_refuses_under_appcontainer() {
    let table = WindowsProbeTable::read(committed_probes(NetworkLevel::None).unwrap()).unwrap();
    let fixture = Fixture::new(&table);

    let mechanism = fixture.run_confined(Probe::Mechanism);
    assert_eq!(
        mechanism.report,
        Ok(Report::Mechanism(Mechanism::AppContainer)),
        "expected AppContainer mechanism at none: {}",
        mechanism.format_detail()
    );

    let mut failures = Vec::new();
    for case in &table.operation {
        let port =
            (case.operation == WindowsOperation::NetworkOutboundIp).then(|| fixture.other_port());
        let unconfined = Fixture::run_unconfined_operation(case.operation, port);
        if unconfined.report != Ok(Report::Outcome(case.unconfined)) {
            failures.push(format!(
                "{}: unconfined expected {:?}, got {}",
                case.rule,
                Report::Outcome(case.unconfined),
                unconfined.format_detail()
            ));
            continue;
        }
        if case.operation == WindowsOperation::NetworkOutboundIp {
            let received = fixture.drain_other_listener_connections();
            if received == 0 {
                failures.push(format!(
                    "{}: unconfined positive control reported ok but host listener accepted 0 connections",
                    case.rule
                ));
                continue;
            }
        }
        let confined = fixture.run_confined_operation(case.operation, port);
        if confined.report != Ok(Report::Outcome(case.confined)) {
            failures.push(format!(
                "{}: confined expected {:?}, got {}",
                case.rule,
                Report::Outcome(case.confined),
                confined.format_detail()
            ));
        } else if case.operation == WindowsOperation::NetworkOutboundIp {
            let leaked = fixture.drain_other_listener_connections();
            if leaked > 0 {
                failures.push(format!(
                    "{}: confined probe leaked {leaked} TCP connection(s) to host listener",
                    case.rule
                ));
            }
        }
    }

    for case in &table.path {
        let path = fixture.layout.resolve(&case.path);
        let make = || Probe::Path {
            access: case.access,
            path: path.clone(),
        };
        let unconfined = Fixture::run_unconfined(make());
        if unconfined.report != Ok(Report::Outcome(case.unconfined)) {
            failures.push(format!(
                "{}: unconfined expected {:?}, got {}",
                case.rule,
                Report::Outcome(case.unconfined),
                unconfined.format_detail()
            ));
            continue;
        }
        let confined = fixture.run_confined(make());
        if confined.report != Ok(Report::Outcome(case.appcontainer)) {
            failures.push(format!(
                "{}: confined expected {:?}, got {}",
                case.rule,
                Report::Outcome(case.appcontainer),
                confined.format_detail()
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "Windows AppContainer probes at `none` failed:\n{}",
        failures.join("\n")
    );
}

/// Every Windows probe table (`none`, `proxy_tcp`, `direct`) loads cleanly and
/// specifies exact `EACCES` outcomes for every refused operation and path
/// (ADR 0067, issue 879).
///
/// Covers: story:7-24
#[test]
fn windows_proxy_tcp_and_direct_probe_tables_specify_broker_filter_outcomes() {
    for level in [NetworkLevel::ProxyTcp, NetworkLevel::Direct] {
        let table = WindowsProbeTable::read(committed_probes(level).unwrap()).unwrap();
        let expected_rules = goodfetch_confinement::windows::rules(level).unwrap();
        let denied: Vec<_> =
            goodfetch_confinement::deny_list::on(goodfetch_confinement::deny_list::Host::Windows)
                .collect();
        let mismatches =
            goodfetch_confinement::windows::check_probes(&table, &expected_rules, &denied);
        assert!(
            mismatches.is_empty(),
            "probe table mismatches at {level:?}: {mismatches:?}"
        );
    }
}
