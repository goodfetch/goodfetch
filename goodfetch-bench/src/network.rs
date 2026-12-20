//! Symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem` WAN network shaping,
//! shared Proving ground DNS fixture resolver, and `strict-exclusive`
//! fail-closed capability enforcement (Spec #4661, Ticket #4691).
//!
//! Eliminates loopback MTU distortion (`65,536` vs Ethernet `1500`) and
//! artificial proxy `tokio::time::sleep` packet-loss simulation on shaped WAN
//! profiles:
//!
//! - Non-local WAN profiles (`rtt-20`, `rtt-100`, `rtt-300`) and kernel-shaped
//!   `rtt-0` create an isolated ephemeral network namespace and `veth` pair
//!   configured at `MTU = 1500`, attaching symmetric `tc netem` (half-RTT delay,
//!   jitter, and packet loss) on both egress (`host_veth`) and ingress
//!   (`host_veth` ingress -> `mirred egress redirect` -> `IFB` device at
//!   `MTU = 1500`).
//! - The Proving ground runs inside the peer network namespace bound to the
//!   peer `veth` IPv4 address with `--network-profile none`, so traffic
//!   traverses the real MTU-1500 kernel `veth`/`IFB` path with zero proxy
//!   async-sleep loss simulation and zero mutation of host `lo` or primary NICs.
//! - Shaped profiles resolve fixture hostnames through the shared Proving
//!   ground DNS fixture server reported in `ServeLine.fixtures.dns`.
//! - Under [`ExecutionClass::StrictExclusive`] with any non-local WAN profile,
//!   missing network-administration (`CAP_NET_ADMIN` / `sudo -n`), namespace,
//!   or qdisc (`veth` / `ifb` / `sch_netem`) capability fails closed with
//!   [`HostError::InvalidatedNetwork`] rather than degrading silently to
//!   unshaped loopback or proxy sleep timers.
#![expect(
    clippy::disallowed_methods,
    reason = "network shaper probes Linux ip/tc/netns/kernel capabilities synchronously on the harness control thread (STYLE.md)"
)]

pub mod dns;
pub mod veth_ifb;

pub use dns::SharedFixtureDnsResolver;
pub use veth_ifb::{NetCommand, VethIfbPlan, VethIfbShaper, VethIfbTopology};

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::schema::MicroError;
use crate::types::{
    ExecutionClass, HostCapabilities, HostError, NetworkLatencyProfile, NetworkShaperMode,
    OptionalCapabilityState,
};

/// Standard Ethernet MTU enforced on every `veth` endpoint and `IFB` device
/// (eliminating Linux loopback's `65,536`-byte packet-size distortion).
pub const ETHERNET_MTU: u16 = 1500;

/// Linux `IFNAMSIZ - 1`: maximum byte length of a kernel network interface name.
pub const MAX_LINUX_IFNAME_LEN: usize = 15;

/// Maximum packet loss in basis points of a percent (`10_000` = `100.00%`).
pub const LOSS_PERCENT_MAX_BPS: u32 = 10_000;

/// Symmetric WAN shaping parameters applied identically to both egress (`veth`)
/// and ingress (`IFB`) traffic over an `MTU = 1500` virtual Ethernet pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WanProfileSpec {
    /// Declared latency profile (`rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub profile: NetworkLatencyProfile,
    /// Configured link MTU in bytes (always [`ETHERNET_MTU`] = `1500`).
    pub mtu: u16,
    /// Target round-trip delay across both directions.
    pub round_trip: Duration,
    /// Symmetric one-way delay applied on each direction (`round_trip / 2`).
    pub one_way_delay: Duration,
    /// Symmetric one-way delay jitter applied on each direction (`distribution normal` when > 0).
    pub one_way_jitter: Duration,
    /// Symmetric per-direction packet loss in basis points of a percent (`10` = `0.1%`, `100` = `1%`).
    pub loss_bps: u32,
}

impl WanProfileSpec {
    /// Returns the default symmetric [`WanProfileSpec`] for `profile`, or `None`
    /// for [`NetworkLatencyProfile::None`] (local unshaped loopback).
    ///
    /// Default parameters mirror realistic Ethernet WAN links:
    /// - `rtt-0`: `MTU 1500`, `0 ms` delay, `0 ms` jitter, `0%` loss
    /// - `rtt-20`: `MTU 1500`, `10 ms` one-way delay (`20 ms` RTT), `2 ms` jitter, `0.1%` loss
    /// - `rtt-100`: `MTU 1500`, `50 ms` one-way delay (`100 ms` RTT), `10 ms` jitter, `0.5%` loss
    /// - `rtt-300`: `MTU 1500`, `150 ms` one-way delay (`300 ms` RTT), `30 ms` jitter, `1%` loss
    #[must_use]
    pub const fn for_profile(profile: NetworkLatencyProfile) -> Option<Self> {
        let (rtt_ms, jitter_ms, loss_bps) = match profile {
            NetworkLatencyProfile::None => return None,
            NetworkLatencyProfile::Rtt0 => (0, 0, 0),
            NetworkLatencyProfile::Rtt20 => (20, 2, 10),
            NetworkLatencyProfile::Rtt100 => (100, 10, 50),
            NetworkLatencyProfile::Rtt300 => (300, 30, 100),
        };
        let round_trip = Duration::from_millis(rtt_ms);
        let one_way_delay = Duration::from_millis(rtt_ms / 2);
        let one_way_jitter = Duration::from_millis(jitter_ms);
        Some(Self {
            profile,
            mtu: ETHERNET_MTU,
            round_trip,
            one_way_delay,
            one_way_jitter,
            loss_bps,
        })
    }

