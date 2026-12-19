//! Ephemeral Linux `veth` (`MTU = 1500`) + `IFB` `tc netem` topology,
//! pure iproute2 command-plan builder, and RAII [`VethIfbShaper`] lifecycle.
#![expect(
    clippy::disallowed_types,
    reason = "monotonic ephemeral topology counter runs outside loom in goodfetch-bench (ADR 0060)"
)]

use std::fmt;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use super::{ETHERNET_MTU, NetAdminPrivilege, WanProfileSpec, build_privileged_command};
use crate::schema::MicroError;
use crate::types::HostError;

/// Monotonic sequence counter preventing collisions across parallel tests or
/// repeated runs within one process.
static TOPOLOGY_SEQ: AtomicU32 = AtomicU32::new(1);

/// Ephemeral Linux `veth` + `IFB` + network namespace addressing layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VethIfbTopology {
    /// Isolated server network namespace name (`gf-bench-<pid>-<seq>`).
    pub netns: String,
    /// Host-side `veth` device name (`<= 15` ASCII bytes).
    pub host_veth: String,
    /// Peer (server-namespace) `veth` device name (`<= 15` ASCII bytes).
    pub peer_veth: String,
    /// Host-side `IFB` ingress-shaping device name (`<= 15` ASCII bytes).
    pub ifb_device: String,
    /// Host-side IPv4 endpoint (`10.201.<hi>.<lo*4 + 1>`).
    pub host_ip: Ipv4Addr,
    /// Peer-side (Proving ground) IPv4 endpoint (`10.201.<hi>.<lo*4 + 2>`).
    pub peer_ip: Ipv4Addr,
    /// Point-to-point subnet prefix length (`30`).
    pub prefix_len: u8,
    /// Configured MTU for `host_veth`, `peer_veth`, and `ifb_device` (`1500`).
    pub mtu: u16,
}

impl VethIfbTopology {
    /// Allocates a collision-free ephemeral topology for the current process
    /// using PID and an atomic sequence counter.
    #[must_use]
    pub fn allocate_unique() -> Self {
        let pid = std::process::id();
        let seq = TOPOLOGY_SEQ.fetch_add(1, Ordering::Relaxed);
        Self::from_ids(pid, seq)
    }

    /// Deterministically derives an ephemeral topology from `(pid, seq)`.
    #[must_use]
    pub fn from_ids(pid: u32, seq: u32) -> Self {
        // Mix PID and sequence into a 24-bit hex tag (6 chars) so every
        // Linux interface name is 10 bytes (`<= MAX_LINUX_IFNAME_LEN = 15`).
        let mixed = pid.wrapping_mul(0x9E37_79B1) ^ seq.wrapping_mul(0x85EB_CA6B);
        let tag = format!("{:06x}", mixed & 0x00FF_FFFF);

        // Select one of 16,383 disjoint `/30` subnets in `10.201.0.0/16`
        // (skipping subnet 0 so `.0` network is unused).
        let subnet_idx = (mixed % 16_383) + 1;
        let hi = u8::try_from((subnet_idx >> 6) & 0xFF).unwrap_or(1);
        let lo = u8::try_from((subnet_idx & 0x3F) << 2).unwrap_or(4);

        let host_ip = Ipv4Addr::new(10, 201, hi, lo + 1);
        let peer_ip = Ipv4Addr::new(10, 201, hi, lo + 2);

        Self {
            netns: format!("gf-bench-{pid}-{seq}"),
            host_veth: format!("gfh-{tag}"),
            peer_veth: format!("gfp-{tag}"),
            ifb_device: format!("gfi-{tag}"),
            host_ip,
            peer_ip,
            prefix_len: 30,
            mtu: ETHERNET_MTU,
        }
    }

    /// Socket bind address (`<peer_ip>:0`) passed to `goodfetch-proving-ground serve --address`.
    #[must_use]
    pub fn server_bind_addr(&self) -> String {
        format!("{}:0", self.peer_ip)
    }
}

/// One external `ip` or `tc` command in a [`VethIfbPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetCommand {
    /// Base command name (`"ip"` or `"tc"`).
    pub program: String,
    /// Command arguments passed directly without a shell.
    pub args: Vec<String>,
}

impl NetCommand {
    fn ip<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: "ip".to_owned(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    fn tc(args: Vec<String>) -> Self {
        Self {
            program: "tc".to_owned(),
            args,
        }
    }
}

impl fmt::Display for NetCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.program, self.args.join(" "))
    }
}

