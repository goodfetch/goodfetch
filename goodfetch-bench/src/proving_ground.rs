//! Cross-platform helper for spawning or connecting to a local
//! `goodfetch-proving-ground` server during Layer 2 benchmarks (specs #4143).
//!
//! Ensures every spawned `goodfetch-proving-ground` child process is cleanly
//! terminated and reaped on [`Drop`] on Linux, macOS, and Windows.
//!
//! Size: one concern — lifecycle management, launch argument construction
//! (loopback, `veth`/`IFB` namespace, core pinning, `--workers`,
//! `--benchmark-observations`), shared DNS fixture helpers, and local HTTP/JSON
//! control endpoints for a single `ProvingGroundHandle`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use goodfetch_runtime::{Threads, named};
use goodfetch_test_support::{
    LOOPBACK_PORT_0, OBSERVATIONS_RESET_ROUTE, ROUTES, ServeLine, serve_arguments,
};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
#[expect(
    clippy::disallowed_types,
    reason = "connects directly to local loopback proving-ground HTTP fixture server"
)]
use tokio::net::TcpStream;

use crate::network::{
    ActiveNetworkLink, ETHERNET_MTU, NetworkShapingCapabilities, ResolvedNetworkPlan,
    SharedFixtureDnsResolver, VethIfbShaper, WanProfileSpec, validate_wan_shaping_capability,
};
use crate::schema::MicroError;
use crate::types::{ExecutionClass, HostError, NetworkLatencyProfile, NetworkShaperMode};

/// Configuration options when spawning a local `goodfetch-proving-ground`
/// server (#4690).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvingGroundLaunchOptions {
    /// Shaped network latency profile (`none`, `rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`).
    pub network_profile: NetworkLatencyProfile,
    /// Network shaper mode (`none`, `tc-netem`, `proving-ground-userspace`).
    pub shaper_mode: NetworkShaperMode,
    /// Bounded Tokio worker thread count (`--workers <N>`).
    pub workers: Option<NonZeroUsize>,
    /// Opt-in lock-free `--benchmark-observations` mode for timed high-RPS
    /// benchmarks and headroom certification (never enabled on `validate`).
    pub benchmark_observations: bool,
    /// Physical core indices to pin the spawned Proving ground process onto.
    pub pinned_cores: Vec<u32>,
}

/// Builds the exact `goodfetch-proving-ground serve` argument vector for `seed`,
/// `address`, `network_profile`, and `shaper_mode`.
///
/// Unshaped profiles (`NetworkLatencyProfile::None`) emit `--network-profile none`
/// without `--shaper`; shaped profiles (`rtt-0`, `rtt-20`, `rtt-100`, `rtt-300`)
/// append `--shaper netem` for [`NetworkShaperMode::KernelTcNetem`] or
/// `--shaper proxy --loss 0` (never simulating packet loss via async sleep timers)
/// for [`NetworkShaperMode::ProvingGroundUserSpace`].
#[must_use]
pub fn build_serve_command_args(
    seed: u64,
    address: &str,
    network_profile: NetworkLatencyProfile,
    shaper_mode: NetworkShaperMode,
) -> Vec<String> {
    let mut args = serve_arguments(seed, address, network_profile.proving_ground_arg()).to_vec();
    if network_profile.is_shaped() {
        let shaper = match shaper_mode {
            NetworkShaperMode::KernelTcNetem => "netem",
            NetworkShaperMode::None | NetworkShaperMode::ProvingGroundUserSpace => "proxy",
        };
        args.push("--shaper".to_owned());
        args.push(shaper.to_owned());
        if shaper == "proxy" {
            // Proxy link shaping must never simulate packet loss via async sleep timers.
            args.push("--loss".to_owned());
            args.push("0".to_owned());
        }
    }
    args
}

/// Builds the exact `goodfetch-proving-ground serve` argument vector including
/// bounded `--workers <N>` and opt-in `--benchmark-observations` (#4690).
#[must_use]
pub fn build_serve_command_args_with_options(
    seed: u64,
    address: &str,
    options: &ProvingGroundLaunchOptions,
) -> Vec<String> {
    let mut args =
        build_serve_command_args(seed, address, options.network_profile, options.shaper_mode);
    append_launch_option_args(&mut args, options);
    args
}

/// Builds the `goodfetch-proving-ground serve` argument vector for a server
/// running inside a symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem` network
/// namespace bound directly to the peer `veth` address.
///
/// Passes `--network-profile none` so neither loopback `tc netem` nor proxy
/// async-sleep packet-loss timers run inside the Proving ground process: all
/// delay, jitter, loss, and MTU-1500 framing are applied symmetrically by the
/// kernel `veth`/`IFB` qdiscs.
#[must_use]
pub fn build_veth_serve_command_args(seed: u64, peer_bind_address: &str) -> Vec<String> {
    serve_arguments(seed, peer_bind_address, "none").to_vec()
}

