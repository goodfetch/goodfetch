//! End-to-end CLI tests for `http-fetch` and `parse-extract` Layer 1 brick
//! families (#4164), parameterized with `rstest` named cases.
//!
//! Also hosts the live Linux `sudo -n` symmetric `veth` + `IFB` `tc netem`
//! integration tests (#4691, #4741) because `.config/nextest.toml` routes
//! `http_parse::` into `[profile.heavy]`, keeping privileged kernel-netns
//! execution out of `hermetic` and `t2`.

#[cfg(target_os = "linux")]
mod proving_ground_veth;

use goodfetch_bench::schema::{CallgrindAggregation, TrialMode};
use goodfetch_bench::types::ExecutionClass;
use rstest::rstest;

use crate::{run_and_parse, run_wall_and_parse};

#[rstest]
#[case::h1_reuse("http-fetch/h1-reuse", 8)]
#[case::h2_loopback("http-fetch/h2-loopback", 8)]
#[case::tls_h2_loopback("http-fetch/tls-h2-loopback", 8)]
#[case::pool_scaling_non_multiple("http-fetch/pool-scaling", 10)]
#[case::decode_plain("http-fetch/decode-plain", 8)]
#[case::decode_gzip("http-fetch/decode-gzip", 8)]
#[case::decode_br("http-fetch/decode-br", 8)]
#[case::decode_zstd("http-fetch/decode-zstd", 8)]
#[case::decode_odd_charsets("http-fetch/decode-odd-charsets", 8)]
fn http_fetch_brick_runs_in_counted_mode(#[case] target: &str, #[case] scale: u64) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_eq!(counted.trials[0].units_completed, scale);

    if target == "http-fetch/tls-h2-loopback" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("alpn")
                .and_then(serde_json::Value::as_str),
            Some("h2")
        );
    }
    if target == "http-fetch/decode-zstd" {
        let compressed = counted.trials[0]
            .extra
            .get("compressed_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(u64::MAX);
        let raw = counted.trials[0]
            .extra
            .get("raw_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        assert!(compressed < raw, "real zstd must compress below raw bytes");
    }
    if target == "http-fetch/decode-odd-charsets" {
        assert!(
            counted.trials[0]
                .extra
                .get("bom_overrides_verified")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                > 0
        );
    }
}

#[test]
fn http_fetch_runs_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "http-fetch/tls-h2-loopback",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "16",
    ]) else {
        return;
    };
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(!wall.publishable);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[rstest]
#[case::lol_html_stream("parse-extract/lol-html-stream", 4, 4)]
#[case::dom_query_tree("parse-extract/dom-query-tree", 4, 4)]
#[case::adblock_cleanup("parse-extract/adblock-cleanup", 4, 4)]
#[case::adblock_host_cache("parse-extract/adblock-host-cache", 4, 8)]
#[case::dom_smoothie("parse-extract/dom-smoothie", 4, 4)]
#[case::rs_trafilatura("parse-extract/rs-trafilatura", 4, 4)]
#[case::serialize_html_md("parse-extract/serialize-html-md", 4, 4)]
fn parse_extract_brick_runs_in_counted_mode(
    #[case] target: &str,
    #[case] scale: u64,
    #[case] expected_units: u64,
) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].units_completed, expected_units);

    if target == "parse-extract/adblock-cleanup" {
        let work = &counted.trials[0]
            .counted
            .as_ref()
            .expect("counted")
            .counted_work;
        assert!(
            work.value()
                .and_then(|m| m.get("F1.rule_list_builds"))
                .copied()
                .unwrap_or(0)
                > 0,
            "real FilterLists cleanup must record F1.rule_list_builds: {work:?}"
        );
    }
    if target == "parse-extract/adblock-host-cache" {
        let hit = counted.trials[0]
            .extra
            .get("hit_rule_list_builds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let miss = counted.trials[0]
            .extra
            .get("miss_rule_list_builds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        assert!(
            miss > hit,
            "uncached host_cache=0 must build more rule lists ({miss}) than bounded cache ({hit})"
        );
    }
}

