//! The macOS applier (ADR 0033, issue 867): generates a Seatbelt profile
//! (SBPL) from a [`Policy`] and optional loopback proxy port, applies it via
//! the in-house two-function `sandbox_init` / `sandbox_free_error` binding in
//! `seatbelt` (the one `unsafe` module for macOS), sets rlimits for CPU time
//! and open files (`limits`), and exposes the macOS probe tables checked on
//! every OS (ADR 0067).
//!
//! ## How a live confined process shows its sandbox on macOS
//!
//! On macOS, a live confined process shows its active Seatbelt sandbox through
//! `sandbox_check(pid, NULL, SANDBOX_FILTER_NONE)` (`libSystem`), which
//! returns `1` when a Seatbelt profile is active on `pid`, `0` when the
//! process is unconfined, and `-1` on error. Both the probe runner
//! (`Probe::Mechanism`) and external inspectors call [`is_sandboxed`] to assert
//! the mechanism rather than inferring it from a failed syscall alone.
//!
//! ## Memory limits on macOS
//!
//! An unprivileged macOS process cannot enforce a per-process memory cap via
//! rlimits, so `limits` sets `RLIMIT_CPU` and `RLIMIT_NOFILE` alone; memory is
//! sampled once per `governor.sample_interval` by the engine's Resource
//! governor (ADR 0040) via `proc_pid_rusage` (`ri_phys_footprint`), which
//! kills the instance with `plugin_limit_exceeded` once it passes the
//! manifest's memory limit.

#[cfg(target_os = "macos")]
pub mod host;
#[cfg(target_os = "macos")]
pub mod limits;
#[cfg(target_os = "macos")]
pub mod probe;
#[cfg(target_os = "macos")]
mod seatbelt;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use goodfetch_protocol::plugin::NetworkLevel;
use serde::{Deserialize, Serialize};

use crate::deny_list::Denied;
use crate::policy::Policy;
use crate::probes::{
    Access, Errno, Mismatch, OsOpCase, OsOpRule, OsPathCase, Outcome, Placed, check_os_table,
};
use crate::seccomp::Verdict;

/// Mach services macOS name resolution uses: excluded at `none` and
/// `proxy_tcp` so a Plugin cannot exfiltrate data via DNS queries (ADR 0033),
/// allowed at `direct`.
pub const DNS_MACH_SERVICES: &[&str] = &[
    "com.apple.dnssd.service",
    "com.apple.mDNSResponder",
    "com.apple.SystemConfiguration.DNSConfiguration",
];

/// What confines a process on macOS, asserted by every probe runner so a
/// silent fallback fails (ADR 0067).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mechanism {
    /// Apple Seatbelt applied via `sandbox_init`, confirmed active on the live
    /// process via `sandbox_check(pid, NULL, SANDBOX_FILTER_NONE) == 1`.
    Seatbelt,
}

/// A Seatbelt operation probed by `probes/macos/*.toml` (ADR 0067).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatbeltOperation {
    /// Outgoing IPv4/IPv6 TCP connection to a non-proxy destination.
    NetworkOutboundIp,
    /// Outgoing TCP connection to the instance's loopback proxy port.
    NetworkOutboundProxy,
    /// Incoming TCP connection acceptance.
    NetworkInbound,
    /// Binding a TCP or UDP listening socket.
    NetworkBind,
    /// Connecting or binding a non-system Unix-domain socket.
    NetworkUnixSocket,
    /// DNS name resolution through macOS's `mDNSResponder` / Mach service.
    MachLookupDns,
    /// Spawning a child process via `fork`.
    ProcessFork,
    /// Sending a signal to a process outside the confined instance.
    SignalOutside,
}

/// One declarative Seatbelt rule for a network level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatbeltRule {
    pub name: &'static str,
    pub operation: SeatbeltOperation,
    pub verdict: Verdict,
}

const fn rule(name: &'static str, operation: SeatbeltOperation, verdict: Verdict) -> SeatbeltRule {
    SeatbeltRule {
        name,
        operation,
        verdict,
    }
}

