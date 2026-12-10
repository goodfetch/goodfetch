//! Unit and live integration tests for symmetric `veth` (`MTU = 1500`) + `IFB`
//! `tc netem` WAN shaping, shared Proving ground DNS fixture resolution, and
//! `strict-exclusive` `InvalidatedNetwork` fail-closed enforcement (Spec #4661,
//! Ticket #4691).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_bench::compare::{
    CampaignTier, CompareRequest, run_competitive_campaign_with_backend,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::identity::{HostIdentity, HostSystemMetadata};
use goodfetch_bench::network::{
    ETHERNET_MTU, NetAdminPrivilege, NetworkShapingCapabilities, ResolvedNetworkPlan,
    WanProfileSpec, validate_wan_shaping_capability,
};
use goodfetch_bench::proving_ground::{
    ProvingGroundHandle, build_serve_command_args, build_veth_serve_command_args,
};
use goodfetch_bench::schema::MicroError;
use goodfetch_bench::session::format_utc_now;
use goodfetch_bench::types::{
    CommandSpec, CoreIsolationMode, ExecutionClass, HostCapabilities, HostError, HostFailureStatus,
    HostProbe, NetworkLatencyProfile, NetworkShaperMode, OptionalCapabilities,
    OptionalCapabilityState, PageCacheMode, ThermalState, TransparentHugePagesState, WorkloadRun,
};
use goodfetch_bench::validate::build_smoke_spec;
use goodfetch_bench::{HostBackend, IdentityContext};

struct UnprivilegedLinuxBackend;

impl HostBackend for UnprivilegedLinuxBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            os: "linux".to_owned(),
            core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
            can_evict_executable_page_cache: true,
            can_use_tc_netem: false,
            supports_uncached_data_reads: true,
            optional: OptionalCapabilities {
                perf_event_paranoid: OptionalCapabilityState::Available {
                    detail: "1".to_owned(),
                },
                cgroup_v2: OptionalCapabilityState::Available {
                    detail: "user.slice delegated".to_owned(),
                },
                tc_netem: OptionalCapabilityState::Unavailable {
                    reason: "CAP_NET_ADMIN and netns/ifb unavailable".to_owned(),
                },
                valgrind: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                samply: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
            },
        }
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        Ok(HostProbe {
            cpu_idle_percent: Some(98.0),
            cpu_psi_some_avg10: Some(0.0),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(85.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.0),
            disk_busy_percent: Some(0.1),
            thermal_state: ThermalState::Nominal,
            reserved_cores_idle_percent: Some(98.0),
            thp_state: TransparentHugePagesState::Madvise,
            active_conflicting_processes: Vec::new(),
        })
    }

    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
        Ok(HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Test Node".to_owned(),
                os: "Linux".to_owned(),
                kernel: "7.0.0".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC".to_owned(),
                cpu_stepping: Some("1".to_owned()),
                cpu_microcode: Some("0x1".to_owned()),
                logical_cpus: 8,
                physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                smt_enabled: Some(false),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("test-node".to_owned()),
                captured_at: Some(format_utc_now()),
                transient_notes: BTreeMap::new(),
            },
            self.capabilities(),
            TransparentHugePagesState::Madvise,
            ctx.to_build_params(),
        ))
    }

    fn prepare_page_cache(
        &self,
        _executable: &Path,
        _mode: PageCacheMode,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn run_workload(&self, _spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        Err(HostError::ExecutionFailed {
            detail: "unused in fail-closed network capability test".to_owned(),
        })
    }
}

