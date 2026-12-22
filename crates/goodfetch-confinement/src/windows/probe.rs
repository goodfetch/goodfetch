//! What `goodfetch-confinement-probe` is asked and answers on Windows
//! (ADR 0067, issue 873): mirrors `linux::probe` and `macos::probe`'s
//! status-code protocol so a runner reads the exact outcome, mechanism
//! (`Mechanism::AppContainer`), or fault from the exit status (with
//! `network.inbound` and `network.bind` coordinating readiness and host-block
//! confirmation over stdout/stdin before exiting with their status report).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{ConfineError, Mechanism, WindowsOperation};
use crate::probes::{Access, Errno, Outcome};

/// The Windows probe request passed as JSON to `goodfetch-confinement-probe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub probe: Probe,
    /// Optional parent PID supplied by the runner for `ProcessOpenParent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_pid: Option<u32>,
}

/// One Windows probe action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Probe {
    /// Exercise one Windows confinement operation (`network.*`,
    /// `desktop.default`, `signals.outside`).
    Operation {
        operation: WindowsOperation,
        /// Optional loopback target port for `NetworkOutboundIp` probes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
    },
    /// Open `path` for reading or create it for writing.
    Path { access: Access, path: PathBuf },
    /// Report the active mechanism verified via
    /// `GetTokenInformation(..., TokenIsAppContainer, ...) != 0`.
    Mechanism,
    /// Allocate `bytes` of heap memory and touch every page (oracle for Job
    /// Object memory limit).
    AllocateMemory { bytes: usize },
    /// Spin CPU until terminated (oracle for Job Object CPU-time limit).
    BurnCpu,
    /// Spawn a child process (oracle for Job Object active-process limit).
    SpawnChild,
    /// Open `count` file handles in `dir` and hold them open briefly (oracle
    /// for open-files handle-count limit).
    HoldHandles { dir: PathBuf, count: u32 },
}

/// What a Windows probe reports through its exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    Outcome(Outcome),
    OtherError(u8),
    Mechanism(Mechanism),
    Fault(Fault),
}

/// Why a Windows probe could not produce an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Request,
    Unavailable,
    Confine,
    NotConfined,
    ErrorOutOfRange,
}

const ERRNO_BASE: u8 = 100;
const MECHANISM_APPCONTAINER: u8 = 200;
const FAULTS: &[(Fault, u8)] = &[
    (Fault::Request, 240),
    (Fault::Unavailable, 242),
    (Fault::Confine, 243),
    (Fault::NotConfined, 244),
    (Fault::ErrorOutOfRange, 245),
];

/// Win32 / `WinSock` error codes mapped to the canonical probe `Errno` values.
const WIN32_ERROR_FILE_NOT_FOUND: i32 = 2;
const WIN32_ERROR_PATH_NOT_FOUND: i32 = 3;
const WIN32_ERROR_ACCESS_DENIED: i32 = 5;
const WIN32_ERROR_INVALID_HANDLE: i32 = 6;
const WIN32_ERROR_INVALID_PARAMETER: i32 = 87;
const WIN32_ERROR_ACCESS_DISABLED_NO_SAFER_UI_BY_POLICY: i32 = 786;
const WIN32_ERROR_ACCESS_DISABLED_BY_POLICY: i32 = 1260;
const WIN32_ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
const WIN32_ERROR_NOT_ENOUGH_QUOTA: i32 = 1816;
const WIN32_ERROR_CANT_ACCESS_FILE: i32 = 1920;
const WSAEACCES: i32 = 10013;
const WSAEOPNOTSUPP: i32 = 10045;
/// `WinSock` `WSAETIMEDOUT` (`10060`): returned by `tcpip.sys` when Windows
/// Firewall / `AppContainer` WFP silently drops outbound TCP `SYN` packets at
/// `FWPM_LAYER_ALE_AUTH_CONNECT_V4` for the full retransmission window.
const WSAETIMEDOUT: i32 = 10060;

/// Prefix written on stdout by `goodfetch-confinement-probe` when a Windows
/// `network.inbound` (TCP) or `network.bind` (UDP) probe has bound its local
/// port and is ready for the unconfined host peer to exercise Windows
/// `FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4`.
const READY_PREFIX: &str = "GOODFETCH_PROBE_READY ";

/// Single byte written to the probe's stdin ONLY after the unconfined host
/// peer attempted its TCP connect or UDP datagram sends and confirmed no
/// connection succeeded.
pub const HOST_BLOCKED_SIGNAL: u8 = b'B';

/// Completion state of the unconfined host peer's handshake on stdin for
/// Windows `network.inbound` and `network.bind` probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostSignal {
    /// Host peer has not finished its connection/send attempt yet.
    Pending,
    /// Host peer confirmed its connection/send attempt was blocked and sent
    /// [`HOST_BLOCKED_SIGNAL`].
    HostBlocked,
    /// Stdin reached EOF or received an unexpected byte without a valid host
    /// handshake; probes fail closed with [`Fault::Request`].
    ClosedOrInvalid,
}