/// Pure, inspectable setup and teardown command plan for symmetric `veth`
/// (`MTU = 1500`) + `IFB` `tc netem` shaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VethIfbPlan {
    /// Commands that create the netns, MTU-1500 `veth` pair, MTU-1500 `IFB`
    /// device, egress `netem`, ingress->IFB `mirred` redirect, and ingress `netem`.
    pub setup: Vec<NetCommand>,
    /// Idempotent teardown commands removing `IFB`, `veth`, and `netns`.
    pub teardown: Vec<NetCommand>,
}

impl VethIfbPlan {
    /// Builds the exact iproute2 setup and teardown command plan for
    /// `(topology, spec)` without touching host `lo` or any primary host NIC.
    #[must_use]
    pub fn build(topology: &VethIfbTopology, spec: &WanProfileSpec) -> Self {
        let mtu = spec.mtu.to_string();
        let host_cidr = format!("{}/{}", topology.host_ip, topology.prefix_len);
        let peer_cidr = format!("{}/{}", topology.peer_ip, topology.prefix_len);

        let mut setup = vec![
            NetCommand::ip(["netns", "add", &topology.netns]),
            NetCommand::ip([
                "link",
                "add",
                &topology.host_veth,
                "type",
                "veth",
                "peer",
                "name",
                &topology.peer_veth,
            ]),
            NetCommand::ip(["link", "set", "dev", &topology.host_veth, "mtu", &mtu]),
            NetCommand::ip([
                "link",
                "set",
                "dev",
                &topology.peer_veth,
                "netns",
                &topology.netns,
            ]),
            NetCommand::ip(["-n", &topology.netns, "link", "set", "dev", "lo", "up"]),
            NetCommand::ip([
                "-n",
                &topology.netns,
                "link",
                "set",
                "dev",
                &topology.peer_veth,
                "mtu",
                &mtu,
            ]),
            NetCommand::ip(["addr", "add", &host_cidr, "dev", &topology.host_veth]),
            NetCommand::ip([
                "-n",
                &topology.netns,
                "addr",
                "add",
                &peer_cidr,
                "dev",
                &topology.peer_veth,
            ]),
            NetCommand::ip(["link", "set", "dev", &topology.host_veth, "up"]),
            NetCommand::ip([
                "-n",
                &topology.netns,
                "link",
                "set",
                "dev",
                &topology.peer_veth,
                "up",
            ]),
            NetCommand::ip(["link", "add", &topology.ifb_device, "type", "ifb"]),
            NetCommand::ip([
                "link",
                "set",
                "dev",
                &topology.ifb_device,
                "mtu",
                &mtu,
                "up",
            ]),
        ];
        setup.extend(build_symmetric_tc_commands(topology, spec));

        let teardown = vec![
            NetCommand::ip(["link", "del", "dev", &topology.ifb_device]),
            NetCommand::ip(["link", "del", "dev", &topology.host_veth]),
            NetCommand::ip(["netns", "del", &topology.netns]),
        ];

        Self { setup, teardown }
    }
}

fn build_symmetric_tc_commands(
    topology: &VethIfbTopology,
    spec: &WanProfileSpec,
) -> Vec<NetCommand> {
    vec![
        // Symmetric egress shaping on host_veth (client -> Proving ground).
        NetCommand::tc(spec.netem_qdisc_args(&topology.host_veth)),
        // Redirect all ingress traffic on host_veth (Proving ground -> client) to IFB.
        NetCommand::tc(vec![
            "qdisc".to_owned(),
            "add".to_owned(),
            "dev".to_owned(),
            topology.host_veth.clone(),
            "handle".to_owned(),
            "ffff:".to_owned(),
            "ingress".to_owned(),
        ]),
        NetCommand::tc(vec![
            "filter".to_owned(),
            "add".to_owned(),
            "dev".to_owned(),
            topology.host_veth.clone(),
            "parent".to_owned(),
            "ffff:".to_owned(),
            "protocol".to_owned(),
            "all".to_owned(),
            "u32".to_owned(),
            "match".to_owned(),
            "u32".to_owned(),
            "0".to_owned(),
            "0".to_owned(),
            "action".to_owned(),
            "mirred".to_owned(),
            "egress".to_owned(),
            "redirect".to_owned(),
            "dev".to_owned(),
            topology.ifb_device.clone(),
        ]),
        // Symmetric ingress shaping on IFB (Proving ground -> client).
        NetCommand::tc(spec.netem_qdisc_args(&topology.ifb_device)),
    ]
}