    /// Returns a copy with an explicit symmetric one-way jitter duration.
    #[must_use]
    pub const fn with_one_way_jitter(mut self, jitter: Duration) -> Self {
        self.one_way_jitter = jitter;
        self
    }

    /// Returns a copy with an explicit symmetric per-direction loss in basis points
    /// (`0..=10_000`, where `50` = `0.5%` and `100` = `1%`).
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidatedNetwork`] if `loss_bps` exceeds `100%` (`10_000` bps).
    pub fn with_loss_bps(mut self, loss_bps: u32) -> Result<Self, HostError> {
        if loss_bps > LOSS_PERCENT_MAX_BPS {
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![format!(
                    "WAN packet loss {loss_bps} bps exceeds maximum {LOSS_PERCENT_MAX_BPS} bps (100%)"
                )],
            });
        }
        self.loss_bps = loss_bps;
        Ok(self)
    }

    /// Formats `loss_bps` as a minimal decimal percentage string (e.g. `"0.1"`, `"0.5"`, `"1"`),
    /// or `None` when packet loss is zero.
    #[must_use]
    pub fn format_loss_percent(&self) -> Option<String> {
        if self.loss_bps == 0 {
            return None;
        }
        let whole = self.loss_bps / 100;
        let frac = self.loss_bps % 100;
        if frac == 0 {
            Some(whole.to_string())
        } else {
            let padded = format!("{frac:02}");
            Some(format!("{whole}.{}", padded.trim_end_matches('0')))
        }
    }

    /// Builds the `tc` argument vector attaching the root `netem` qdisc to `dev`
    /// with this profile's symmetric one-way delay, jitter, and packet loss.
    #[must_use]
    pub fn netem_qdisc_args(&self, dev: &str) -> Vec<String> {
        let mut args = vec![
            "qdisc".to_owned(),
            "replace".to_owned(),
            "dev".to_owned(),
            dev.to_owned(),
            "root".to_owned(),
            "handle".to_owned(),
            "1:".to_owned(),
            "netem".to_owned(),
            "delay".to_owned(),
            format!("{}us", self.one_way_delay.as_micros()),
        ];
        if !self.one_way_jitter.is_zero() {
            args.push(format!("{}us", self.one_way_jitter.as_micros()));
            args.push("distribution".to_owned());
            args.push("normal".to_owned());
        }
        if let Some(loss) = self.format_loss_percent() {
            args.push("loss".to_owned());
            args.push(format!("{loss}%"));
        }
        args
    }
}

/// How network-administration privileges (`CAP_NET_ADMIN` + netns/qdisc) are obtained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NetAdminPrivilege {
    /// Current process holds effective `CAP_NET_ADMIN` directly.
    DirectCapNetAdmin,
    /// Non-interactive `sudo -n` elevation is permitted without prompting.
    SudoNonInteractive,
    /// Neither `CAP_NET_ADMIN` nor non-interactive `sudo -n` is available.
    Unavailable {
        /// Diagnostic explaining why network-administration capability is absent.
        reason: String,
    },
}

impl NetAdminPrivilege {
    /// Returns `true` when network-administration commands can be executed.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable { .. })
    }

    /// Human-readable label for diagnostics and identity disclosure.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::DirectCapNetAdmin => "CAP_NET_ADMIN",
            Self::SudoNonInteractive => "sudo -n",
            Self::Unavailable { .. } => "unavailable",
        }
    }
}

/// Probed Linux kernel and tool capabilities required for symmetric `veth`
/// (`MTU = 1500`) + `IFB` `tc netem` WAN shaping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "models independent kernel and iproute2 capability bits probed separately for actionable fail-closed diagnostics"
)]
pub struct NetworkShapingCapabilities {
    /// Active operating system name (`linux`, `macos`, `windows`, etc.).
    pub os: String,
    /// Whether iproute2 `ip` is installed and runnable.
    pub has_ip_command: bool,
    /// Whether iproute2 `tc` is installed and runnable.
    pub has_tc_command: bool,
    /// Network-administration privilege mechanism (`CAP_NET_ADMIN` or `sudo -n`).
    pub privilege: NetAdminPrivilege,
    /// Whether kernel `veth` virtual Ethernet support is available.
    pub has_veth_support: bool,
    /// Whether kernel `ifb` + `act_mirred` ingress redirection support is available.
    pub has_ifb_support: bool,
    /// Whether kernel `sch_netem` traffic-control qdisc support is available.
    pub has_netem_support: bool,
    /// Whether network namespace creation/inspection (`ip netns`) is available.
    pub has_netns_support: bool,
}

impl NetworkShapingCapabilities {
    /// Probes the active host's real symmetric `veth`/`IFB`/`tc netem` capabilities.
    #[must_use]
    pub fn probe() -> Self {
        #[cfg(target_os = "linux")]
        {
            probe_linux_network_capabilities()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                os: std::env::consts::OS.to_owned(),
                has_ip_command: false,
                has_tc_command: false,
                privilege: NetAdminPrivilege::Unavailable {
                    reason: format!(
                        "Linux veth/IFB tc netem shaping is unsupported on `{}`",
                        std::env::consts::OS
                    ),
                },
                has_veth_support: false,
                has_ifb_support: false,
                has_netem_support: false,
                has_netns_support: false,
            }
        }
    }

    /// Constructs [`NetworkShapingCapabilities`] from a [`HostCapabilities`] snapshot
    /// (honoring injected mock or cross-OS capabilities without bypassing them).
    #[must_use]
    pub fn from_host_capabilities(caps: &HostCapabilities) -> Self {
        if caps.os != "linux" {
            return Self {
                os: caps.os.clone(),
                has_ip_command: false,
                has_tc_command: false,
                privilege: NetAdminPrivilege::Unavailable {
                    reason: format!(
                        "Linux veth/IFB tc netem shaping is unsupported on `{}`",
                        caps.os
                    ),
                },
                has_veth_support: false,
                has_ifb_support: false,
                has_netem_support: false,
                has_netns_support: false,
            };
        }
        if !caps.can_use_tc_netem {
            let detail = match &caps.optional.tc_netem {
                OptionalCapabilityState::Unavailable { reason } => reason.clone(),
                OptionalCapabilityState::Available { detail } => {
                    format!("tc netem disabled in host capabilities ({detail})")
                }
            };
            return Self {
                os: caps.os.clone(),
                has_ip_command: false,
                has_tc_command: false,
                privilege: NetAdminPrivilege::Unavailable { reason: detail },
                has_veth_support: false,
                has_ifb_support: false,
                has_netem_support: false,
                has_netns_support: false,
            };
        }
        let privilege = match &caps.optional.tc_netem {
            OptionalCapabilityState::Available { detail } if detail.contains("sudo") => {
                NetAdminPrivilege::SudoNonInteractive
            }
            _ => NetAdminPrivilege::DirectCapNetAdmin,
        };
        Self {
            os: caps.os.clone(),
            has_ip_command: true,
            has_tc_command: true,
            privilege,
            has_veth_support: true,
            has_ifb_support: true,
            has_netem_support: true,
            has_netns_support: true,
        }
    }

    /// Returns `true` only when every prerequisite for symmetric `veth` (`MTU = 1500`)
    /// + `IFB` `tc netem` shaping is present.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.os == "linux"
            && self.has_ip_command
            && self.has_tc_command
            && self.privilege.is_available()
            && self.has_veth_support
            && self.has_ifb_support
            && self.has_netem_support
            && self.has_netns_support
    }

    /// Lists every missing prerequisite for fail-closed `invalidated_network` diagnostics.
    #[must_use]
    pub fn missing_reasons(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if self.os != "linux" {
            missing.push(format!(
                "OS `{}` does not provide Linux veth/IFB tc netem",
                self.os
            ));
            return missing;
        }
        if !self.has_ip_command {
            missing.push("iproute2 `ip` command is unavailable".to_owned());
        }
        if !self.has_tc_command {
            missing.push("iproute2 `tc` command is unavailable".to_owned());
        }
        if let NetAdminPrivilege::Unavailable { reason } = &self.privilege {
            missing.push(format!(
                "network-administration capability missing: {reason}"
            ));
        }
        if !self.has_veth_support {
            missing.push("kernel `veth` driver is unavailable".to_owned());
        }
        if !self.has_ifb_support {
            missing
                .push("kernel `ifb` / `act_mirred` ingress redirection is unavailable".to_owned());
        }
        if !self.has_netem_support {
            missing.push("kernel `sch_netem` qdisc is unavailable".to_owned());
        }
        if !self.has_netns_support {
            missing
                .push("Linux network namespace (`ip netns`) capability is unavailable".to_owned());
        }
        missing
    }

    /// Summarizes these capabilities as an [`OptionalCapabilityState`] for
    /// [`crate::types::OptionalCapabilities::tc_netem`].
    #[must_use]
    pub fn to_optional_state(&self) -> OptionalCapabilityState {
        if self.is_ready() {
            OptionalCapabilityState::Available {
                detail: format!(
                    "veth MTU {ETHERNET_MTU} + IFB tc netem ready via {}",
                    self.privilege.label()
                ),
            }
        } else {
            OptionalCapabilityState::Unavailable {
                reason: self.missing_reasons().join("; "),
            }
        }
    }
}

/// Resolved network shaping plan after enforcing [`ExecutionClass`] and
/// capability fail-closed policies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedNetworkPlan {
    /// Unshaped local loopback (`--network-profile none`).
    UnshapedLoopback,
    /// Symmetric kernel `veth` (`MTU = 1500`) + `IFB` `tc netem` shaping.
    SymmetricVethIfb {
        /// Shaping parameters (MTU 1500, delay, jitter, loss).
        spec: WanProfileSpec,
        /// Verified privilege mechanism used to configure `ip`/`tc`.
        privilege: NetAdminPrivilege,
    },
    /// Non-publishable `dev-isolated` delay-only user-space proxy with zero
    /// async-sleep packet-loss simulation (`--loss 0`).
    DevProxyNoSleepLoss {
        /// Shaped latency profile (`rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
        profile: NetworkLatencyProfile,
        /// Added round-trip delay (loss is strictly `0%`; never simulated via sleep timers).
        round_trip: Duration,
    },
}