/// The declarative Seatbelt operation rules enforced at `level` (ADR 0033).
#[must_use]
pub fn rules(level: NetworkLevel) -> Vec<SeatbeltRule> {
    match level {
        NetworkLevel::None => vec![
            rule(
                "network.outbound_ip",
                SeatbeltOperation::NetworkOutboundIp,
                Verdict::Refuse,
            ),
            rule(
                "network.inbound",
                SeatbeltOperation::NetworkInbound,
                Verdict::Refuse,
            ),
            rule(
                "network.bind",
                SeatbeltOperation::NetworkBind,
                Verdict::Refuse,
            ),
            rule(
                "network.unix_socket",
                SeatbeltOperation::NetworkUnixSocket,
                Verdict::Refuse,
            ),
            rule(
                "mach.dns",
                SeatbeltOperation::MachLookupDns,
                Verdict::Refuse,
            ),
            rule(
                "process.fork",
                SeatbeltOperation::ProcessFork,
                Verdict::Refuse,
            ),
        ],
        NetworkLevel::ProxyTcp => vec![
            rule(
                "network.outbound_proxy",
                SeatbeltOperation::NetworkOutboundProxy,
                Verdict::Allow,
            ),
            rule(
                "network.outbound_ip",
                SeatbeltOperation::NetworkOutboundIp,
                Verdict::Refuse,
            ),
            rule(
                "network.inbound",
                SeatbeltOperation::NetworkInbound,
                Verdict::Refuse,
            ),
            rule(
                "network.bind",
                SeatbeltOperation::NetworkBind,
                Verdict::Refuse,
            ),
            rule(
                "network.unix_socket",
                SeatbeltOperation::NetworkUnixSocket,
                Verdict::Refuse,
            ),
            rule(
                "mach.dns",
                SeatbeltOperation::MachLookupDns,
                Verdict::Refuse,
            ),
            rule(
                "process.fork",
                SeatbeltOperation::ProcessFork,
                Verdict::Allow,
            ),
        ],
        NetworkLevel::Direct => vec![
            rule(
                "network.outbound_ip",
                SeatbeltOperation::NetworkOutboundIp,
                Verdict::Allow,
            ),
            rule(
                "network.inbound",
                SeatbeltOperation::NetworkInbound,
                Verdict::Refuse,
            ),
            rule(
                "network.bind",
                SeatbeltOperation::NetworkBind,
                Verdict::Refuse,
            ),
            rule(
                "network.unix_socket",
                SeatbeltOperation::NetworkUnixSocket,
                Verdict::Refuse,
            ),
            rule("mach.dns", SeatbeltOperation::MachLookupDns, Verdict::Allow),
            rule(
                "process.fork",
                SeatbeltOperation::ProcessFork,
                Verdict::Allow,
            ),
        ],
    }
}

/// Why a macOS process was not confined.
#[derive(Debug, thiserror::Error)]
pub enum ConfineError {
    /// The host refused Seatbelt confinement (`confinement_unavailable`),
    /// never weakened.
    #[error("this macOS host cannot confine a Plugin with Seatbelt: {0}")]
    Unavailable(String),
    /// A policy path contains a NUL byte or cannot be represented in SBPL.
    #[error("path `{}` cannot be encoded in a Seatbelt profile", .0.display())]
    InvalidPath(PathBuf),
    /// `proxy_tcp` requires the engine's loopback proxy port so Seatbelt can
    /// restrict outgoing traffic to that port alone.
    #[error("`proxy_tcp` on macOS requires a loopback proxy port")]
    MissingProxyPort,
    /// Seatbelt failed to compile or install the generated profile.
    #[error("Seatbelt refused the generated profile: {0}")]
    Apply(String),
}