/// Builds the `goodfetch-proving-ground serve` argument vector for a server
/// running inside a symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem` network
/// namespace bound to `peer_bind_address`, explicitly authorizing the
/// host-side `veth` peer IP (`allowed_reset_peer`) for
/// `POST /observations/reset` under `--copy local`.
#[must_use]
pub fn build_veth_serve_command_args_for_peer(
    seed: u64,
    peer_bind_address: &str,
    allowed_reset_peer: IpAddr,
) -> Vec<String> {
    let mut args = build_veth_serve_command_args(seed, peer_bind_address);
    args.push("--allow-reset-peer".to_owned());
    args.push(allowed_reset_peer.to_string());
    args
}

fn append_launch_option_args(args: &mut Vec<String>, options: &ProvingGroundLaunchOptions) {
    if let Some(workers) = options.workers {
        args.push("--workers".to_owned());
        args.push(workers.get().to_string());
    }
    if options.benchmark_observations {
        args.push("--benchmark-observations".to_owned());
    }
}

/// Handle to either an externally managed or harness-spawned local
/// `goodfetch-proving-ground` server, optionally owning an ephemeral Linux
/// `veth` (`MTU = 1500`) + `IFB` `tc netem` network namespace.
#[derive(Debug)]
pub struct ProvingGroundHandle {
    address: SocketAddr,
    serve_line: Option<ServeLine>,
    child: Option<Child>,
    workers: Option<NonZeroUsize>,
    benchmark_observations: bool,
    pinned_cores: Vec<u32>,
    network_link: Option<ActiveNetworkLink>,
    veth_shaper: Option<VethIfbShaper>,
}

impl ProvingGroundHandle {
    /// Connects to an already running local `goodfetch-proving-ground` address.
    #[must_use]
    pub const fn connect(address: SocketAddr) -> Self {
        Self {
            address,
            serve_line: None,
            child: None,
            workers: None,
            benchmark_observations: false,
            pinned_cores: Vec::new(),
            network_link: None,
            veth_shaper: None,
        }
    }

    /// Starts a fresh `goodfetch-proving-ground` process on loopback (`127.0.0.1:0`)
    /// with the given deterministic `seed` and unshaped loopback networking.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if the binary cannot be located, fails to start,
    /// or fails to emit a valid JSON [`ServeLine`].
    pub fn start(seed: u64, bin_override: Option<&Path>) -> Result<Self, MicroError> {
        Self::start_with_options(seed, bin_override, &ProvingGroundLaunchOptions::default())
    }

    /// Starts a fresh `goodfetch-proving-ground` process using the given
    /// deterministic `seed`, [`NetworkLatencyProfile`], and [`NetworkShaperMode`].
    ///
    /// When `network_profile` is shaped with [`NetworkShaperMode::KernelTcNetem`],
    /// configures a symmetric `veth` (`MTU = 1500`) + `IFB` `tc netem` pair
    /// (never egress-only loopback `tc netem` or proxy sleep timers).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if required shaping capability is unavailable,
    /// the binary cannot be located, fails to start, or fails to emit a valid
    /// JSON [`ServeLine`].
    pub fn start_with_network(
        seed: u64,
        bin_override: Option<&Path>,
        network_profile: NetworkLatencyProfile,
        shaper_mode: NetworkShaperMode,
    ) -> Result<Self, MicroError> {
        let execution_class = if shaper_mode == NetworkShaperMode::KernelTcNetem {
            ExecutionClass::StrictExclusive
        } else {
            ExecutionClass::DevIsolated
        };
        let capabilities =
            if network_profile.is_shaped() && shaper_mode == NetworkShaperMode::KernelTcNetem {
                NetworkShapingCapabilities::probe()
            } else {
                NetworkShapingCapabilities {
                    os: std::env::consts::OS.to_owned(),
                    has_ip_command: false,
                    has_tc_command: false,
                    privilege: crate::network::NetAdminPrivilege::Unavailable {
                        reason: "not probed for non-netem dev-isolated run".to_owned(),
                    },
                    has_veth_support: false,
                    has_ifb_support: false,
                    has_netem_support: false,
                    has_netns_support: false,
                }
            };
        Self::start_for_execution_class(
            seed,
            bin_override,
            execution_class,
            network_profile,
            shaper_mode,
            None,
            &capabilities,
        )
    }

    /// Starts a fresh `goodfetch-proving-ground` process on loopback (`127.0.0.1:0`)
    /// applying bounded `--workers`, opt-in `--benchmark-observations`, and
    /// OS core pinning when configured (#4690).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if the binary cannot be located, affinity setup
    /// fails, the process fails to start, or it fails to emit a valid JSON
    /// [`ServeLine`].
    pub fn start_with_options(
        seed: u64,
        bin_override: Option<&Path>,
        options: &ProvingGroundLaunchOptions,
    ) -> Result<Self, MicroError> {
        let program = resolve_proving_ground_bin(bin_override)?;
        Self::start_loopback_mode(&program, seed, options)
    }