/// Summary of an active network shaping configuration attached to a
/// [`crate::proving_ground::ProvingGroundHandle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveNetworkLink {
    /// Active latency profile.
    pub profile: NetworkLatencyProfile,
    /// Active shaper mode.
    pub shaper_mode: NetworkShaperMode,
    /// Active MTU in bytes (`1500` on symmetric `veth`/`IFB`; `None` on unshaped loopback).
    pub mtu: Option<u16>,
    /// Symmetric WAN profile specification when shaped over `veth`/`IFB`.
    pub wan_spec: Option<WanProfileSpec>,
    /// Ephemeral `veth`/`IFB`/netns topology when shaped over `veth`/`IFB`.
    pub topology: Option<VethIfbTopology>,
    /// Shared Proving ground DNS fixture socket address (`ServeLine.fixtures.dns`).
    pub shared_dns_server: Option<SocketAddr>,
    /// Always `false`: proxy async-sleep packet-loss simulation is permanently disabled.
    pub uses_proxy_sleep_loss: bool,
}

/// Validates and resolves the active network shaping plan for `execution_class`,
/// `profile`, `requested_shaper`, optional `spec_override`, and probed
/// `capabilities`.
///
/// Enforces fail-closed invariants:
/// - Under [`ExecutionClass::StrictExclusive`] with any non-local WAN profile
///   (`rtt-20`, `rtt-100`, `rtt-300`), symmetric `veth` (`MTU = 1500`) + `IFB`
///   `tc netem` is mandatory; missing network-administration, namespace, or
///   qdisc capability fails closed with [`HostError::InvalidatedNetwork`]
///   rather than degrading to loopback or proxy sleep timers.
/// - Proxy link shaping (`ProvingGroundUserSpace`) is permitted only under
///   [`ExecutionClass::DevIsolated`] and rejects any non-zero packet loss
///   (eliminating async-sleep packet-loss simulation on shaped WAN profiles).
///
/// # Errors
///
/// Returns [`HostError::InvalidatedNetwork`] whenever required shaping
/// capability is missing or an invalid proxy-loss/unshaped-WAN combination is
/// requested.
pub fn validate_wan_shaping_capability(
    execution_class: ExecutionClass,
    profile: NetworkLatencyProfile,
    requested_shaper: NetworkShaperMode,
    spec_override: Option<WanProfileSpec>,
    capabilities: &NetworkShapingCapabilities,
) -> Result<ResolvedNetworkPlan, HostError> {
    if profile == NetworkLatencyProfile::None {
        if requested_shaper == NetworkShaperMode::KernelTcNetem {
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![
                    "`--netem` requires a shaped `--network-profile` (`rtt-0`, `rtt-20`, `rtt-100`, or `rtt-300`), not `none`".to_owned(),
                ],
            });
        }
        return Ok(ResolvedNetworkPlan::UnshapedLoopback);
    }

    let spec = resolve_wan_profile_spec(profile, spec_override)?;
    if profile.is_non_local_wan() {
        return validate_non_local_wan(
            execution_class,
            profile,
            requested_shaper,
            spec,
            spec_override,
            capabilities,
        );
    }
    validate_rtt0_control(profile, requested_shaper, spec, spec_override, capabilities)
}