/// Active RAII handle owning an ephemeral Linux `veth` (`MTU = 1500`) + `IFB`
/// `tc netem` network namespace pair.
///
/// Dropping this handle terminates any remaining processes inside the ephemeral
/// namespace and deletes the `IFB`, `veth`, and network namespace cleanly.
#[derive(Debug)]
pub struct VethIfbShaper {
    topology: VethIfbTopology,
    spec: WanProfileSpec,
    privilege: NetAdminPrivilege,
    plan: VethIfbPlan,
    active: bool,
}

impl VethIfbShaper {
    /// Creates and activates a symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem`
    /// network link for `spec`.
    ///
    /// If any setup step fails, all previously created devices/namespaces are
    /// rolled back before returning [`HostError::InvalidatedNetwork`].
    ///
    /// # Errors
    ///
    /// Returns [`HostError::InvalidatedNetwork`] if Linux shaping capability is
    /// unavailable, any `ip`/`tc` setup step fails, or MTU 1500 verification fails.
    pub fn create(spec: WanProfileSpec, privilege: NetAdminPrivilege) -> Result<Self, HostError> {
        if !cfg!(target_os = "linux") {
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![format!(
                    "symmetric veth/IFB tc netem is unsupported on `{}`",
                    std::env::consts::OS
                )],
            });
        }
        if !privilege.is_available() {
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![
                    "cannot create veth/IFB shaper without CAP_NET_ADMIN or sudo -n".to_owned(),
                ],
            });
        }
        if spec.mtu != ETHERNET_MTU {
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![format!(
                    "symmetric veth/IFB shaper requires MTU {ETHERNET_MTU}, got {}",
                    spec.mtu
                )],
            });
        }

        let topology = VethIfbTopology::allocate_unique();
        let plan = VethIfbPlan::build(&topology, &spec);

        for cmd in &plan.setup {
            if let Err(err) = execute_net_command(&privilege, cmd) {
                run_teardown_best_effort(&privilege, &plan);
                return Err(HostError::InvalidatedNetwork {
                    reasons: vec![format!("failed setting up veth/IFB shaper: {err}")],
                });
            }
        }

        // Verify live kernel MTU == 1500 on both host veth and IFB devices.
        if let Err(reason) = verify_device_mtu(&privilege, &topology.host_veth, ETHERNET_MTU)
            .and_then(|()| verify_device_mtu(&privilege, &topology.ifb_device, ETHERNET_MTU))
        {
            run_teardown_best_effort(&privilege, &plan);
            return Err(HostError::InvalidatedNetwork {
                reasons: vec![reason],
            });
        }

        Ok(Self {
            topology,
            spec,
            privilege,
            plan,
            active: true,
        })
    }

    /// Returns the ephemeral `veth`/`IFB` topology metadata.
    #[must_use]
    pub const fn topology(&self) -> &VethIfbTopology {
        &self.topology
    }

    /// Returns the active [`WanProfileSpec`] enforced on both egress and ingress.
    #[must_use]
    pub const fn spec(&self) -> &WanProfileSpec {
        &self.spec
    }

    /// Returns the privilege mechanism used to manage this shaper.
    #[must_use]
    pub const fn privilege(&self) -> &NetAdminPrivilege {
        &self.privilege
    }

    /// Builds a [`Command`] configured to run `program` with `args` inside the
    /// peer network namespace (`ip netns exec`) with `stdin`/`stderr` set to null
    /// and `stdout` piped. Callers may attach pre-exec hooks (such as Linux CPU
    /// affinity pinning) before spawning.
    #[must_use]
    pub fn build_netns_command(&self, program: &Path, args: &[String]) -> Command {
        let mut cmd: Command = build_privileged_command(&self.privilege, "ip");
        cmd.args(["netns", "exec", &self.topology.netns]);
        cmd.arg(program);
        cmd.args(args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }

    /// Spawns `program` with `args` inside the peer network namespace (`ip netns exec`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::Io`] if spawning fails.
    pub fn spawn_in_netns(&self, program: &Path, args: &[String]) -> Result<Child, MicroError> {
        let mut cmd = self.build_netns_command(program, args);
        cmd.spawn().map_err(|source| MicroError::Io {
            context: format!(
                "spawning `{}` inside netns `{}`",
                program.display(),
                self.topology.netns
            ),
            source,
        })
    }

    /// Terminates every process currently inside the ephemeral network namespace.
    pub fn terminate_netns_processes(&self) {
        if !self.active {
            return;
        }
        let Ok(output) = build_privileged_command(&self.privilege, "ip")
            .args(["netns", "pids", &self.topology.netns])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let pids: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter(|token| token.bytes().all(|b| b.is_ascii_digit()))
            .map(str::to_owned)
            .collect();
        if pids.is_empty() {
            return;
        }
        let _ = build_privileged_command(&self.privilege, "kill")
            .arg("-TERM")
            .args(&pids)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = build_privileged_command(&self.privilege, "kill")
            .arg("-KILL")
            .args(&pids)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// Explicitly tears down the `IFB`, `veth`, and network namespace immediately.
    pub fn teardown(&mut self) {
        if !self.active {
            return;
        }
        self.terminate_netns_processes();
        run_teardown_best_effort(&self.privilege, &self.plan);
        self.active = false;
    }
}

impl Drop for VethIfbShaper {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn execute_net_command(privilege: &NetAdminPrivilege, net_cmd: &NetCommand) -> Result<(), String> {
    let output = build_privileged_command(privilege, &net_cmd.program)
        .args(&net_cmd.args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("failed spawning `{net_cmd}`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{net_cmd}` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

fn run_teardown_best_effort(privilege: &NetAdminPrivilege, plan: &VethIfbPlan) {
    for cmd in &plan.teardown {
        let _ = build_privileged_command(privilege, &cmd.program)
            .args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn verify_device_mtu(
    privilege: &NetAdminPrivilege,
    dev: &str,
    expected_mtu: u16,
) -> Result<(), String> {
    let output = build_privileged_command(privilege, "ip")
        .args(["-o", "link", "show", "dev", dev])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("spawning `ip -o link show dev {dev}`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`ip -o link show dev {dev}` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let observed = parse_ip_link_mtu(&stdout, dev)?;
    if observed != expected_mtu {
        return Err(format!(
            "interface `{dev}` MTU was {observed}, expected {expected_mtu}"
        ));
    }
    Ok(())
}

/// Parses the `mtu <N>` token from `ip -o link show dev <dev>` output.
///
/// Queries netlink in the active network namespace instead of reading
/// `/sys/class/net/<dev>/mtu`, which still reflects the root netns `sysfs`
/// mount inside `nsenter --net=...` containers (`ci/egress/under-deny.sh`).
pub(crate) fn parse_ip_link_mtu(output: &str, dev: &str) -> Result<u16, String> {
    let mut tokens = output.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "mtu" {
            let raw = tokens.next().ok_or_else(|| {
                format!(
                    "missing MTU value after `mtu` in `ip -o link show dev {dev}` output: `{}`",
                    output.trim()
                )
            })?;
            return raw.parse::<u16>().map_err(|err| {
                format!("parsing MTU `{raw}` from `ip -o link show dev {dev}` output: {err}")
            });
        }
    }
    Err(format!(
        "no `mtu <N>` token found in `ip -o link show dev {dev}` output: `{}`",
        output.trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ip_link_mtu_extracts_mtu_from_iproute2_oneline_output() {
        let veth_line = "12: gfh-1a2b3c@if11: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc netem state UP mode DEFAULT group default qlen 1000\\    link/ether aa:bb:cc:dd:ee:ff brd ff:ff:ff:ff:ff:ff link-netns gf-bench-42-1\n";
        assert_eq!(parse_ip_link_mtu(veth_line, "gfh-1a2b3c"), Ok(1500));

        let ifb_line = "13: gfi-1a2b3c: <BROADCAST,NOARP,UP,LOWER_UP> mtu 1500 qdisc netem state UNKNOWN mode DEFAULT group default qlen 32\\    link/ether 00:11:22:33:44:55 brd ff:ff:ff:ff:ff:ff\n";
        assert_eq!(parse_ip_link_mtu(ifb_line, "gfi-1a2b3c"), Ok(1500));

        let lo_line = "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000\\    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00\n";
        let err = parse_ip_link_mtu(lo_line, "lo").expect_err("65536 overflows u16");
        assert!(err.contains("parsing MTU `65536`"), "got: {err}");

        let missing = "12: gfh-1a2b3c: <UP> qdisc noqueue state UP\n";
        let err = parse_ip_link_mtu(missing, "gfh-1a2b3c").expect_err("missing mtu must fail");
        assert!(err.contains("no `mtu <N>` token"), "got: {err}");

        let trailing = "12: gfh-1a2b3c: <UP> mtu";
        let err = parse_ip_link_mtu(trailing, "gfh-1a2b3c").expect_err("trailing mtu must fail");
        assert!(err.contains("missing MTU value"), "got: {err}");

        let non_numeric = "12: gfh-1a2b3c: <UP> mtu auto qdisc noqueue";
        let err = parse_ip_link_mtu(non_numeric, "gfh-1a2b3c").expect_err("invalid mtu must fail");
        assert!(err.contains("parsing MTU `auto`"), "got: {err}");
    }
}