    /// Starts a fresh `goodfetch-proving-ground` process enforcing
    /// [`ExecutionClass`] fail-closed WAN shaping rules (`#4691`).
    ///
    /// - Under [`ExecutionClass::StrictExclusive`] with any non-local WAN
    ///   profile (`rtt-20`, `rtt-100`, `rtt-300`), missing `CAP_NET_ADMIN` /
    ///   `netns` / `veth` / `IFB` / `sch_netem` capability fails closed with
    ///   [`MicroError::Host`]`(`[`HostError::InvalidatedNetwork`]`)`.
    /// - When symmetric `veth`/`IFB` shaping is active, spawns the Proving
    ///   ground inside the ephemeral MTU-1500 peer network namespace bound to
    ///   its `veth` IP so both HTTP and the shared DNS fixture traverse the
    ///   shaped Ethernet link.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on fail-closed network invalidation, binary
    /// resolution failure, process startup failure, or invalid [`ServeLine`].
    pub fn start_for_execution_class(
        seed: u64,
        bin_override: Option<&Path>,
        execution_class: ExecutionClass,
        network_profile: NetworkLatencyProfile,
        shaper_mode: NetworkShaperMode,
        spec_override: Option<WanProfileSpec>,
        capabilities: &NetworkShapingCapabilities,
    ) -> Result<Self, MicroError> {
        let options = ProvingGroundLaunchOptions {
            network_profile,
            shaper_mode,
            ..ProvingGroundLaunchOptions::default()
        };
        Self::start_for_execution_class_with_options(
            seed,
            bin_override,
            execution_class,
            &options,
            spec_override,
            capabilities,
        )
    }

    /// Starts a fresh `goodfetch-proving-ground` process enforcing both
    /// [`ExecutionClass`] fail-closed WAN shaping rules (`#4691`) and
    /// [`ProvingGroundLaunchOptions`] (`--workers`, `--benchmark-observations`,
    /// OS core pinning, `#4690`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on fail-closed network invalidation, binary
    /// resolution failure, affinity setup failure, process startup failure, or
    /// invalid [`ServeLine`].
    pub fn start_for_execution_class_with_options(
        seed: u64,
        bin_override: Option<&Path>,
        execution_class: ExecutionClass,
        options: &ProvingGroundLaunchOptions,
        spec_override: Option<WanProfileSpec>,
        capabilities: &NetworkShapingCapabilities,
    ) -> Result<Self, MicroError> {
        let plan = validate_wan_shaping_capability(
            execution_class,
            options.network_profile,
            options.shaper_mode,
            spec_override,
            capabilities,
        )?;
        let program = resolve_proving_ground_bin(bin_override)?;

        match plan {
            ResolvedNetworkPlan::UnshapedLoopback => {
                let mut loopback_opts = options.clone();
                loopback_opts.network_profile = NetworkLatencyProfile::None;
                loopback_opts.shaper_mode = NetworkShaperMode::None;
                Self::start_loopback_mode(&program, seed, &loopback_opts)
            }
            ResolvedNetworkPlan::DevProxyNoSleepLoss { profile, .. } => {
                let mut proxy_opts = options.clone();
                proxy_opts.network_profile = profile;
                proxy_opts.shaper_mode = NetworkShaperMode::ProvingGroundUserSpace;
                Self::start_loopback_mode(&program, seed, &proxy_opts)
            }
            ResolvedNetworkPlan::SymmetricVethIfb { spec, privilege } => {
                Self::start_symmetric_veth_ifb(&program, seed, spec, privilege, options)
            }
        }
    }

    fn start_loopback_mode(
        program: &Path,
        seed: u64,
        options: &ProvingGroundLaunchOptions,
    ) -> Result<Self, MicroError> {
        let args = build_serve_command_args_with_options(seed, LOOPBACK_PORT_0, options);
        let (child, serve_line) =
            spawn_and_read_serve_line(program, &args, None, &options.pinned_cores)?;
        let shared_dns_server = serve_line.fixtures.dns.parse::<SocketAddr>().ok();
        Ok(Self {
            address: serve_line.address,
            serve_line: Some(serve_line),
            child: Some(child),
            workers: options.workers,
            benchmark_observations: options.benchmark_observations,
            pinned_cores: options.pinned_cores.clone(),
            network_link: Some(ActiveNetworkLink {
                profile: options.network_profile,
                shaper_mode: options.shaper_mode,
                mtu: None,
                wan_spec: None,
                topology: None,
                shared_dns_server,
                uses_proxy_sleep_loss: false,
            }),
            veth_shaper: None,
        })
    }