/// Generates the Seatbelt profile (SBPL) for `policy` (ADR 0033).
///
/// At [`NetworkLevel::ProxyTcp`], `proxy_port` must name the engine's
/// per-instance loopback proxy port so outgoing traffic is permitted to that
/// loopback port alone; passing `None` returns [`ConfineError::MissingProxyPort`]
/// rather than weakening confinement.
///
/// # Errors
///
/// Returns [`ConfineError::MissingProxyPort`] when `policy.network_level` is
/// [`NetworkLevel::ProxyTcp`] and `proxy_port` is `None`, or
/// [`ConfineError::InvalidPath`] when any granted path contains a NUL byte or
/// non-UTF-8 characters.
pub fn profile(policy: &Policy, proxy_port: Option<u16>) -> Result<String, ConfineError> {
    if policy.network_level == NetworkLevel::ProxyTcp && proxy_port.is_none() {
        return Err(ConfineError::MissingProxyPort);
    }

    let mut out = String::from("(version 1)\n(deny default)\n");
    out.push_str("(allow process-info* (target self))\n");
    out.push_str("(allow signal (target self))\n");
    out.push_str("(allow sysctl-read)\n");
    if policy.network_level != NetworkLevel::None || policy.limits.processes > 1 {
        out.push_str("(allow process-fork)\n");
    }

    emit_system_runtime_rules(&mut out);

    // Ancestor metadata traversal (stat/realpath only, never reading directory
    // contents or files) for system library roots and granted paths.
    let mut ancestors: BTreeSet<String> = SYSTEM_ANCESTORS
        .iter()
        .map(|ancestor| (*ancestor).to_owned())
        .collect();
    for path in policy
        .reads
        .iter()
        .chain(&policy.writes)
        .chain(&policy.executables)
    {
        for variant in path_variants(path)? {
            let mut cursor = variant.as_path();
            while let Some(parent) = cursor.parent() {
                if let Some(text) = parent.to_str()
                    && !text.is_empty()
                {
                    ancestors.insert(text.to_owned());
                }
                cursor = parent;
            }
        }
    }
    if !ancestors.is_empty() {
        out.push_str("(allow file-read-metadata");
        for ancestor in &ancestors {
            let escaped = escape_sbpl(ancestor);
            let _ = write!(out, "\n  (literal \"{escaped}\")");
        }
        out.push_str(")\n");
    }

    // Granted reads (bundle, runtime, manifest files).
    for path in &policy.reads {
        for variant in path_variants(path)? {
            let escaped = escape_sbpl(&path_to_utf8(&variant)?);
            let _ = writeln!(out, "(allow file-read* (subpath \"{escaped}\"))");
        }
    }

    // Granted writes (instance private temporary folders).
    for path in &policy.writes {
        for variant in path_variants(path)? {
            let escaped = escape_sbpl(&path_to_utf8(&variant)?);
            let _ = writeln!(
                out,
                "(allow file-read* file-write* (subpath \"{escaped}\"))"
            );
        }
    }

    // Granted executables (bundle entrypoint, runtime, manifest processes).
    // Keep file and process operation domains in separate `(allow ...)` rules:
    // Apple's `libsandbox` rejects/mishandles heterogeneous domains combined
    // in a single rule.
    for path in &policy.executables {
        for variant in path_variants(path)? {
            let escaped = escape_sbpl(&path_to_utf8(&variant)?);
            let _ = writeln!(
                out,
                "(allow file-read* file-map-executable (subpath \"{escaped}\"))"
            );
            let _ = writeln!(out, "(allow process-exec (subpath \"{escaped}\"))");
        }
    }

    // Network and Mach service rules per network level (ADR 0033).
    out.push_str("(deny network*)\n");
    match policy.network_level {
        NetworkLevel::None => {
            emit_deny_dns_mach(&mut out);
        }
        NetworkLevel::ProxyTcp => {
            let port = proxy_port.expect("invariant: checked Some above for ProxyTcp");
            let _ = writeln!(
                out,
                "(allow network-outbound (remote tcp \"localhost:{port}\"))"
            );
            emit_deny_dns_mach(&mut out);
        }
        NetworkLevel::Direct => {
            out.push_str("(allow network-outbound (remote ip))\n");
            out.push_str(
                "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
            );
            out.push_str("(allow mach-lookup");
            for service in DNS_MACH_SERVICES {
                let _ = write!(out, "\n  (global-name \"{service}\")");
            }
            out.push_str(")\n");
        }
    }

    Ok(out)
}

