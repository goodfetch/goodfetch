//! What `goodfetch-confinement-probe` is asked and answers on macOS (ADR 0067,
//! issue 867): mirrors `linux::probe`'s status-code protocol so a runner reads
//! the exact outcome, mechanism (`Mechanism::Seatbelt`), or fault from the
//! exit status alone.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::limits::Resource;
use super::{ConfineError, Mechanism, SeatbeltOperation};
use crate::policy::Policy;
use crate::probes::{Access, Outcome, UnixErrno, classify_unix_errno, unix_errno_number};

/// The macOS probe request passed as JSON to `goodfetch-confinement-probe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub probe: Probe,
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_port: Option<u16>,
}

/// One macOS probe action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Probe {
    /// Exercise one Seatbelt operation (`network.*`, `mach.dns`, `process.fork`,
    /// `signals.outside`).
    Operation {
        operation: SeatbeltOperation,
        /// Optional loopback target port for `NetworkOutboundProxy` /
        /// `NetworkOutboundIp` probes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        /// Optional Unix socket path for `NetworkUnixSocket` probes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unix_path: Option<PathBuf>,
    },
    /// Open `path` for reading or create it for writing.
    Path { access: Access, path: PathBuf },
    /// Report the active mechanism verified via `sandbox_check(pid, NULL, 0)`.
    Mechanism,
    /// Attempt to set `resource`'s soft and hard rlimit to `to` (oracle for
    /// `macos::limits::limit_self`).
    Raise { resource: Resource, to: u64 },
}

/// What a macOS probe reports through its exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    Outcome(Outcome),
    OtherErrno(u8),
    Mechanism(Mechanism),
    Fault(Fault),
}

/// Why a macOS probe could not produce an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Request,
    Unavailable,
    Confine,
    NotConfined,
    ErrnoOutOfRange,
}

const ERRNO_BASE: u8 = 100;
const MECHANISM_SEATBELT: u8 = 200;
const FAULTS: &[(Fault, u8)] = &[
    (Fault::Request, 240),
    (Fault::Unavailable, 242),
    (Fault::Confine, 243),
    (Fault::NotConfined, 244),
    (Fault::ErrnoOutOfRange, 245),
];

impl Report {
    /// Maps a macOS `errno` value into a [`Report`].
    #[must_use]
    pub fn errno(number: i32) -> Self {
        match classify_unix_errno(number, MECHANISM_SEATBELT - ERRNO_BASE) {
            UnixErrno::Known(errno) => Self::Outcome(Outcome::Errno(errno)),
            UnixErrno::Other(number) => Self::OtherErrno(number),
            UnixErrno::OutOfRange => Self::Fault(Fault::ErrnoOutOfRange),
        }
    }

    /// Encodes this report into an exit status byte below `LaunchError`'s
    /// 246..=254 range.
    #[must_use]
    pub fn status(self) -> u8 {
        match self {
            Self::Outcome(Outcome::Ok) => 0,
            Self::Outcome(Outcome::Exit(status)) => status,
            Self::Outcome(Outcome::Errno(errno)) => {
                ERRNO_BASE.saturating_add(unix_errno_number(errno))
            }
            Self::OtherErrno(number) => ERRNO_BASE.saturating_add(number),
            Self::Mechanism(Mechanism::Seatbelt) => MECHANISM_SEATBELT,
            Self::Fault(fault) => FAULTS
                .iter()
                .find(|(known, _)| *known == fault)
                .map_or(u8::MAX, |(_, status)| *status),
        }
    }

    /// Decodes an exit status byte back into a [`Report`].
    #[must_use]
    pub fn of_status(status: u8) -> Option<Self> {
        if let Some((fault, _)) = FAULTS.iter().find(|(_, known)| *known == status) {
            return Some(Self::Fault(*fault));
        }
        match status {
            0 => Some(Self::Outcome(Outcome::Ok)),
            1..ERRNO_BASE => Some(Self::Outcome(Outcome::Exit(status))),
            ERRNO_BASE..MECHANISM_SEATBELT => Some(Self::errno(i32::from(status - ERRNO_BASE))),
            MECHANISM_SEATBELT => Some(Self::Mechanism(Mechanism::Seatbelt)),
            _ => None,
        }
    }
}

impl From<&ConfineError> for Fault {
    fn from(error: &ConfineError) -> Self {
        match error {
            ConfineError::Unavailable(_) => Self::Unavailable,
            ConfineError::InvalidPath(_)
            | ConfineError::MissingProxyPort
            | ConfineError::Apply(_) => Self::Confine,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ERRNO_BASE, Fault, MECHANISM_SEATBELT, Mechanism, Report};
    use crate::probes::{Outcome, UNIX_ERRNOS};

    #[test]
    fn seatbelt_report_encodes_and_decodes_errnos_and_mechanism() {
        let limit = i32::from(MECHANISM_SEATBELT - ERRNO_BASE);
        for &(errno, raw) in UNIX_ERRNOS {
            let report = Report::errno(raw);
            if raw < limit {
                assert_eq!(report, Report::Outcome(Outcome::Errno(errno)));
                assert_eq!(Report::of_status(report.status()), Some(report));
            } else {
                assert_eq!(report, Report::Fault(Fault::ErrnoOutOfRange));
            }
        }
        let other = Report::errno(libc::EAGAIN);
        assert_eq!(
            other,
            Report::OtherErrno(u8::try_from(libc::EAGAIN).unwrap())
        );
        assert_eq!(Report::of_status(other.status()), Some(other));
        assert_eq!(
            Report::of_status(Report::Mechanism(Mechanism::Seatbelt).status()),
            Some(Report::Mechanism(Mechanism::Seatbelt))
        );
        assert_eq!(Report::errno(-1), Report::Fault(Fault::ErrnoOutOfRange));
        assert_eq!(Report::errno(limit), Report::Fault(Fault::ErrnoOutOfRange));
    }
}