    fn start_symmetric_veth_ifb(
        program: &Path,
        seed: u64,
        spec: WanProfileSpec,
        privilege: crate::network::NetAdminPrivilege,
        options: &ProvingGroundLaunchOptions,
    ) -> Result<Self, MicroError> {
        let shaper = VethIfbShaper::create(spec, privilege)?;
        let bind_addr = shaper.topology().server_bind_addr();
        let host_ip = IpAddr::V4(shaper.topology().host_ip);
        let mut args = build_veth_serve_command_args_for_peer(seed, &bind_addr, host_ip);
        append_launch_option_args(&mut args, options);
        let (mut child, serve_line) =
            spawn_and_read_serve_line(program, &args, Some(&shaper), &options.pinned_cores)?;
        let expected_ip = IpAddr::V4(shaper.topology().peer_ip);
        if serve_line.address.ip() != expected_ip {
            shaper.terminate_netns_processes();
            terminate_child(&mut child);
            return Err(MicroError::Host(HostError::InvalidatedNetwork {
                reasons: vec![format!(
                    "proving-ground bound `{}` instead of shaped veth peer IP `{expected_ip}`",
                    serve_line.address
                )],
            }));
        }
        let shared_dns_server = match serve_line.fixtures.dns.parse::<SocketAddr>() {
            Ok(addr) => addr,
            Err(err) => {
                shaper.terminate_netns_processes();
                terminate_child(&mut child);
                return Err(MicroError::Host(HostError::InvalidatedNetwork {
                    reasons: vec![format!(
                        "proving-ground omitted or emitted invalid shared DNS address `{}`: {err}",
                        serve_line.fixtures.dns
                    )],
                }));
            }
        };
        let topology = shaper.topology().clone();
        Ok(Self {
            address: serve_line.address,
            serve_line: Some(serve_line),
            child: Some(child),
            workers: options.workers,
            benchmark_observations: options.benchmark_observations,
            pinned_cores: options.pinned_cores.clone(),
            network_link: Some(ActiveNetworkLink {
                profile: spec.profile,
                shaper_mode: NetworkShaperMode::KernelTcNetem,
                mtu: Some(ETHERNET_MTU),
                wan_spec: Some(spec),
                topology: Some(topology),
                shared_dns_server: Some(shared_dns_server),
                uses_proxy_sleep_loss: false,
            }),
            veth_shaper: Some(shaper),
        })
    }

    /// Returns the OS process ID of a harness-spawned Proving ground child, if any.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Returns the bounded Tokio worker count passed via `--workers`, if configured.
    #[must_use]
    pub const fn workers(&self) -> Option<NonZeroUsize> {
        self.workers
    }

    /// Returns whether `--benchmark-observations` was enabled on launch.
    #[must_use]
    pub const fn benchmark_observations(&self) -> bool {
        self.benchmark_observations
    }

    /// Returns the physical core indices configured for Proving ground pinning.
    #[must_use]
    pub fn pinned_cores(&self) -> &[u32] {
        &self.pinned_cores
    }

    /// Returns the bound server socket address (loopback or shaped `veth` peer IP).
    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    /// Returns the initial [`ServeLine`] emitted by a spawned Proving ground.
    #[must_use]
    pub const fn serve_line(&self) -> Option<&ServeLine> {
        self.serve_line.as_ref()
    }

    /// Returns the active [`ActiveNetworkLink`] metadata for this server, if started by the harness.
    #[must_use]
    pub const fn network_link(&self) -> Option<&ActiveNetworkLink> {
        self.network_link.as_ref()
    }

    /// Returns the shared Proving ground DNS fixture address (`ServeLine.fixtures.dns`), if known.
    #[must_use]
    pub fn dns_address(&self) -> Option<SocketAddr> {
        self.serve_line
            .as_ref()
            .and_then(|line| line.fixtures.dns.parse::<SocketAddr>().ok())
    }