#[test]
fn strict_exclusive_wan_compare_fails_closed_with_invalidated_network_without_degrading() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("compare-wan.lock");
    let backend = UnprivilegedLinuxBackend;

    for profile in [
        NetworkLatencyProfile::Rtt20,
        NetworkLatencyProfile::Rtt100,
        NetworkLatencyProfile::Rtt300,
    ] {
        // Even with `netem = false`, strict-exclusive + non-local WAN MUST NOT
        // silently degrade to loopback or proxy sleep timers; it must fail closed
        // with HostError::InvalidatedNetwork.
        let req = CompareRequest {
            campaign: "wan-fail-closed".to_owned(),
            tier: CampaignTier::Core,
            competitors: vec!["foxhound".to_owned()],
            scenarios: vec!["raw".to_owned()],
            blocks: 1,
            pages: 1,
            concurrency: 1,
            lifecycle: LifecycleKind::Cold,
            include_base_default: false,
            allow_dev_slot: false,
            allow_invalidated_artifact: false,
            network_profile: profile,
            netem: false,
            seed: 4691,
            trial_timeout: Duration::from_secs(10),
            redo_ledger: None,
            redo_reason: None,
            collie_ablation: None,
            registry_dir: None,
            workspace_root: None,
            proving_ground_bin: None,
            lock_path: Some(lock_path.clone()),
            ndjson_out: None,
            json_out: None,
            reproduction_command: format!(
                "goodfetch-bench compare --network-profile {}",
                profile.proving_ground_arg()
            ),
        };
        let err = run_competitive_campaign_with_backend(&req, &backend)
            .expect_err("strict-exclusive WAN without shaping capability must fail closed");
        match &err {
            MicroError::Host(host_err) => {
                assert_eq!(
                    host_err.failure_status(),
                    Some(HostFailureStatus::InvalidatedNetwork),
                    "expected InvalidatedNetwork for {}, got: {err}",
                    profile.proving_ground_arg()
                );
            }
            other => panic!(
                "expected MicroError::Host(InvalidatedNetwork) for {}, got: {other:?}",
                profile.proving_ground_arg()
            ),
        }
        assert!(
            err.to_string()
                .contains(HostFailureStatus::InvalidatedNetwork.code()),
            "error text must carry invalidated_network status: {err}"
        );
    }
}