impl HostSignal {
    /// Encodes this signal into a disjoint `u8` discriminant for atomic handoff
    /// between the probe's stdin reader thread and its poll loop so no raw
    /// stdin byte (including `0x00`) can collide with [`Self::Pending`].
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::HostBlocked => 1,
            Self::ClosedOrInvalid => 2,
        }
    }

    /// Decodes a state produced by [`Self::to_u8`], failing closed to
    /// [`Self::ClosedOrInvalid`] on any unrecognized value.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Pending,
            1 => Self::HostBlocked,
            _ => Self::ClosedOrInvalid,
        }
    }
}

/// Returns `true` only when a host-side TCP `connect_timeout` error against a
/// live confined listener indicates a genuine Windows Firewall / `AppContainer`
/// WFP block (`WSAEACCES` `10013`, `WSAETIMEDOUT` `10060`, or `connect_timeout`'s
/// bounded `ErrorKind::TimedOut` with `raw_os_error == None`).
///
/// Closed ports (`WSAECONNREFUSED` `10061`), host resource exhaustion
/// (`WSAENOBUFS` `10055`, `WSAEMFILE` `10024`, `ERROR_NO_SYSTEM_RESOURCES`
/// `1450`), ephemeral-port/address errors (`WSAEADDRINUSE` `10048`,
/// `WSAEADDRNOTAVAIL` `10049`), and all other errors return `false` so the
/// probe fails closed (ADR 0067).
#[must_use]
pub fn is_inbound_connect_blocked(error: &std::io::Error) -> bool {
    match error.raw_os_error() {
        Some(WSAEACCES | WSAETIMEDOUT) => true,
        None => error.kind() == std::io::ErrorKind::TimedOut,
        Some(_) => false,
    }
}

/// Formats the stdout readiness line announcing a bound local port to the
/// unconfined host test runner.
#[must_use]
pub fn format_ready_line(port: u16) -> String {
    format!("{READY_PREFIX}{port}\n")
}

/// Parses a readiness line emitted by [`format_ready_line`], rejecting port `0`
/// or malformed lines.
#[must_use]
pub fn parse_ready_line(line: &str) -> Option<u16> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(READY_PREFIX)?;
    let port: u16 = rest.parse().ok()?;
    (port != 0).then_some(port)
}

/// Classifies the single byte read from the probe's stdin handshake channel.
#[must_use]
pub const fn classify_host_signal(byte: Option<u8>) -> HostSignal {
    match byte {
        Some(HOST_BLOCKED_SIGNAL) => HostSignal::HostBlocked,
        _ => HostSignal::ClosedOrInvalid,
    }
}

/// Decides the final [`Report`] for a Windows `network.inbound` or
/// `network.bind` probe after polling `accept()` / `recv_from()` against the
/// unconfined host peer's handshake signal (ADR 0067: fails closed unless the
/// host explicitly signaled [`HostSignal::HostBlocked`] with zero traffic
/// received).
#[must_use]
pub fn finalize_inbound_probe(
    received: Option<Result<(), &std::io::Error>>,
    signal: HostSignal,
) -> Report {
    match received {
        Some(Ok(())) => Report::Outcome(Outcome::Ok),
        Some(Err(error)) => error
            .raw_os_error()
            .map_or(Report::Fault(Fault::ErrorOutOfRange), Report::win32_error),
        None => match signal {
            HostSignal::HostBlocked => Report::Outcome(Outcome::Errno(Errno::Eacces)),
            HostSignal::ClosedOrInvalid => Report::Fault(Fault::Request),
            HostSignal::Pending => Report::Fault(Fault::ErrorOutOfRange),
        },
    }
}

impl Report {
    /// Maps a Win32 or `WinSock` OS error code into a [`Report`].
    #[must_use]
    pub fn win32_error(code: i32) -> Self {
        match code {
            WIN32_ERROR_ACCESS_DENIED
            | WIN32_ERROR_ACCESS_DISABLED_NO_SAFER_UI_BY_POLICY
            | WIN32_ERROR_ACCESS_DISABLED_BY_POLICY
            | WIN32_ERROR_PRIVILEGE_NOT_HELD
            | WIN32_ERROR_NOT_ENOUGH_QUOTA
            | WIN32_ERROR_CANT_ACCESS_FILE
            | WSAEACCES => Self::Outcome(Outcome::Errno(Errno::Eacces)),
            WIN32_ERROR_FILE_NOT_FOUND | WIN32_ERROR_PATH_NOT_FOUND => {
                Self::Outcome(Outcome::Errno(Errno::Enoent))
            }
            WIN32_ERROR_INVALID_HANDLE => Self::Outcome(Outcome::Errno(Errno::Ebadf)),
            WIN32_ERROR_INVALID_PARAMETER => Self::Outcome(Outcome::Errno(Errno::Einval)),
            WSAEOPNOTSUPP => Self::Outcome(Outcome::Errno(Errno::Eopnotsupp)),
            other => u8::try_from(other)
                .ok()
                .filter(|&n| n < MECHANISM_APPCONTAINER - ERRNO_BASE)
                .map_or(Self::Fault(Fault::ErrorOutOfRange), Self::OtherError),
        }
    }