    /// Returns a [`SharedFixtureDnsResolver`] wired to this Proving ground's shared DNS fixture.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::WorkerFailed`] if this handle has no reported DNS fixture address.
    pub fn shared_dns_resolver(&self) -> Result<SharedFixtureDnsResolver, MicroError> {
        let addr = self.dns_address().ok_or_else(|| MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: "proving-ground handle has no shared DNS fixture address".to_owned(),
        })?;
        Ok(SharedFixtureDnsResolver::new(addr))
    }

    /// Resolves a fixture hostname through this Proving ground's shared DNS fixture server.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if the DNS fixture is unavailable or resolution fails.
    pub fn resolve_fixture_host(&self, host: &str) -> Result<Vec<IpAddr>, MicroError> {
        self.shared_dns_resolver()?.resolve_ipv4(host)
    }

    /// Resolves a batch of fixture hostnames through this Proving ground's shared DNS fixture server.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if any host fails to resolve.
    pub fn resolve_fixture_hosts(
        &self,
        hosts: &[String],
    ) -> Result<BTreeMap<String, Vec<IpAddr>>, MicroError> {
        self.shared_dns_resolver()?.resolve_hosts(hosts)
    }

    /// Builds an HTTP URL pointing to `host` and `path` on this Proving ground's port.
    #[must_use]
    pub fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.address.port())
    }

    /// Performs an HTTP/1.1 `GET` request against this Proving ground with an
    /// explicit `Host` header (or the bound loopback address when `host` is `None`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on connection, HTTP protocol, or timeout failure.
    pub fn http_get(&self, host: Option<&str>, path: &str) -> Result<(u16, Vec<u8>), MicroError> {
        self.http_request(Method::GET, host, path, None, Vec::new())
    }

    /// Performs an HTTP/1.1 request with an optional body against this Proving ground.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on connection, HTTP protocol, or timeout failure.
    pub fn http_request(
        &self,
        method: Method,
        host: Option<&str>,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), MicroError> {
        let runtime = named(Threads {
            workers: NonZeroUsize::new(1),
            blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
        })
        .map_err(|err| MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: format!("failed to build HTTP client runtime: {err}"),
        })?;
        runtime.block_on(http_request_async(
            self.address,
            method,
            host,
            path,
            content_type,
            body,
        ))
    }

    /// Resets per-attempt Proving ground observations and mutable site state
    /// (`POST /observations/reset`) so attempt `t-1` can never leak into attempt `t`.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if the reset endpoint returns a non-2xx status or fails.
    pub fn reset_observations(&self) -> Result<(), MicroError> {
        let (status, body) = self.http_request(
            Method::POST,
            None,
            OBSERVATIONS_RESET_ROUTE,
            None,
            Vec::new(),
        )?;
        if status != 204 && status != 200 {
            let detail = String::from_utf8_lossy(&body);
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground".to_owned(),
                detail: format!(
                    "POST `{OBSERVATIONS_RESET_ROUTE}` returned HTTP {status}: {detail}"
                ),
            });
        }
        Ok(())
    }

    /// Fetches the current `GET /observations` JSON document from the Proving ground.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on HTTP or JSON decoding failure.
    pub fn observations(&self) -> Result<Value, MicroError> {
        self.get_json(ROUTES.observations)
    }

    /// Posts a JSON payload to a Proving ground control endpoint (such as `POST /oracle`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on serialization, HTTP, or response decoding failure.
    pub fn post_json<B: Serialize, R: DeserializeOwned>(
        &self,
        path: &str,
        payload: &B,
    ) -> Result<(u16, R), MicroError> {
        let bytes = serde_json::to_vec(payload).map_err(|source| MicroError::Json {
            context: format!("encoding JSON body for `{path}`"),
            source,
        })?;
        let (status, resp) =
            self.http_request(Method::POST, None, path, Some("application/json"), bytes)?;
        let decoded = serde_json::from_slice(&resp).map_err(|source| MicroError::Json {
            context: format!("decoding JSON response from `{path}` (HTTP {status})"),
            source,
        })?;
        Ok((status, decoded))
    }

    /// Posts a JSON payload to a Proving ground control endpoint asynchronously
    /// inside an existing Tokio runtime (for example `POST /oracle`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight HTTP request without corrupting
    /// local state; the Proving ground may already have recorded the submission.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] on serialization, HTTP, or response decoding failure.
    pub async fn post_json_async<B: Serialize, R: DeserializeOwned>(
        &self,
        path: &str,
        payload: &B,
    ) -> Result<(u16, R), MicroError> {
        let bytes = serde_json::to_vec(payload).map_err(|source| MicroError::Json {
            context: format!("encoding JSON body for `{path}`"),
            source,
        })?;
        let (status, resp) = http_request_async(
            self.address,
            Method::POST,
            None,
            path,
            Some("application/json"),
            bytes,
        )
        .await?;
        let decoded = serde_json::from_slice(&resp).map_err(|source| MicroError::Json {
            context: format!("decoding JSON response from `{path}` (HTTP {status})"),
            source,
        })?;
        Ok((status, decoded))
    }

    /// Fetches and deserializes a JSON control endpoint (such as `/corpus-answers/<n>`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] when the request fails, returns non-200, or fails JSON decoding.
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, MicroError> {
        let (status, body) = self.http_get(None, path)?;
        if status != 200 {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground".to_owned(),
                detail: format!("GET `{path}` returned HTTP {status}"),
            });
        }
        serde_json::from_slice(&body).map_err(|source| MicroError::Json {
            context: format!("decoding JSON from proving-ground `{path}`"),
            source,
        })
    }

    /// Fetches multiple `(host, path)` pages sequentially over a single async runtime.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] when any page fails to load or returns non-200.
    pub fn fetch_html_batch(
        &self,
        host: &str,
        paths: &[String],
    ) -> Result<Vec<String>, MicroError> {
        let runtime = named(Threads {
            workers: NonZeroUsize::new(1),
            blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
        })
        .map_err(|err| MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: format!("failed to build HTTP batch runtime: {err}"),
        })?;
        runtime.block_on(async {
            let mut pages = Vec::with_capacity(paths.len());
            for path in paths {
                let (status, body) = http_get_async(self.address, Some(host), path).await?;
                if status != 200 {
                    return Err(MicroError::WorkerFailed {
                        brick: "proving-ground".to_owned(),
                        detail: format!("GET `http://{host}{path}` returned HTTP {status}"),
                    });
                }
                let html = String::from_utf8(body).map_err(|err| MicroError::WorkerFailed {
                    brick: "proving-ground".to_owned(),
                    detail: format!("non-UTF-8 HTML from `http://{host}{path}`: {err}"),
                })?;
                pages.push(html);
            }
            Ok(pages)
        })
    }
}