/// Ancestor directories of the fixed macOS system library and Cryptex roots
/// permitted for `file-read-metadata` (`stat`/`realpath` traversal only).
const SYSTEM_ANCESTORS: &[&str] = &[
    "/",
    "/usr",
    "/usr/local",
    "/System",
    "/System/Volumes",
    "/System/Volumes/Data",
    "/System/Volumes/Preboot",
    "/Library",
    "/dev",
    "/opt",
    "/opt/homebrew",
    "/private",
    "/private/var",
    "/private/var/db",
    "/private/etc",
    "/etc",
];

/// Emits the read-only system runtime library, Cryptex dyld shared-cache,
/// executable-mapping, and basic device-node rules required by `dyld` after
/// `exec()` on macOS 13–15 without broadening user-home access.
fn emit_system_runtime_rules(out: &mut String) {
    out.push_str(
        "(allow file-read*\n\
         \x20 (subpath \"/usr/lib\")\n\
         \x20 (subpath \"/usr/share\")\n\
         \x20 (subpath \"/System/Library\")\n\
         \x20 (subpath \"/System/Cryptexes\")\n\
         \x20 (subpath \"/System/Volumes/Preboot/Cryptexes\")\n\
         \x20 (subpath \"/private/var/db/dyld\")\n\
         \x20 (subpath \"/Library/Apple\")\n\
         \x20 (subpath \"/opt/homebrew/lib\")\n\
         \x20 (subpath \"/opt/homebrew/opt\")\n\
         \x20 (subpath \"/opt/homebrew/Cellar\")\n\
         \x20 (subpath \"/usr/local/lib\")\n\
         \x20 (subpath \"/usr/local/opt\")\n\
         \x20 (subpath \"/usr/local/Cellar\")\n\
         \x20 (literal \"/dev/null\")\n\
         \x20 (literal \"/dev/urandom\")\n\
         \x20 (literal \"/dev/random\")\n\
         \x20 (literal \"/dev/zero\"))\n",
    );
    out.push_str(
        "(allow file-map-executable\n\
         \x20 (subpath \"/usr/lib\")\n\
         \x20 (subpath \"/System/Library\")\n\
         \x20 (subpath \"/Library\")\n\
         \x20 (subpath \"/System/Cryptexes\")\n\
         \x20 (subpath \"/System/Volumes/Preboot/Cryptexes\")\n\
         \x20 (subpath \"/private/var/db/dyld\")\n\
         \x20 (subpath \"/opt/homebrew/lib\")\n\
         \x20 (subpath \"/opt/homebrew/opt\")\n\
         \x20 (subpath \"/opt/homebrew/Cellar\")\n\
         \x20 (subpath \"/usr/local/lib\")\n\
         \x20 (subpath \"/usr/local/opt\")\n\
         \x20 (subpath \"/usr/local/Cellar\"))\n",
    );
    // macOS 15's dyld and runtime start-up read the root directory itself;
    // without this rule the Release suite's `macos-arm64` `plugin-shim`
    // launches aborted before the Plugin's `main` (#412). `literal` grants
    // listing `/` only, never reading anything below it.
    out.push_str("(allow file-read-data (literal \"/\"))\n");
    out.push_str("(allow file-write-data (literal \"/dev/null\"))\n");
    // Since macOS 13 the OS Cryptex (`/System/Volumes/Preboot/Cryptexes/OS`,
    // mounted at `/System/Cryptexes/OS`) holds the dyld shared cache and
    // system images that macOS 15's dyld execs while starting the Plugin's
    // executable, so `process-exec` limited to `/usr/lib/dyld` made those
    // launches fail (#412). Any image exec'd from these trees inherits this
    // profile, and `process-fork` stays gated by the policy, so they add no
    // capability beyond the profile itself. Narrowing them to single paths
    // needs a macOS 15 host to check against.
    out.push_str(
        "(allow process-exec\n\
         \x20 (literal \"/usr/lib/dyld\")\n\
         \x20 (subpath \"/System/Cryptexes\")\n\
         \x20 (subpath \"/System/Volumes/Preboot/Cryptexes\"))\n",
    );
}

fn emit_deny_dns_mach(out: &mut String) {
    out.push_str("(deny mach-lookup");
    for service in DNS_MACH_SERVICES {
        let _ = write!(out, "\n  (global-name \"{service}\")");
    }
    out.push_str(")\n");
}