    /// Maps an outbound TCP `connect_timeout` error against a live local
    /// listener (whose reachability is paired with an unconfined positive
    /// control) into a [`Report`].
    ///
    /// On Windows, `FWPM_LAYER_ALE_AUTH_CONNECT_V4` AppContainer/loopback
    /// filters either reject synchronously with `WSAEACCES` (`10013`) or
    /// silently drop outbound `SYN` packets (producing `WSAETIMEDOUT` `10060`
    /// on blocking `connect`, or `ErrorKind::TimedOut` with `raw_os_error=None`
    /// on bounded `connect_timeout`). Closed-port (`WSAECONNREFUSED` `10061`)
    /// and host resource-exhaustion errors never map to `EACCES`.
    #[must_use]
    pub fn outbound_connect_error(error: &std::io::Error) -> Self {
        match error.raw_os_error() {
            Some(WSAETIMEDOUT) => Self::Outcome(Outcome::Errno(Errno::Eacces)),
            Some(code) => Self::win32_error(code),
            None if error.kind() == std::io::ErrorKind::TimedOut => {
                Self::Outcome(Outcome::Errno(Errno::Eacces))
            }
            None => Self::Fault(Fault::ErrorOutOfRange),
        }
    }

    /// Encodes this report into an exit status byte disjoint from
    /// `LaunchError`'s ranges (`232..=236` and `246..=254`).
    #[must_use]
    pub fn status(self) -> u8 {
        match self {
            Self::Outcome(Outcome::Ok) => 0,
            Self::Outcome(Outcome::Exit(status)) => status,
            Self::Outcome(Outcome::Errno(errno)) => ERRNO_BASE.saturating_add(errno_slot(errno)),
            Self::OtherError(number) => ERRNO_BASE.saturating_add(number),
            Self::Mechanism(Mechanism::AppContainer) => MECHANISM_APPCONTAINER,
            Self::Fault(fault) => fault_status(fault),
        }
    }

    /// Decodes an exit status byte back into a [`Report`].
    #[must_use]
    pub fn of_status(status: u8) -> Option<Self> {
        if let Some(fault) = fault_of_status(status) {
            return Some(Self::Fault(fault));
        }
        match status {
            0 => Some(Self::Outcome(Outcome::Ok)),
            1..ERRNO_BASE => Some(Self::Outcome(Outcome::Exit(status))),
            ERRNO_BASE..MECHANISM_APPCONTAINER => Some(errno_from_slot(status - ERRNO_BASE)),
            MECHANISM_APPCONTAINER => Some(Self::Mechanism(Mechanism::AppContainer)),
            _ => None,
        }
    }
}

fn errno_slot(errno: Errno) -> u8 {
    match errno {
        Errno::Eperm => 1,
        Errno::Enoent => 2,
        Errno::Esrch => 3,
        Errno::Ebadf => 9,
        Errno::Echild => 10,
        Errno::Eacces => 13,
        Errno::Efault => 14,
        Errno::Einval => 22,
        Errno::Erofs => 30,
        Errno::Erange => 34,
        Errno::Enosys => 38,
        Errno::Eopnotsupp => 95,
    }
}

fn errno_from_slot(slot: u8) -> Report {
    let errno = match slot {
        1 => Some(Errno::Eperm),
        2 => Some(Errno::Enoent),
        3 => Some(Errno::Esrch),
        9 => Some(Errno::Ebadf),
        10 => Some(Errno::Echild),
        13 => Some(Errno::Eacces),
        14 => Some(Errno::Efault),
        22 => Some(Errno::Einval),
        30 => Some(Errno::Erofs),
        34 => Some(Errno::Erange),
        38 => Some(Errno::Enosys),
        95 => Some(Errno::Eopnotsupp),
        _ => None,
    };
    errno.map_or(Report::OtherError(slot), |e| {
        Report::Outcome(Outcome::Errno(e))
    })
}

fn fault_status(fault: Fault) -> u8 {
    FAULTS
        .iter()
        .find_map(|&(known, code)| (known == fault).then_some(code))
        .unwrap_or(u8::MAX)
}

fn fault_of_status(status: u8) -> Option<Fault> {
    FAULTS
        .iter()
        .find_map(|&(fault, code)| (code == status).then_some(fault))
}

impl From<&ConfineError> for Fault {
    fn from(error: &ConfineError) -> Self {
        match error {
            ConfineError::Unavailable(_) => Self::Unavailable,
            ConfineError::Confine(_)
            | ConfineError::Folder(_)
            | ConfineError::Limits(_)
            | ConfineError::Start { .. }
            | ConfineError::LimitExceeded(_)
            | ConfineError::BlockedBySmartAppControl(_) => Self::Confine,
        }
    }
}
