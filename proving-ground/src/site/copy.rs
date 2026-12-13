//! Which copy the site serves (`--copy local` vs `--copy online`) and its
//! observations-reset authorization policy.

use std::fmt;
use std::net::IpAddr;

use crate::online::Online;

/// Why an `--allow-reset-peer` address cannot be authorized for
/// observations reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllowedResetPeerError {
    /// `0.0.0.0`, `::`, or an IPv4-mapped form such as `::ffff:0.0.0.0`.
    Unspecified,
    /// An IPv4, IPv6, or IPv4-mapped multicast address.
    Multicast,
    /// `255.255.255.255` or its IPv4-mapped form `::ffff:255.255.255.255`.
    Broadcast,
}

impl fmt::Display for AllowedResetPeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unspecified => "an allowed reset peer must not be an unspecified address",
            Self::Multicast => "an allowed reset peer must not be a multicast address",
            Self::Broadcast => "an allowed reset peer must not be a broadcast address",
        };
        f.write_str(message)
    }
}

impl std::error::Error for AllowedResetPeerError {}

/// A validated, canonicalized unicast peer IP explicitly allowed to reset
/// observations under `--copy local` (for example the host-side `veth` IP in
/// symmetric `veth`/`IFB` shaping).
///
/// Any unicast IP is accepted under `--copy local` by explicit CLI opt-in so
/// custom local lab topologies work; `--copy online` rejects
/// `--allow-reset-peer` unconditionally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AllowedResetPeer(IpAddr);

impl AllowedResetPeer {
    pub(crate) fn new(ip: IpAddr) -> Result<Self, AllowedResetPeerError> {
        let ip = ip.to_canonical();
        if ip.is_unspecified() {
            return Err(AllowedResetPeerError::Unspecified);
        }
        if ip.is_multicast() {
            return Err(AllowedResetPeerError::Multicast);
        }
        if matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()) {
            return Err(AllowedResetPeerError::Broadcast);
        }
        Ok(Self(ip))
    }

    pub(crate) const fn ip(self) -> IpAddr {
        self.0
    }
}

/// Which copy the site serves and its observations-reset authorization policy.
/// Modeling the two copies as variants makes allowing a non-loopback reset
/// peer on `--copy online` unrepresentable.
pub(crate) enum CopyState {
    Local {
        allowed_reset_peer: Option<AllowedResetPeer>,
    },
    Online(Box<Online>),
}

impl CopyState {
    pub(crate) fn online(&self) -> Option<&Online> {
        match self {
            Self::Local { .. } => None,
            Self::Online(online) => Some(online),
        }
    }

    pub(crate) fn allows_observations_reset(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        if peer.is_loopback() {
            return true;
        }
        match self {
            Self::Local {
                allowed_reset_peer: Some(allowed),
            } => peer == allowed.ip(),
            Self::Local {
                allowed_reset_peer: None,
            }
            | Self::Online(_) => false,
        }
    }
}