fn resolve_wan_profile_spec(
    profile: NetworkLatencyProfile,
    spec_override: Option<WanProfileSpec>,
) -> Result<WanProfileSpec, HostError> {
    match spec_override {
        Some(custom) => {
            if custom.profile != profile {
                return Err(HostError::InvalidatedNetwork {
                    reasons: vec![format!(
                        "WAN profile override `{}` does not match requested profile `{}`",
                        custom.profile.proving_ground_arg(),
                        profile.proving_ground_arg()
                    )],
                });
            }
            if custom.mtu != ETHERNET_MTU {
                return Err(HostError::InvalidatedNetwork {
                    reasons: vec![format!(
                        "shaped WAN profile `{}` requires Ethernet MTU {ETHERNET_MTU}, got {}",
                        profile.proving_ground_arg(),
                        custom.mtu
                    )],
                });
            }
            Ok(custom)
        }
        None => WanProfileSpec::for_profile(profile).ok_or_else(|| HostError::InvalidatedNetwork {
            reasons: vec![format!(
                "no WAN profile spec defined for `{}`",
                profile.proving_ground_arg()
            )],
        }),
    }
}

fn validate_non_local_wan(
    execution_class: ExecutionClass,
    profile: NetworkLatencyProfile,
    requested_shaper: NetworkShaperMode,
    spec: WanProfileSpec,
    spec_override: Option<WanProfileSpec>,
    capabilities: &NetworkShapingCapabilities,
) -> Result<ResolvedNetworkPlan, HostError> {
    match execution_class {
        ExecutionClass::StrictExclusive => {
            // Strict-exclusive non-local WAN runs NEVER degrade to loopback or
            // proxy sleep timers, regardless of whether `--netem` was passed.
            if !capabilities.is_ready() {
                let mut reasons = vec![format!(
                    "strict-exclusive non-local WAN profile `{}` requires symmetric veth (MTU {ETHERNET_MTU}) + IFB tc netem shaping (refusing silent fallback to loopback or proxy sleep timers)",
                    profile.proving_ground_arg()
                )];
                reasons.extend(capabilities.missing_reasons());
                return Err(HostError::InvalidatedNetwork { reasons });
            }
            Ok(ResolvedNetworkPlan::SymmetricVethIfb {
                spec,
                privilege: capabilities.privilege.clone(),
            })
        }
        ExecutionClass::DevIsolated => match requested_shaper {
            NetworkShaperMode::KernelTcNetem => {
                if !capabilities.is_ready() {
                    let mut reasons = vec![format!(
                        "kernel symmetric veth/IFB tc netem requested for `{}` but shaping capability is unavailable",
                        profile.proving_ground_arg()
                    )];
                    reasons.extend(capabilities.missing_reasons());
                    return Err(HostError::InvalidatedNetwork { reasons });
                }
                Ok(ResolvedNetworkPlan::SymmetricVethIfb {
                    spec,
                    privilege: capabilities.privilege.clone(),
                })
            }
            NetworkShaperMode::ProvingGroundUserSpace => {
                if let Some(custom) = spec_override
                    && custom.loss_bps > 0
                {
                    return Err(HostError::InvalidatedNetwork {
                        reasons: vec![format!(
                            "proxy link shaping does not simulate packet loss ({} bps) via async sleep timers on shaped WAN profile `{}`; use symmetric veth/IFB tc netem",
                            custom.loss_bps,
                            profile.proving_ground_arg()
                        )],
                    });
                }
                Ok(ResolvedNetworkPlan::DevProxyNoSleepLoss {
                    profile,
                    round_trip: Duration::from_millis(u64::from(profile.rtt_ms())),
                })
            }
            NetworkShaperMode::None => Err(HostError::InvalidatedNetwork {
                reasons: vec![format!(
                    "non-local WAN profile `{}` cannot run with shaper mode `none` (unshaped loopback)",
                    profile.proving_ground_arg()
                )],
            }),
        },
    }
}