#[test]
fn proxy_args_never_simulate_sleep_loss_and_veth_args_disable_loopback_shaping() {
    let proxy_args = build_serve_command_args(
        4691,
        "127.0.0.1:0",
        NetworkLatencyProfile::Rtt100,
        NetworkShaperMode::ProvingGroundUserSpace,
    );
    assert!(proxy_args.windows(2).any(|w| w == ["--shaper", "proxy"]));
    assert!(
        proxy_args.windows(2).any(|w| w == ["--loss", "0"]),
        "proxy link shaping must pin --loss 0 (no async-sleep packet-loss simulation): {proxy_args:?}"
    );

    let veth_args = build_veth_serve_command_args(4691, "10.201.1.2:0");
    assert!(
        veth_args
            .windows(2)
            .any(|w| w == ["--address", "10.201.1.2:0"])
    );
    assert!(
        veth_args
            .windows(2)
            .any(|w| w == ["--network-profile", "none"]),
        "veth/IFB server runs with --network-profile none so kernel veth/IFB owns shaping: {veth_args:?}"
    );
    assert!(!veth_args.iter().any(|a| a == "--shaper"));

    let missing_caps = NetworkShapingCapabilities {
        os: "linux".to_owned(),
        has_ip_command: true,
        has_tc_command: true,
        privilege: NetAdminPrivilege::Unavailable {
            reason: "no CAP_NET_ADMIN".to_owned(),
        },
        has_veth_support: true,
        has_ifb_support: true,
        has_netem_support: true,
        has_netns_support: false,
    };
    let loss_spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt100)
        .expect("rtt-100")
        .with_loss_bps(50)
        .expect("0.5% loss");
    let err = validate_wan_shaping_capability(
        ExecutionClass::DevIsolated,
        NetworkLatencyProfile::Rtt100,
        NetworkShaperMode::ProvingGroundUserSpace,
        Some(loss_spec),
        &missing_caps,
    )
    .expect_err("proxy shaper must reject sleep-timer packet loss");
    assert_eq!(
        err.failure_status(),
        Some(HostFailureStatus::InvalidatedNetwork)
    );

    let ready = NetworkShapingCapabilities::ready_linux(NetAdminPrivilege::SudoNonInteractive);
    let plan = validate_wan_shaping_capability(
        ExecutionClass::StrictExclusive,
        NetworkLatencyProfile::Rtt100,
        NetworkShaperMode::KernelTcNetem,
        Some(loss_spec),
        &ready,
    )
    .expect("strict-exclusive WAN with ready caps selects SymmetricVethIfb");
    assert!(matches!(plan, ResolvedNetworkPlan::SymmetricVethIfb { .. }));
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end live Linux kernel test verifies MTU 1500, symmetric egress/IFB netem, shared DNS resolution, HTTP RTT, and clean Drop teardown on one ephemeral veth pair"
)]
fn live_veth_mtu_1500_ifb_netem_shaping_shared_dns_and_clean_drop_teardown() {
    use std::process::Command;

    let caps = NetworkShapingCapabilities::probe();
    if !caps.is_ready() {
        crate::skip_or_fail_missing_tool(
            "live veth/IFB tc netem integration test",
            &caps.missing_reasons().join("; "),
        );
        return;
    }

    let run_priv = |program: &str, args: &[&str]| -> String {
        let mut cmd = match &caps.privilege {
            NetAdminPrivilege::SudoNonInteractive => {
                let mut c = Command::new("/usr/bin/sudo");
                c.arg("-n").arg(program);
                c
            }
            NetAdminPrivilege::DirectCapNetAdmin | NetAdminPrivilege::Unavailable { .. } => {
                Command::new(program)
            }
        };
        let out = cmd
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("running `{program} {}`: {e}", args.join(" ")));
        assert!(
            out.status.success(),
            "`{program} {}` failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Start Proving ground over symmetric veth (MTU 1500) + IFB tc netem with rtt-20
    // (10ms one-way delay, 2ms jitter, 0.1% loss applied identically on egress & ingress).
    let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
    let pg = ProvingGroundHandle::start_for_execution_class(
        4691,
        None,
        ExecutionClass::StrictExclusive,
        NetworkLatencyProfile::Rtt20,
        NetworkShaperMode::KernelTcNetem,
        Some(spec),
        &caps,
    )
    .expect("start Proving ground on symmetric veth MTU 1500 + IFB netem");

    let link = pg
        .network_link()
        .expect("Proving ground handle records active network link")
        .clone();
    assert_eq!(link.profile, NetworkLatencyProfile::Rtt20);
    assert_eq!(link.shaper_mode, NetworkShaperMode::KernelTcNetem);
    assert_eq!(link.mtu, Some(ETHERNET_MTU));
    assert!(!link.uses_proxy_sleep_loss);
    let topo = link.topology.expect("symmetric veth/IFB topology recorded");
    assert_eq!(pg.address().ip(), IpAddr::V4(topo.peer_ip));

    // 1. Verify live kernel MTU == 1500 on host veth, peer veth (inside netns), and IFB.
    let host_mtu = std::fs::read_to_string(format!("/sys/class/net/{}/mtu", topo.host_veth))
        .expect("read host veth mtu");
    assert_eq!(host_mtu.trim(), "1500");
    let ifb_mtu = std::fs::read_to_string(format!("/sys/class/net/{}/mtu", topo.ifb_device))
        .expect("read ifb mtu");
    assert_eq!(ifb_mtu.trim(), "1500");
    let peer_link_info = run_priv(
        "/usr/sbin/ip",
        &["-n", &topo.netns, "link", "show", "dev", &topo.peer_veth],
    );
    assert!(
        peer_link_info.contains("mtu 1500"),
        "peer veth must have mtu 1500: {peer_link_info}"
    );

    // 2. Verify symmetric tc netem (delay, jitter, loss) on BOTH egress veth and ingress IFB.
    let egress_qdisc = run_priv("/usr/sbin/tc", &["qdisc", "show", "dev", &topo.host_veth]);
    assert!(
        egress_qdisc.contains("netem")
            && egress_qdisc.contains("delay 10ms")
            && egress_qdisc.contains("2ms")
            && egress_qdisc.contains("loss 0.1%"),
        "expected symmetric egress netem (10ms, 2ms jitter, 0.1% loss) on {}, got: {egress_qdisc}",
        topo.host_veth
    );
    assert!(
        egress_qdisc.contains("ingress"),
        "expected ingress qdisc on {}, got: {egress_qdisc}",
        topo.host_veth
    );

    let ingress_filter = run_priv(
        "/usr/sbin/tc",
        &["filter", "show", "dev", &topo.host_veth, "ingress"],
    );
    assert!(
        ingress_filter.contains("mirred") && ingress_filter.contains(&topo.ifb_device),
        "expected mirred ingress redirect to {}, got: {ingress_filter}",
        topo.ifb_device
    );

    let ifb_qdisc = run_priv("/usr/sbin/tc", &["qdisc", "show", "dev", &topo.ifb_device]);
    assert!(
        ifb_qdisc.contains("netem")
            && ifb_qdisc.contains("delay 10ms")
            && ifb_qdisc.contains("2ms")
            && ifb_qdisc.contains("loss 0.1%"),
        "expected symmetric ingress netem (10ms, 2ms jitter, 0.1% loss) on {}, got: {ifb_qdisc}",
        topo.ifb_device
    );

    // 3. Verify shared Proving ground DNS fixture resolver resolves fixture hosts to the veth peer IP.
    let dns_addr = pg
        .dns_address()
        .expect("Proving ground reports shared DNS fixture address");
    assert_eq!(dns_addr.ip(), IpAddr::V4(topo.peer_ip));
    let resolved = pg
        .resolve_fixture_hosts(&[
            "realistic.localhost".to_owned(),
            "polite-1.localhost".to_owned(),
            "article.localhost".to_owned(),
        ])
        .expect("shared DNS fixture resolves Proving ground hosts over shaped veth/IFB");
    for host in [
        "realistic.localhost",
        "polite-1.localhost",
        "article.localhost",
    ] {
        assert_eq!(
            resolved.get(host).map(Vec::as_slice),
            Some(&[IpAddr::V4(topo.peer_ip)][..]),
            "host `{host}` must resolve via shared DNS fixture to veth peer IP {}",
            topo.peer_ip
        );
    }

    // 4. Verify AdapterTrialSpec smoke wiring exposes shared DNS server and MTU 1500.
    let smoke_spec = build_smoke_spec(
        "raw",
        &pg,
        5,
        CompileAxis::Base,
        GuaranteeAxis::Matched,
        Duration::from_secs(15),
    );
    assert_eq!(
        smoke_spec
            .extra
            .get("dns_server")
            .and_then(serde_json::Value::as_str),
        Some(dns_addr.to_string().as_str())
    );
    assert_eq!(
        smoke_spec
            .extra
            .get("network_profile")
            .and_then(serde_json::Value::as_str),
        Some("rtt-20")
    );
    assert_eq!(
        smoke_spec
            .extra
            .get("mtu")
            .and_then(serde_json::Value::as_u64),
        Some(u64::from(ETHERNET_MTU))
    );

    // 5. Verify real HTTP request traverses the shaped veth/IFB link with observable WAN RTT.
    let started = Instant::now();
    let (status, body) = pg
        .http_get(Some("realistic.localhost"), "/sites/5/1")
        .expect("HTTP GET across shaped veth/IFB link succeeds");
    let elapsed = started.elapsed();
    assert_eq!(status, 200);
    assert_ne!(body.len(), 0);
    assert!(
        elapsed >= Duration::from_millis(15),
        "expected >= 15ms RTT across rtt-20 symmetric veth/IFB link, observed {elapsed:?}"
    );

    // 6. Drop handle and assert 100% clean teardown of IFB, veth, and netns.
    let host_veth = topo.host_veth;
    let ifb_device = topo.ifb_device;
    let netns = topo.netns;
    drop(pg);

    assert!(
        !Path::new(&format!("/sys/class/net/{host_veth}")).exists(),
        "host veth `{host_veth}` must be removed on Drop"
    );
    assert!(
        !Path::new(&format!("/sys/class/net/{ifb_device}")).exists(),
        "IFB device `{ifb_device}` must be removed on Drop"
    );
    let netns_list = run_priv("/usr/sbin/ip", &["netns", "list"]);
    assert!(
        !netns_list
            .lines()
            .any(|line| line.split_whitespace().next() == Some(netns.as_str())),
        "ephemeral netns `{netns}` must be removed on Drop: {netns_list}"
    );
}