#[test]
fn parse_extract_runs_wall_and_adblock_median_of_3_when_valgrind_available() {
    if let Some(wall) = run_wall_and_parse(&[
        "micro",
        "parse-extract/dom-smoothie",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "4",
    ]) {
        assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
        assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
    }

    let adblock_counted = run_and_parse(&[
        "micro",
        "parse-extract/adblock-cleanup",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--scale",
        "2",
    ]);
    let metrics = adblock_counted.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    if let Some(cg) = metrics.callgrind.as_ref() {
        assert_eq!(cg.aggregation, CallgrindAggregation::MedianOf3);
        assert_eq!(cg.runs, 3);
        assert_eq!(cg.raw_ir_samples.len(), 3);
        assert!(cg.ir > 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn live_veth_mtu_1500_ifb_netem_shaping_shared_dns_and_clean_drop_teardown() {
    use std::net::IpAddr;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis};
    use goodfetch_bench::network::{
        ETHERNET_MTU, NetAdminPrivilege, NetworkShapingCapabilities, WanProfileSpec,
    };
    use goodfetch_bench::proving_ground::ProvingGroundHandle;
    use goodfetch_bench::types::{NetworkLatencyProfile, NetworkShaperMode};
    use goodfetch_bench::validate::build_smoke_spec;

    let caps = NetworkShapingCapabilities::probe();
    if !caps.is_ready() {
        crate::skip_or_fail_missing_tool(
            "live veth/IFB tc netem integration test",
            &caps.missing_reasons().join("; "),
        );
        return;
    }

    let resolve_tool = |program: &str| -> String {
        for prefix in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
            let candidate = format!("{prefix}/{program}");
            if Path::new(&candidate).is_file() {
                return candidate;
            }
        }
        program.to_owned()
    };

    let run_priv_output = |program: &str, args: &[&str]| -> std::process::Output {
        let resolved_program = resolve_tool(program);
        let mut cmd = match &caps.privilege {
            NetAdminPrivilege::SudoNonInteractive => {
                let mut c = Command::new(resolve_tool("sudo"));
                c.arg("-n").arg(&resolved_program);
                c
            }
            NetAdminPrivilege::DirectCapNetAdmin | NetAdminPrivilege::Unavailable { .. } => {
                Command::new(&resolved_program)
            }
        };
        cmd.args(args)
            .output()
            .unwrap_or_else(|e| panic!("running `{program} {}`: {e}", args.join(" ")))
    };

    let run_priv = |program: &str, args: &[&str]| -> String {
        let out = run_priv_output(program, args);
        assert!(
            out.status.success(),
            "`{program} {}` failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let parse_mtu = |link_info: &str| -> Option<u16> {
        let mut tokens = link_info.split_whitespace();
        while let Some(tok) = tokens.next() {
            if tok == "mtu" {
                return tokens.next()?.parse().ok();
            }
        }
        None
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
    //    Query netlink (`ip -o link show dev <dev>`) rather than `/sys/class/net/<dev>/mtu`,
    //    which still reflects the root netns sysfs inside `nsenter --net=...` / `unshare --net`.
    let host_link_info = run_priv("ip", &["-o", "link", "show", "dev", &topo.host_veth]);
    assert_eq!(
        parse_mtu(&host_link_info),
        Some(ETHERNET_MTU),
        "host veth must have mtu 1500: {host_link_info}"
    );
    let ifb_link_info = run_priv("ip", &["-o", "link", "show", "dev", &topo.ifb_device]);
    assert_eq!(
        parse_mtu(&ifb_link_info),
        Some(ETHERNET_MTU),
        "IFB device must have mtu 1500: {ifb_link_info}"
    );
    let peer_link_info = run_priv(
        "ip",
        &["-n", &topo.netns, "link", "show", "dev", &topo.peer_veth],
    );
    assert_eq!(
        parse_mtu(&peer_link_info),
        Some(ETHERNET_MTU),
        "peer veth must have mtu 1500: {peer_link_info}"
    );

    // 2. Verify symmetric tc netem (delay, jitter, loss) on BOTH egress veth and ingress IFB.
    let egress_qdisc = run_priv("tc", &["qdisc", "show", "dev", &topo.host_veth]);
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

    let ingress_filter = run_priv("tc", &["filter", "show", "dev", &topo.host_veth, "ingress"]);
    assert!(
        ingress_filter.contains("mirred") && ingress_filter.contains(&topo.ifb_device),
        "expected mirred ingress redirect to {}, got: {ingress_filter}",
        topo.ifb_device
    );

    let ifb_qdisc = run_priv("tc", &["qdisc", "show", "dev", &topo.ifb_device]);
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

    // 5. Verify real HTTP request traverses the shaped veth/IFB link cleanly
    //    (kernel qdisc/MTU/IFB state above proves shaping without wall-clock assertions, ADR 0064).
    let (status, body) = pg
        .http_get(Some("realistic.localhost"), "/sites/5/1")
        .expect("HTTP GET across shaped veth/IFB link succeeds");
    assert_eq!(status, 200);
    assert_ne!(body.len(), 0);

    // 6. Drop handle and assert 100% clean teardown of IFB, veth, and netns.
    let host_veth = topo.host_veth;
    let ifb_device = topo.ifb_device;
    let netns = topo.netns;
    drop(pg);

    let host_after = run_priv_output("ip", &["-o", "link", "show", "dev", &host_veth]);
    assert!(
        !host_after.status.success(),
        "host veth `{host_veth}` must be removed on Drop, still present: {}",
        String::from_utf8_lossy(&host_after.stdout)
    );
    let ifb_after = run_priv_output("ip", &["-o", "link", "show", "dev", &ifb_device]);
    assert!(
        !ifb_after.status.success(),
        "IFB device `{ifb_device}` must be removed on Drop, still present: {}",
        String::from_utf8_lossy(&ifb_after.stdout)
    );
    let netns_list = run_priv("ip", &["netns", "list"]);
    assert!(
        !netns_list
            .lines()
            .any(|line| line.split_whitespace().next() == Some(netns.as_str())),
        "ephemeral netns `{netns}` must be removed on Drop: {netns_list}"
    );
}