fn validate_rtt0_control(
    profile: NetworkLatencyProfile,
    requested_shaper: NetworkShaperMode,
    spec: WanProfileSpec,
    spec_override: Option<WanProfileSpec>,
    capabilities: &NetworkShapingCapabilities,
) -> Result<ResolvedNetworkPlan, HostError> {
    match requested_shaper {
        NetworkShaperMode::KernelTcNetem => {
            if !capabilities.is_ready() {
                let mut reasons = vec![
                    "kernel symmetric veth (MTU 1500) + IFB tc netem requested for `rtt-0` but shaping capability is unavailable".to_owned(),
                ];
                reasons.extend(capabilities.missing_reasons());
                return Err(HostError::InvalidatedNetwork { reasons });
            }
            Ok(ResolvedNetworkPlan::SymmetricVethIfb {
                spec,
                privilege: capabilities.privilege.clone(),
            })
        }
        NetworkShaperMode::ProvingGroundUserSpace => {
            if let Some(custom) = spec_override
                && custom.loss_bps > 0
            {
                return Err(HostError::InvalidatedNetwork {
                    reasons: vec![
                        "proxy link shaping does not simulate packet loss via async sleep timers; use symmetric veth/IFB tc netem".to_owned(),
                    ],
                });
            }
            Ok(ResolvedNetworkPlan::DevProxyNoSleepLoss {
                profile,
                round_trip: Duration::ZERO,
            })
        }
        NetworkShaperMode::None => Err(HostError::InvalidatedNetwork {
            reasons: vec!["shaped profile `rtt-0` requires an active shaper".to_owned()],
        }),
    }
}