impl Drop for ProvingGroundHandle {
    fn drop(&mut self) {
        if let Some(shaper) = self.veth_shaper.as_ref() {
            shaper.terminate_netns_processes();
        }
        if let Some(child) = self.child.as_mut() {
            terminate_child(child);
        }
        if let Some(shaper) = self.veth_shaper.as_mut() {
            shaper.teardown();
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "spawns the local proving-ground fixture server synchronously"
)]
fn spawn_and_read_serve_line(
    program: &Path,
    args: &[String],
    shaper: Option<&VethIfbShaper>,
    pinned_cores: &[u32],
) -> Result<(Child, ServeLine), MicroError> {
    let mut cmd = if let Some(active) = shaper {
        active.build_netns_command(program, args)
    } else {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    };
    #[cfg(target_os = "linux")]
    if !pinned_cores.is_empty() {
        crate::platform::linux::apply_linux_core_affinity_pre_exec(&mut cmd, pinned_cores)
            .map_err(|source| MicroError::Io {
                context: format!(
                    "configuring Linux CPU affinity {pinned_cores:?} for proving-ground"
                ),
                source,
            })?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pinned_cores;
    let mut child = cmd.spawn().map_err(|source| MicroError::Io {
        context: format!("spawning proving-ground `{}`", program.display()),
        source,
    })?;

    let Some(stdout) = child.stdout.take() else {
        if let Some(active) = shaper {
            active.terminate_netns_processes();
        }
        terminate_child(&mut child);
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: "proving-ground stdout pipe was unavailable".to_owned(),
        });
    };

    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    if let Err(source) = reader.read_line(&mut first_line) {
        if let Some(active) = shaper {
            active.terminate_netns_processes();
        }
        terminate_child(&mut child);
        return Err(MicroError::Io {
            context: "reading proving-ground serve line".to_owned(),
            source,
        });
    }
    if first_line.trim().is_empty() {
        let status = child.try_wait().ok().flatten();
        let stderr_note = child
            .stderr
            .take()
            .and_then(|mut s| {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut s, &mut buf).ok()?;
                let trimmed = buf.trim().to_owned();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .unwrap_or_default();
        if let Some(active) = shaper {
            active.terminate_netns_processes();
        }
        terminate_child(&mut child);
        let detail = if stderr_note.is_empty() {
            format!("proving-ground exited before printing serve line (status={status:?})")
        } else {
            format!(
                "proving-ground exited before printing serve line (status={status:?}): {stderr_note}"
            )
        };
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail,
        });
    }

    let serve_line: ServeLine = match serde_json::from_str(&first_line) {
        Ok(line) => line,
        Err(source) => {
            if let Some(active) = shaper {
                active.terminate_netns_processes();
            }
            terminate_child(&mut child);
            return Err(MicroError::Json {
                context: format!("parsing proving-ground serve line `{}`", first_line.trim()),
                source,
            });
        }
    };

    Ok((child, serve_line))
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

async fn http_get_async(
    address: SocketAddr,
    host: Option<&str>,
    path: &str,
) -> Result<(u16, Vec<u8>), MicroError> {
    http_request_async(address, Method::GET, host, path, None, Vec::new()).await
}

#[expect(
    clippy::disallowed_types,
    reason = "connects directly to the local proving-ground loopback HTTP fixture server (ADR 0060)"
)]
async fn http_request_async(
    address: SocketAddr,
    method: Method,
    host: Option<&str>,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), MicroError> {
    let stream = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(address))
        .await
        .map_err(|_| MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: format!("timed out connecting to proving-ground at {address}"),
        })?
        .map_err(|source| MicroError::Io {
            context: format!("connecting to proving-ground at {address}"),
            source,
        })?;

    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: format!("HTTP/1.1 handshake with proving-ground failed: {err}"),
        })?;

    let host_header = host.map_or_else(
        || address.to_string(),
        |h| format!("{h}:{}", address.port()),
    );
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(path)
        .header(http::header::HOST, host_header)
        .header(http::header::CONTENT_LENGTH, body.len())
        .header(http::header::CONNECTION, "close");
    if let Some(ct) = content_type {
        builder = builder.header(http::header::CONTENT_TYPE, ct);
    }
    let req =
        builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|err| MicroError::WorkerFailed {
                brick: "proving-ground".to_owned(),
                detail: format!("building {method} `{path}` request failed: {err}"),
            })?;

    let response_fut = async {
        let response = sender
            .send_request(req)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "proving-ground".to_owned(),
                detail: format!("sending {method} `{path}` failed: {err}"),
            })?;
        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "proving-ground".to_owned(),
                detail: format!("reading {method} `{path}` response body failed: {err}"),
            })?
            .to_bytes()
            .to_vec();
        Ok::<(u16, Vec<u8>), MicroError>((status, bytes))
    };

    let (result, _conn_res) = tokio::join!(response_fut, conn);
    result
}