fn path_to_utf8(path: &Path) -> Result<String, ConfineError> {
    let Some(text) = path.to_str() else {
        return Err(ConfineError::InvalidPath(path.to_path_buf()));
    };
    if text.contains('\0') {
        return Err(ConfineError::InvalidPath(path.to_path_buf()));
    }
    Ok(text.to_owned())
}

/// On macOS, `/var` and `/tmp` are symlinks to `/private/var` and
/// `/private/tmp`; emitting both ensures Seatbelt matches whichever spelling
/// the kernel resolves.
fn path_variants(path: &Path) -> Result<Vec<PathBuf>, ConfineError> {
    let text = path_to_utf8(path)?;
    let mut variants = vec![path.to_path_buf()];
    if let Some(rest) = text.strip_prefix("/var/") {
        variants.push(PathBuf::from(format!("/private/var/{rest}")));
    } else if text == "/var" {
        variants.push(PathBuf::from("/private/var"));
    } else if let Some(rest) = text.strip_prefix("/tmp/") {
        variants.push(PathBuf::from(format!("/private/tmp/{rest}")));
    } else if text == "/tmp" {
        variants.push(PathBuf::from("/private/tmp"));
    } else if let Some(rest) = text.strip_prefix("/private/var/") {
        variants.push(PathBuf::from(format!("/var/{rest}")));
    } else if let Some(rest) = text.strip_prefix("/private/tmp/") {
        variants.push(PathBuf::from(format!("/tmp/{rest}")));
    }
    Ok(variants)
}

fn escape_sbpl(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Confines the calling process on macOS to `policy` using Seatbelt
/// (`sandbox_init`).
///
/// # Errors
///
/// Returns [`ConfineError::Unavailable`] when this host refuses Seatbelt
/// confinement (e.g., nested inside an existing sandbox or `EPERM`), never
/// running weakened.
#[cfg(target_os = "macos")]
pub fn confine_self(policy: &Policy, proxy_port: Option<u16>) -> Result<Mechanism, ConfineError> {
    let text = profile(policy, proxy_port)?;
    let Ok(c_profile) = std::ffi::CString::new(text) else {
        return Err(ConfineError::Apply(
            "generated Seatbelt profile contained an interior NUL".to_owned(),
        ));
    };
    match seatbelt::apply(&c_profile) {
        Ok(()) => Ok(Mechanism::Seatbelt),
        Err(seatbelt::ApplyFailure::Unavailable(reason)) => Err(ConfineError::Unavailable(reason)),
        Err(seatbelt::ApplyFailure::Other(reason)) => Err(ConfineError::Apply(reason)),
    }
}

/// Whether the live macOS process `pid` is confined under a Seatbelt sandbox
/// (`sandbox_check(pid, NULL, SANDBOX_FILTER_NONE) == 1`).
#[cfg(target_os = "macos")]
#[must_use]
pub fn is_sandboxed(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(seatbelt::is_sandboxed)
}

/// Closes every open file descriptor above stderr (FD >= 3) before replacing
/// the launcher with the Plugin.
#[cfg(target_os = "macos")]
pub(crate) fn close_beyond_stdio() -> std::io::Result<()> {
    seatbelt::close_beyond_stdio()
}

/// The committed macOS Seatbelt probe table for `level` (ADR 0067).
#[must_use]
pub fn committed_probes(level: NetworkLevel) -> &'static str {
    match level {
        NetworkLevel::None => include_str!("../probes/macos/none.toml"),
        NetworkLevel::ProxyTcp => include_str!("../probes/macos/proxy_tcp.toml"),
        NetworkLevel::Direct => include_str!("../probes/macos/direct.toml"),
    }
}

/// One macOS network level's probe cases (ADR 0067): Seatbelt operations, the
/// signal rule, every macOS deny-list entry, and every policy file rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacOsProbeTable {
    pub operation: Vec<OperationCase>,
    pub path: Vec<MacOsPathCase>,
}

impl MacOsProbeTable {
    /// Parses a committed macOS probe table from TOML.
    ///
    /// # Errors
    ///
    /// Returns a TOML parse error if the table is malformed.
    pub fn read(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }
}