/// Validates WAN shaping against a [`HostCapabilities`] snapshot (bridging
/// `HostBackend::capabilities()` into [`validate_wan_shaping_capability`]).
///
/// # Errors
///
/// Returns [`HostError::InvalidatedNetwork`] whenever strict-exclusive WAN
/// shaping capability is unavailable.
pub fn validate_wan_shaping_for_host_capabilities(
    execution_class: ExecutionClass,
    profile: NetworkLatencyProfile,
    requested_shaper: NetworkShaperMode,
    spec_override: Option<WanProfileSpec>,
    host_caps: &HostCapabilities,
) -> Result<ResolvedNetworkPlan, HostError> {
    let net_caps = NetworkShapingCapabilities::from_host_capabilities(host_caps);
    validate_wan_shaping_capability(
        execution_class,
        profile,
        requested_shaper,
        spec_override,
        &net_caps,
    )
}

/// Resolves the effective [`NetworkShaperMode`] and validates strict-exclusive
/// WAN shaping capability up front before opening a host session or launching
/// Proving ground (`#4691`).
///
/// # Errors
///
/// Returns [`MicroError::InvalidArgument`] if the profile/shaper combination is
/// invalid or [`MicroError::Host`]`(`[`HostError::InvalidatedNetwork`]`)` when
/// strict-exclusive WAN shaping prerequisites are unavailable.
pub(crate) fn resolve_and_validate_wan_shaping(
    execution_class: ExecutionClass,
    profile: NetworkLatencyProfile,
    requested_netem: bool,
    host_caps: &HostCapabilities,
) -> Result<(NetworkShaperMode, NetworkShapingCapabilities), MicroError> {
    let require_netem = requested_netem
        || (execution_class == ExecutionClass::StrictExclusive && profile.is_non_local_wan());
    let network_shaper = profile
        .resolve_shaper_mode(require_netem)
        .map_err(MicroError::InvalidArgument)?;
    let net_caps = NetworkShapingCapabilities::from_host_capabilities(host_caps);
    if execution_class == ExecutionClass::StrictExclusive && profile.is_non_local_wan() {
        validate_wan_shaping_capability(execution_class, profile, network_shaper, None, &net_caps)?;
    }
    Ok((network_shaper, net_caps))
}

pub(crate) fn resolve_tool_path(program: &str) -> String {
    for prefix in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        let candidate = format!("{prefix}/{program}");
        if Path::new(&candidate).is_file() {
            return candidate;
        }
    }
    program.to_owned()
}