/// Resolves the `goodfetch-proving-ground` executable path across Linux, macOS,
/// and Windows without assuming a POSIX shell.
///
/// # Errors
///
/// Returns [`MicroError`] if the executable cannot be found or built.
#[expect(
    clippy::disallowed_methods,
    reason = "probing and optionally building the local goodfetch-proving-ground binary synchronously"
)]
pub fn resolve_proving_ground_bin(bin_override: Option<&Path>) -> Result<PathBuf, MicroError> {
    if let Some(explicit) = bin_override {
        if explicit.is_file() {
            return Ok(explicit.to_path_buf());
        }
        return Err(MicroError::InvalidArgument(format!(
            "proving-ground binary `{}` does not exist",
            explicit.display()
        )));
    }

    let exe_name = format!("goodfetch-proving-ground{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        let direct = dir.join(&exe_name);
        if direct.is_file() {
            return Ok(direct);
        }
        // Integration tests live in `<target>/<profile>/deps/<test-bin>`.
        if dir.file_name().is_some_and(|n| n == "deps")
            && let Some(profile_dir) = dir.parent()
        {
            let sibling = profile_dir.join(&exe_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }

    if let Some(root) = find_workspace_root() {
        for profile in ["release", "debug"] {
            let candidate = root.join("target").join(profile).join(&exe_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    // Fall back to building the proving-ground binary in the active profile.
    let mut cmd = Command::new("cargo");
    cmd.args([
        "build",
        "-p",
        "goodfetch-proving-ground",
        "--bin",
        "goodfetch-proving-ground",
    ]);
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    let output = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: "building goodfetch-proving-ground binary".to_owned(),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().take(6).collect::<Vec<_>>().join(" | ");
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground".to_owned(),
            detail: format!("failed to build goodfetch-proving-ground: {detail}"),
        });
    }

    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        let profile_dir = if dir.file_name().is_some_and(|n| n == "deps") {
            dir.parent().unwrap_or(dir)
        } else {
            dir
        };
        let built = profile_dir.join(&exe_name);
        if built.is_file() {
            return Ok(built);
        }
    }

    if let Some(root) = find_workspace_root() {
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let built = root.join("target").join(profile).join(&exe_name);
        if built.is_file() {
            return Ok(built);
        }
    }

    Err(MicroError::WorkerFailed {
        brick: "proving-ground".to_owned(),
        detail: "goodfetch-proving-ground binary not found after build".to_owned(),
    })
}

fn find_workspace_root() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir.parent().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_args_with_options_propagates_bounded_workers_and_benchmark_observations() {
        let default_args = build_serve_command_args_with_options(
            42,
            "127.0.0.1:0",
            &ProvingGroundLaunchOptions::default(),
        );
        assert!(!default_args.iter().any(|a| a == "--workers"));
        assert!(!default_args.iter().any(|a| a == "--benchmark-observations"));

        let bench_args = build_serve_command_args_with_options(
            42,
            "127.0.0.1:0",
            &ProvingGroundLaunchOptions {
                network_profile: NetworkLatencyProfile::Rtt20,
                shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
                workers: NonZeroUsize::new(4),
                benchmark_observations: true,
                pinned_cores: vec![0, 2, 4, 6],
            },
        );
        let workers_pos = bench_args
            .iter()
            .position(|a| a == "--workers")
            .expect("--workers flag present");
        assert_eq!(
            bench_args.get(workers_pos + 1).map(String::as_str),
            Some("4")
        );
        assert!(bench_args.iter().any(|a| a == "--benchmark-observations"));
        assert!(!bench_args.iter().any(|a| a == "--allow-reset-peer"));
    }

    #[test]
    fn veth_serve_args_for_peer_authorizes_only_configured_host_ip() {
        let bare = build_veth_serve_command_args(4741, "10.201.1.2:0");
        assert!(!bare.iter().any(|a| a == "--allow-reset-peer"));

        let host_ip = IpAddr::V4(std::net::Ipv4Addr::new(10, 201, 1, 1));
        let with_peer = build_veth_serve_command_args_for_peer(4741, "10.201.1.2:0", host_ip);
        assert!(
            with_peer
                .windows(2)
                .any(|w| w == ["--address", "10.201.1.2:0"])
        );
        assert!(
            with_peer
                .windows(2)
                .any(|w| w == ["--network-profile", "none"])
        );
        assert!(
            with_peer
                .windows(2)
                .any(|w| w == ["--allow-reset-peer", "10.201.1.1"]),
            "expected --allow-reset-peer 10.201.1.1 in {with_peer:?}"
        );
        assert!(!with_peer.iter().any(|a| a == "--shaper"));
    }

    #[test]
    fn veth_rtt20_netem_reset_observations_succeeds_and_clears_state() {
        let caps = NetworkShapingCapabilities::probe();
        if !caps.is_ready() {
            return;
        }
        let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
        let pg = ProvingGroundHandle::start_for_execution_class(
            4741,
            None,
            ExecutionClass::StrictExclusive,
            NetworkLatencyProfile::Rtt20,
            NetworkShaperMode::KernelTcNetem,
            Some(spec),
            &caps,
        )
        .expect("start Proving ground over symmetric veth/IFB netem");

        let (status, _) = pg
            .http_get(Some("catalog.test"), "/catalog/1")
            .expect("HTTP GET over shaped veth/IFB link succeeds");
        assert_eq!(status, 200);
        let before = pg.observations().expect("read observations before reset");
        assert!(
            before["requests"]
                .as_array()
                .is_some_and(|reqs| !reqs.is_empty()),
            "expected recorded request before reset: {before}"
        );

        pg.reset_observations()
            .expect("POST /observations/reset succeeds over harness veth/IFB peer");

        let after = pg.observations().expect("read observations after reset");
        assert_eq!(
            after["requests"].as_array().map(Vec::len),
            Some(0),
            "observations must be cleared after reset: {after}"
        );
    }

    #[test]
    fn veth_rtt20_netem_benchmark_observations_reset_clears_counters() {
        let caps = NetworkShapingCapabilities::probe();
        if !caps.is_ready() {
            return;
        }
        let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
        let options = ProvingGroundLaunchOptions {
            network_profile: NetworkLatencyProfile::Rtt20,
            shaper_mode: NetworkShaperMode::KernelTcNetem,
            benchmark_observations: true,
            ..ProvingGroundLaunchOptions::default()
        };
        let pg = ProvingGroundHandle::start_for_execution_class_with_options(
            4741,
            None,
            ExecutionClass::StrictExclusive,
            &options,
            Some(spec),
            &caps,
        )
        .expect("start benchmark-observations Proving ground over veth/IFB netem");

        let (status, _) = pg
            .http_get(Some("catalog.test"), "/catalog/1")
            .expect("HTTP GET over shaped veth/IFB link succeeds");
        assert_eq!(status, 200);
        let before = pg.observations().expect("read benchmark observations");
        assert_eq!(before["mode"], "benchmark_counters", "{before}");
        assert_eq!(before["total_requests"], 1, "{before}");

        pg.reset_observations()
            .expect("POST /observations/reset succeeds in benchmark_counters mode over veth");

        let after = pg
            .observations()
            .expect("read benchmark observations after reset");
        assert_eq!(after["total_requests"], 0, "{after}");
    }

    #[test]
    fn veth_rtt20_netem_refuses_reset_from_unauthorized_non_loopback_peer() {
        let caps = NetworkShapingCapabilities::probe();
        if !caps.is_ready() {
            return;
        }
        let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
        let program = resolve_proving_ground_bin(None).expect("resolve proving-ground binary");

        for extra_peer in [
            None,
            Some(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1))),
        ] {
            let shaper =
                VethIfbShaper::create(spec, caps.privilege.clone()).expect("create veth/IFB");
            let bind_addr = shaper.topology().server_bind_addr();
            let args = match extra_peer {
                Some(peer) => build_veth_serve_command_args_for_peer(4741, &bind_addr, peer),
                None => build_veth_serve_command_args(4741, &bind_addr),
            };
            let (child, serve_line) =
                spawn_and_read_serve_line(&program, &args, Some(&shaper), &[])
                    .expect("spawn proving-ground inside veth netns");
            let pg = ProvingGroundHandle {
                address: serve_line.address,
                serve_line: Some(serve_line),
                child: Some(child),
                workers: None,
                benchmark_observations: false,
                pinned_cores: Vec::new(),
                network_link: None,
                veth_shaper: Some(shaper),
            };

            let (status, _) = pg
                .http_get(Some("catalog.test"), "/catalog/1")
                .expect("HTTP GET over veth succeeds");
            assert_eq!(status, 200);

            let err = pg
                .reset_observations()
                .expect_err("unauthorized veth peer must be refused with 403");
            let msg = err.to_string();
            assert!(
                msg.contains("HTTP 403") && msg.contains("observations_reset_refused"),
                "expected 403 observations_reset_refused (extra_peer={extra_peer:?}), got: {msg}"
            );

            let after = pg
                .observations()
                .expect("read observations after refused reset");
            assert!(
                after["requests"]
                    .as_array()
                    .is_some_and(|reqs| !reqs.is_empty()),
                "refused reset must preserve recorded observations: {after}"
            );
        }
    }
}