/// One Seatbelt operation probe case with its unconfined positive control and
/// exact confined outcome under Seatbelt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationCase {
    pub rule: String,
    pub operation: SeatbeltOperation,
    pub unconfined: Outcome,
    pub confined: Outcome,
}

/// One macOS filesystem probe case (deny-list entry or file rule) with its
/// unconfined positive control and exact confined outcome under Seatbelt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacOsPathCase {
    pub rule: String,
    pub access: Access,
    pub path: Placed,
    pub unconfined: Outcome,
    pub seatbelt: Outcome,
}

/// Checks `table` against `rules`, `denied` (`deny_list::on(Host::MacOs)`),
/// `FILE_RULES`, and `SIGNAL_RULE` (ADR 0067): returns empty when every rule
/// has a probe, no probe lacks a rule, and every refusal keeps a positive
/// control.
#[must_use]
pub fn check_probes(
    table: &MacOsProbeTable,
    level_rules: &[SeatbeltRule],
    denied: &[&Denied],
) -> Vec<Mismatch> {
    let op_cases: Vec<OsOpCase<'_>> = table
        .operation
        .iter()
        .map(|case| OsOpCase {
            rule: &case.rule,
            is_signal_op: case.operation == SeatbeltOperation::SignalOutside,
            unconfined: case.unconfined,
            confined: case.confined,
        })
        .collect();
    let path_cases: Vec<OsPathCase<'_>> = table
        .path
        .iter()
        .map(|case| OsPathCase {
            rule: &case.rule,
            path: &case.path,
            unconfined: case.unconfined,
            confined: case.seatbelt,
        })
        .collect();
    let op_rules: Vec<OsOpRule<'_>> = level_rules
        .iter()
        .map(|rule| OsOpRule {
            name: rule.name,
            verdict: rule.verdict,
        })
        .collect();
    check_os_table(&op_cases, &path_cases, &op_rules, denied, Errno::Eperm)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sbpl_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use goodfetch_protocol::plugin::{Limits, NetworkLevel};

    use super::profile;
    use crate::policy::Policy;

    fn sample_policy() -> Policy {
        Policy {
            network_level: NetworkLevel::None,
            reads: vec![
                PathBuf::from("/Users/alice/.goodfetch/plugins/demo/1.0.0"),
                PathBuf::from("/Users/alice/.goodfetch/runtimes/node-22"),
            ],
            writes: vec![PathBuf::from("/var/folders/tmp/instance-1")],
            executables: vec![
                PathBuf::from("/var/folders/tmp/bundle/probe"),
                PathBuf::from("/Users/alice/.goodfetch/runtimes/node-22"),
            ],
            env: BTreeMap::new(),
            limits: Limits::default(),
        }
    }

    #[test]
    fn profile_allows_file_map_executable_and_cryptex_roots_for_dyld() {
        let sbpl = profile(&sample_policy(), None).unwrap();

        assert!(
            sbpl.contains("(allow file-map-executable\n"),
            "missing system file-map-executable block:\n{sbpl}"
        );
        for root in [
            "/usr/lib",
            "/System/Library",
            "/Library",
            "/System/Cryptexes",
            "/System/Volumes/Preboot/Cryptexes",
            "/opt/homebrew/lib",
            "/opt/homebrew/opt",
            "/opt/homebrew/Cellar",
            "/usr/local/lib",
            "/usr/local/opt",
            "/usr/local/Cellar",
        ] {
            let needle = format!("(subpath \"{root}\")");
            assert!(
                sbpl.contains(&needle),
                "missing system root {root} in SBPL:\n{sbpl}"
            );
        }

        // Cryptex dyld shared-cache roots must be granted in BOTH file-read* and
        // file-map-executable so dyld can open and mmap them after exec().
        let read_block_start = sbpl.find("(allow file-read*\n").unwrap();
        let read_block_end = sbpl[read_block_start..].find("))\n").unwrap() + read_block_start;
        let read_block = &sbpl[read_block_start..read_block_end];
        assert!(read_block.contains("(subpath \"/System/Cryptexes\")"));
        assert!(read_block.contains("(subpath \"/System/Volumes/Preboot/Cryptexes\")"));
        assert!(read_block.contains("(subpath \"/private/var/db/dyld\")"));
        assert!(
            !read_block.contains("(subpath \"/Library\")"),
            "file-read* must stay tight on /Library/Apple and never grant /Library wholesale:\n{read_block}"
        );

        let map_block_start = sbpl.find("(allow file-map-executable\n").unwrap();
        let map_block_end = sbpl[map_block_start..].find("))\n").unwrap() + map_block_start;
        let map_block = &sbpl[map_block_start..map_block_end];
        assert!(map_block.contains("(subpath \"/usr/lib\")"));
        assert!(map_block.contains("(subpath \"/System/Library\")"));
        assert!(map_block.contains("(subpath \"/Library\")"));
        assert!(map_block.contains("(subpath \"/System/Cryptexes\")"));
        assert!(map_block.contains("(subpath \"/System/Volumes/Preboot/Cryptexes\")"));
        assert!(map_block.contains("(subpath \"/private/var/db/dyld\")"));

        // Plugin executables (and /var <-> /private/var variants) split file and
        // process operation domains into separate `(allow ...)` rules.
        assert!(!sbpl.contains("file-map-executable process-exec"));
        assert!(sbpl.contains(
            "(allow file-read* file-map-executable (subpath \"/var/folders/tmp/bundle/probe\"))"
        ));
        assert!(sbpl.contains("(allow process-exec (subpath \"/var/folders/tmp/bundle/probe\"))"));
        assert!(sbpl.contains(
            "(allow file-read* file-map-executable (subpath \"/private/var/folders/tmp/bundle/probe\"))"
        ));
        assert!(
            sbpl.contains(
                "(allow process-exec (subpath \"/private/var/folders/tmp/bundle/probe\"))"
            )
        );
        assert!(sbpl.contains(
            "(allow file-read* file-map-executable (subpath \"/Users/alice/.goodfetch/runtimes/node-22\"))"
        ));
        assert!(sbpl.contains(
            "(allow process-exec (subpath \"/Users/alice/.goodfetch/runtimes/node-22\"))"
        ));

        // macOS 15 Sequoia dyld/Cryptex execution and root directory metadata/read.
        assert!(sbpl.contains("(allow file-read-data (literal \"/\"))\n"));
        assert!(sbpl.contains(
            "(allow process-exec\n  (literal \"/usr/lib/dyld\")\n  (subpath \"/System/Cryptexes\")\n  (subpath \"/System/Volumes/Preboot/Cryptexes\"))\n"
        ));

        // Ancestor metadata traversal covers Cryptex and /private parent directories without granting reads.
        assert!(sbpl.contains("(literal \"/System/Volumes/Preboot\")"));
        assert!(sbpl.contains("(literal \"/System/Volumes/Data\")"));
        assert!(sbpl.contains("(literal \"/private/var/db\")"));
        assert!(sbpl.contains("(literal \"/private/etc\")"));
        assert!(sbpl.contains("(literal \"/etc\")"));
    }

    #[test]
    fn profile_keeps_user_home_secrets_and_writable_exec_denied() {
        let sbpl = profile(&sample_policy(), None).unwrap();

        // User home, secrets, and keychains are never granted file-read* or file-map-executable.
        for forbidden in [
            "(subpath \"/Users/alice\")",
            "(subpath \"/Users/alice/.ssh\")",
            "(subpath \"/Users/alice/Library\")",
            "(subpath \"/Users/alice/Library/Keychains\")",
            "(subpath \"/Library/Keychains\")",
            "(subpath \"/Users\")",
        ] {
            assert!(
                !sbpl.contains(forbidden),
                "SBPL must never grant {forbidden}:\n{sbpl}"
            );
        }

        // Instance write folders never receive file-map-executable or process-exec (W^X).
        assert!(sbpl.contains(
            "(allow file-read* file-write* (subpath \"/private/var/folders/tmp/instance-1\"))"
        ));
        assert!(
            !sbpl.contains("file-map-executable (subpath \"/private/var/folders/tmp/instance-1\")")
        );
        assert!(!sbpl.contains("process-exec (subpath \"/private/var/folders/tmp/instance-1\")"));
    }
}