pub(crate) fn build_privileged_command(privilege: &NetAdminPrivilege, program: &str) -> Command {
    let resolved = resolve_tool_path(program);
    match privilege {
        NetAdminPrivilege::SudoNonInteractive => {
            let mut cmd = Command::new(resolve_tool_path("sudo"));
            cmd.arg("-n");
            cmd.arg(resolved);
            cmd
        }
        NetAdminPrivilege::DirectCapNetAdmin | NetAdminPrivilege::Unavailable { .. } => {
            Command::new(resolved)
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_network_capabilities() -> NetworkShapingCapabilities {
    let has_ip_command = command_succeeds(&resolve_tool_path("ip"), &["-V"]);
    let has_tc_command = command_succeeds(&resolve_tool_path("tc"), &["-V"]);
    let privilege = probe_linux_net_admin_privilege();
    let has_veth_support = probe_linux_kernel_module("veth");
    let has_ifb_support =
        probe_linux_kernel_module("ifb") && probe_linux_kernel_module("act_mirred");
    let has_netem_support = probe_linux_kernel_module("sch_netem");
    let has_netns_support = if has_ip_command && privilege.is_available() {
        build_privileged_command(&privilege, "ip")
            .args(["netns", "list"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
    };

    NetworkShapingCapabilities {
        os: "linux".to_owned(),
        has_ip_command,
        has_tc_command,
        privilege,
        has_veth_support,
        has_ifb_support,
        has_netem_support,
        has_netns_support,
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_net_admin_privilege() -> NetAdminPrivilege {
    let has_cap_net_admin = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("CapEff:"))
                .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        })
        .is_some_and(|mask| (mask & (1u64 << 12)) != 0);
    if has_cap_net_admin {
        return NetAdminPrivilege::DirectCapNetAdmin;
    }
    if command_succeeds(&resolve_tool_path("sudo"), &["-n", "true"]) {
        return NetAdminPrivilege::SudoNonInteractive;
    }
    NetAdminPrivilege::Unavailable {
        reason: "neither CAP_NET_ADMIN nor non-interactive `sudo -n` is available".to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_kernel_module(module: &str) -> bool {
    if Path::new(&format!("/sys/module/{module}")).is_dir() {
        return true;
    }
    if let Ok(modules) = std::fs::read_to_string("/proc/modules")
        && modules
            .lines()
            .any(|line| line.split_whitespace().next() == Some(module))
    {
        return true;
    }
    command_succeeds(&resolve_tool_path("modinfo"), &[module])
}

#[cfg(target_os = "linux")]
fn command_succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CoreIsolationMode, HostFailureStatus, OptionalCapabilities};

    fn unavailable_linux_caps() -> NetworkShapingCapabilities {
        NetworkShapingCapabilities {
            os: "linux".to_owned(),
            has_ip_command: true,
            has_tc_command: true,
            privilege: NetAdminPrivilege::Unavailable {
                reason: "CAP_NET_ADMIN absent".to_owned(),
            },
            has_veth_support: true,
            has_ifb_support: false,
            has_netem_support: true,
            has_netns_support: false,
        }
    }

    #[test]
    fn wan_profile_specs_enforce_mtu_1500_and_symmetric_delay_jitter_loss() {
        assert!(WanProfileSpec::for_profile(NetworkLatencyProfile::None).is_none());

        let rtt20 = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
        assert_eq!(rtt20.mtu, ETHERNET_MTU);
        assert_eq!(rtt20.round_trip, Duration::from_millis(20));
        assert_eq!(rtt20.one_way_delay, Duration::from_millis(10));
        assert_eq!(rtt20.one_way_jitter, Duration::from_millis(2));
        assert_eq!(rtt20.loss_bps, 10);
        assert_eq!(rtt20.format_loss_percent().as_deref(), Some("0.1"));

        let rtt100 = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt100).expect("rtt-100");
        assert_eq!(rtt100.one_way_delay, Duration::from_millis(50));
        assert_eq!(rtt100.one_way_jitter, Duration::from_millis(10));
        assert_eq!(rtt100.format_loss_percent().as_deref(), Some("0.5"));

        let rtt300 = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt300).expect("rtt-300");
        assert_eq!(rtt300.one_way_delay, Duration::from_millis(150));
        assert_eq!(rtt300.one_way_jitter, Duration::from_millis(30));
        assert_eq!(rtt300.format_loss_percent().as_deref(), Some("1"));

        let zero_rtt = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt0).expect("rtt-0");
        assert_eq!(zero_rtt.mtu, ETHERNET_MTU);
        assert_eq!(zero_rtt.one_way_delay, Duration::ZERO);
        assert_eq!(zero_rtt.one_way_jitter, Duration::ZERO);
        assert_eq!(zero_rtt.format_loss_percent(), None);
        assert_eq!(
            zero_rtt.netem_qdisc_args("gfh-000001").join(" "),
            "qdisc replace dev gfh-000001 root handle 1: netem delay 0us"
        );
    }

    #[test]
    fn veth_ifb_plan_shapes_egress_and_ingress_symmetrically_at_mtu_1500_without_touching_host_lo()
    {
        let topo = VethIfbTopology::from_ids(4242, 7);
        assert!(topo.host_veth.len() <= MAX_LINUX_IFNAME_LEN);
        assert!(topo.peer_veth.len() <= MAX_LINUX_IFNAME_LEN);
        assert!(topo.ifb_device.len() <= MAX_LINUX_IFNAME_LEN);
        assert_eq!(topo.mtu, ETHERNET_MTU);

        let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt100).expect("rtt-100");
        let plan = VethIfbPlan::build(&topo, &spec);
        let setup_lines: Vec<String> = plan.setup.iter().map(ToString::to_string).collect();

        assert!(
            setup_lines
                .iter()
                .any(|l| l == &format!("ip link set dev {} mtu 1500", topo.host_veth))
        );
        assert!(setup_lines.iter().any(|l| {
            l == &format!(
                "ip -n {} link set dev {} mtu 1500",
                topo.netns, topo.peer_veth
            )
        }));
        assert!(
            setup_lines
                .iter()
                .any(|l| l == &format!("ip link set dev {} mtu 1500 up", topo.ifb_device))
        );

        let expected_egress = format!(
            "tc qdisc replace dev {} root handle 1: netem delay 50000us 10000us distribution normal loss 0.5%",
            topo.host_veth
        );
        let expected_ingress = format!(
            "tc qdisc replace dev {} root handle 1: netem delay 50000us 10000us distribution normal loss 0.5%",
            topo.ifb_device
        );
        assert!(
            setup_lines.contains(&expected_egress),
            "setup={setup_lines:?}"
        );
        assert!(
            setup_lines.contains(&expected_ingress),
            "setup={setup_lines:?}"
        );

        assert!(setup_lines.iter().any(|l| {
            l.contains("action mirred egress redirect dev") && l.contains(&topo.ifb_device)
        }));

        for line in &setup_lines {
            if line.contains(" dev lo ") {
                assert!(
                    line.starts_with(&format!("ip -n {} ", topo.netns)),
                    "must never touch host lo: {line}"
                );
            }
        }

        let teardown_lines: Vec<String> = plan.teardown.iter().map(ToString::to_string).collect();
        assert_eq!(
            teardown_lines,
            vec![
                format!("ip link del dev {}", topo.ifb_device),
                format!("ip link del dev {}", topo.host_veth),
                format!("ip netns del {}", topo.netns),
            ]
        );
    }

    #[test]
    fn strict_exclusive_wan_fails_closed_with_invalidated_network_when_capability_missing() {
        let missing = unavailable_linux_caps();
        for profile in [
            NetworkLatencyProfile::Rtt20,
            NetworkLatencyProfile::Rtt100,
            NetworkLatencyProfile::Rtt300,
        ] {
            for shaper in [
                NetworkShaperMode::KernelTcNetem,
                NetworkShaperMode::ProvingGroundUserSpace,
                NetworkShaperMode::None,
            ] {
                let err = validate_wan_shaping_capability(
                    ExecutionClass::StrictExclusive,
                    profile,
                    shaper,
                    None,
                    &missing,
                )
                .expect_err("strict-exclusive WAN without capability must fail closed");
                assert_eq!(
                    err.failure_status(),
                    Some(HostFailureStatus::InvalidatedNetwork)
                );
                let msg = err.to_string();
                assert!(msg.contains("invalidated_network"), "got: {msg}");
                assert!(msg.contains("CAP_NET_ADMIN"), "got: {msg}");
                assert!(msg.contains("ifb"), "got: {msg}");
            }
        }
    }

    #[test]
    fn strict_exclusive_wan_selects_symmetric_veth_ifb_when_capable() {
        let ready = NetworkShapingCapabilities {
            os: "linux".to_owned(),
            has_ip_command: true,
            has_tc_command: true,
            privilege: NetAdminPrivilege::DirectCapNetAdmin,
            has_veth_support: true,
            has_ifb_support: true,
            has_netem_support: true,
            has_netns_support: true,
        };
        let plan = validate_wan_shaping_capability(
            ExecutionClass::StrictExclusive,
            NetworkLatencyProfile::Rtt100,
            NetworkShaperMode::ProvingGroundUserSpace,
            None,
            &ready,
        )
        .expect("capable Linux host resolves to symmetric veth/IFB");
        match plan {
            ResolvedNetworkPlan::SymmetricVethIfb { spec, privilege } => {
                assert_eq!(spec.profile, NetworkLatencyProfile::Rtt100);
                assert_eq!(spec.mtu, ETHERNET_MTU);
                assert_eq!(privilege, NetAdminPrivilege::DirectCapNetAdmin);
            }
            other => panic!("expected SymmetricVethIfb, got {other:?}"),
        }
    }

    #[test]
    fn dev_isolated_proxy_rejects_sleep_timer_packet_loss_simulation() {
        let missing = unavailable_linux_caps();
        let with_loss = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20)
            .expect("rtt-20")
            .with_loss_bps(50)
            .expect("valid loss");

        let err = validate_wan_shaping_capability(
            ExecutionClass::DevIsolated,
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::ProvingGroundUserSpace,
            Some(with_loss),
            &missing,
        )
        .expect_err("proxy shaper must reject sleep-timer packet loss on WAN profiles");
        assert_eq!(
            err.failure_status(),
            Some(HostFailureStatus::InvalidatedNetwork)
        );
        assert!(err.to_string().contains("async sleep timers"));

        let plan = validate_wan_shaping_capability(
            ExecutionClass::DevIsolated,
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::ProvingGroundUserSpace,
            None,
            &missing,
        )
        .expect("dev-isolated zero-loss proxy succeeds");
        assert_eq!(
            plan,
            ResolvedNetworkPlan::DevProxyNoSleepLoss {
                profile: NetworkLatencyProfile::Rtt20,
                round_trip: Duration::from_millis(20),
            }
        );
    }

    #[test]
    fn host_capabilities_bridge_honors_non_linux_and_disabled_netem() {
        let mac_caps = HostCapabilities {
            os: "macos".to_owned(),
            core_isolation: CoreIsolationMode::BestEffortQos,
            can_evict_executable_page_cache: false,
            can_use_tc_netem: false,
            supports_uncached_data_reads: true,
            optional: OptionalCapabilities {
                perf_event_paranoid: OptionalCapabilityState::Unavailable {
                    reason: "macos".to_owned(),
                },
                cgroup_v2: OptionalCapabilityState::Unavailable {
                    reason: "macos".to_owned(),
                },
                tc_netem: OptionalCapabilityState::Unavailable {
                    reason: "not on macOS".to_owned(),
                },
                valgrind: OptionalCapabilityState::Unavailable {
                    reason: "macos".to_owned(),
                },
                samply: OptionalCapabilityState::Unavailable {
                    reason: "macos".to_owned(),
                },
            },
        };
        let err = validate_wan_shaping_for_host_capabilities(
            ExecutionClass::StrictExclusive,
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::KernelTcNetem,
            None,
            &mac_caps,
        )
        .expect_err("strict-exclusive WAN on macOS must fail closed with InvalidatedNetwork");
        assert_eq!(
            err.failure_status(),
            Some(HostFailureStatus::InvalidatedNetwork)
        );
    }
}
