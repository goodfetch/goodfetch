use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use goodfetch_protocol::plugin::{NetworkLevel, PluginResourceLimit};
use rstest::rstest;

use super::broker::{
    AllowedDestination, BrokerProtocolError, FilterAction, compile_rules, format_filter_tag,
    is_link_local_or_metadata, needs_loopback_exemption, parse_filter_tag, pipe_sddl_for_user_sid,
};
use super::probe::{
    Fault, HOST_BLOCKED_SIGNAL, HostSignal, Report, classify_host_signal, finalize_inbound_probe,
    format_ready_line, is_inbound_connect_blocked, parse_ready_line,
};
use super::{
    ConfineError, FilterBrokerGrant, JOB_MSG_ACTIVE_PROCESS_LIMIT, JOB_MSG_ACTIVE_PROCESS_ZERO,
    JOB_MSG_END_OF_JOB_TIME, JOB_MSG_END_OF_PROCESS_TIME, JOB_MSG_JOB_MEMORY_LIMIT,
    JOB_MSG_PROCESS_MEMORY_LIMIT, JobNotificationAction, WindowsEnvBaseline, WindowsProbeTable,
    build_windows_env_block, check_network_level, check_probes, classify_job_notification,
    committed_probes, cpu_time_to_100ns, drain_job_limit_notification, format_lp_desktop,
    handle_job_notification, rules,
};
use crate::deny_list::{self, Host};
use crate::probes::{Errno, Mismatch, Outcome};

/// Every Windows confinement rule, signal/process-isolation rule, Windows
/// deny-list entry and policy file rule at `none`, `proxy_tcp` and `direct`
/// has a probe in `probes/windows/<level>.toml`, and no probe lacks a rule
/// (ADR 0067, issues 873 and 879).
/// Covers: story:7-105, story:7-24
#[rstest]
#[case::none(NetworkLevel::None)]
#[case::proxy_tcp(NetworkLevel::ProxyTcp)]
#[case::direct(NetworkLevel::Direct)]
fn every_windows_rule_and_deny_entry_has_its_probe_and_no_probe_lacks_a_rule(
    #[case] level: NetworkLevel,
) {
    let table = WindowsProbeTable::read(committed_probes(level).unwrap()).unwrap();
    let denied: Vec<_> = deny_list::on(Host::Windows).collect();
    let level_rules = rules(level).unwrap();
    let mismatches = check_probes(&table, &level_rules, &denied);

    assert_eq!(
        mismatches
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        Vec::<String>::new(),
        "mismatches for {level:?}"
    );
}

/// Covers: story:7-105
#[test]
fn windows_probe_check_catches_missing_rule_missing_deny_entry_and_missing_positive_control() {
    let denied: Vec<_> = deny_list::on(Host::Windows).collect();
    let level_rules = rules(NetworkLevel::None).unwrap();

    let mut missing_op =
        WindowsProbeTable::read(committed_probes(NetworkLevel::None).unwrap()).unwrap();
    missing_op.operation.retain(|c| c.rule != "desktop.default");
    assert_eq!(
        check_probes(&missing_op, &level_rules, &denied),
        vec![Mismatch::RuleWithoutProbe("desktop.default".to_owned())]
    );

    let mut missing_deny =
        WindowsProbeTable::read(committed_probes(NetworkLevel::None).unwrap()).unwrap();
    missing_deny
        .path
        .retain(|c| c.rule != "deny.credentials_roaming");
    assert_eq!(
        check_probes(&missing_deny, &level_rules, &denied),
        vec![Mismatch::RuleWithoutProbe(
            "deny.credentials_roaming".to_owned()
        )]
    );

    let mut bad_control =
        WindowsProbeTable::read(committed_probes(NetworkLevel::None).unwrap()).unwrap();
    bad_control
        .operation
        .iter_mut()
        .find(|c| c.rule == "network.outbound_ip")
        .unwrap()
        .unconfined = Outcome::Errno(Errno::Eacces);
    assert_eq!(
        check_probes(&bad_control, &level_rules, &denied),
        vec![Mismatch::NoPositiveControl {
            rule: "network.outbound_ip".to_owned()
        }]
    );
}

/// `proxy_tcp` and `direct` on Windows require a [`FilterBrokerGrant`] and are
/// refused with `ConfineError::Unavailable` without one, while `none` requires
/// no broker; both levels expose declarative rules and committed probe tables
/// (ADR 0033, issues 873 and 879).
/// Covers: story:7-105, story:7-24
#[test]
fn windows_proxy_tcp_and_direct_require_filter_broker_grant() {
    assert!(check_network_level(NetworkLevel::None, None).is_ok());
    for level in [NetworkLevel::ProxyTcp, NetworkLevel::Direct] {
        let err = check_network_level(level, None).unwrap_err();
        assert!(
            matches!(err, ConfineError::Unavailable(ref msg) if msg.contains("filter broker")),
            "{level:?}: {err}"
        );
        let grant = FilterBrokerGrant {
            app_container_name: "goodfetch.plugin.broker.1".to_owned(),
            proxy_port: (level == NetworkLevel::ProxyTcp).then_some(49152),
            allowed_destinations: Vec::new(),
            pipe_name: None,
            attestation: None,
        };
        assert!(check_network_level(level, Some(&grant)).is_ok());
        assert!(rules(level).is_some());
        assert!(committed_probes(level).is_some());
    }
}

/// Compiled WFP filter rules always place refusing (`Block`) filters strictly
/// before permitting (`Permit`) filters, refuse link-local/cloud-metadata
/// destinations even when configured, and produce a protected SDDL granting
/// only SYSTEM, Administrators and the installing user (ADRs 0033 and 0067,
/// issue 879).
/// Covers: story:7-24, story:7-112
#[test]
fn wfp_rule_compiler_orders_blocks_first_and_forbids_metadata() {
    let proxy_rules = compile_rules(
        "goodfetch.plugin.1",
        "inst-1",
        NetworkLevel::ProxyTcp,
        Some(43123),
        &[],
    )
    .unwrap();
    let first_permit = proxy_rules
        .iter()
        .position(|rule| rule.action == FilterAction::Permit)
        .unwrap();
    assert!(
        proxy_rules[..first_permit]
            .iter()
            .all(|rule| rule.action == FilterAction::Block),
        "all refusing filters must precede permitting filters"
    );
    assert!(
        proxy_rules[first_permit..]
            .iter()
            .all(|rule| rule.action == FilterAction::Permit)
    );
    assert!(needs_loopback_exemption(NetworkLevel::ProxyTcp, &[]));

    let configured = vec![AllowedDestination {
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: Some(5432),
    }];
    let direct_rules = compile_rules(
        "goodfetch.plugin.2",
        "inst-2",
        NetworkLevel::Direct,
        None,
        &configured,
    )
    .unwrap();
    let first_direct_permit = direct_rules
        .iter()
        .position(|rule| rule.action == FilterAction::Permit)
        .unwrap();
    assert!(
        direct_rules[..first_direct_permit]
            .iter()
            .all(|rule| rule.action == FilterAction::Block)
    );
    assert!(needs_loopback_exemption(NetworkLevel::Direct, &configured));
    assert!(!needs_loopback_exemption(NetworkLevel::Direct, &[]));

    // Link-local and cloud-metadata addresses are always refused.
    for forbidden in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)),
        IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xa9fe, 0xa9fe)),
        IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x6464, 0x64c8)),
    ] {
        assert!(is_link_local_or_metadata(forbidden));
        let err = compile_rules(
            "goodfetch.plugin.3",
            "inst-3",
            NetworkLevel::Direct,
            None,
            &[AllowedDestination {
                ip: forbidden,
                port: Some(80),
            }],
        )
        .unwrap_err();
        assert_eq!(
            err,
            BrokerProtocolError::LinkLocalOrMetadataForbidden(forbidden)
        );
    }

    // Filter metadata tag round-trips cleanly.
    let tag = format_filter_tag("goodfetch.plugin.1", "inst-1", "block.outbound_v4");
    assert_eq!(
        parse_filter_tag(&tag),
        Some(("goodfetch.plugin.1", "inst-1", "block.outbound_v4"))
    );
    assert_eq!(parse_filter_tag("other-provider:foo"), None);

    // Named-pipe SDDL restricts access to SYSTEM, Administrators and installing user SID.
    let sddl = pipe_sddl_for_user_sid("S-1-5-21-100-200-300-1001").unwrap();
    assert_eq!(
        sddl,
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;S-1-5-21-100-200-300-1001)"
    );
    assert!(pipe_sddl_for_user_sid("not-a-sid;WD").is_err());
}

#[test]
fn wfp_direct_rules_block_transition_v6_and_weight_v4mapped_imds_above_permits() {
    let direct_rules = compile_rules(
        "goodfetch.plugin.4",
        "inst-4",
        NetworkLevel::Direct,
        None,
        &[AllowedDestination {
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: Some(5432),
        }],
    )
    .unwrap();

    for metadata_rule in [
        "block.v4mapped_link_local_v6",
        "block.v4mapped_metadata_alibaba_v6",
        "block.metadata_alibaba_v4",
    ] {
        let rule = direct_rules
            .iter()
            .find(|r| r.rule_name == metadata_rule)
            .unwrap_or_else(|| panic!("missing metadata rule {metadata_rule}"));
        assert_eq!(rule.weight, 100);
        assert_eq!(rule.action, FilterAction::Block);
    }
    for transition_rule in [
        "block.nat64_v6",
        "block.6to4_v6",
        "block.teredo_v6",
        "block.v4mapped_this_net_v6",
        "block.v4mapped_cgnat_v6",
        "block.v4mapped_multicast_v6",
        "block.v4mapped_reserved_v6",
    ] {
        assert!(
            direct_rules.iter().any(|r| r.rule_name == transition_rule),
            "missing IPv6 block rule {transition_rule}"
        );
    }
}

/// Every Windows Job Object limit notification maps to its
/// `PluginResourceLimit`, and non-limit lifecycle messages map to `None`
/// (ADR 0033, issue 873).
/// Covers: story:7-105
#[rstest]
#[case::end_of_job_time(JOB_MSG_END_OF_JOB_TIME, Some(PluginResourceLimit::CpuTime))]
#[case::end_of_process_time(JOB_MSG_END_OF_PROCESS_TIME, Some(PluginResourceLimit::CpuTime))]
#[case::active_process_limit(JOB_MSG_ACTIVE_PROCESS_LIMIT, Some(PluginResourceLimit::Processes))]
#[case::process_memory_limit(JOB_MSG_PROCESS_MEMORY_LIMIT, Some(PluginResourceLimit::Memory))]
#[case::job_memory_limit(JOB_MSG_JOB_MEMORY_LIMIT, Some(PluginResourceLimit::Memory))]
#[case::active_process_zero(JOB_MSG_ACTIVE_PROCESS_ZERO, None)]
fn job_object_notifications_classify_to_plugin_resource_limits(
    #[case] msg_id: u32,
    #[case] expected: Option<PluginResourceLimit>,
) {
    assert_eq!(classify_job_notification(msg_id), expected);
    assert_eq!(cpu_time_to_100ns(60), 600_000_000);
    assert_eq!(cpu_time_to_100ns(u64::MAX), i64::MAX);
}

/// Only `windows/win32.rs` opts into `unsafe_code` under `src/windows/`
/// (ADR 0033, STYLE.md, issue 873).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test inspects its own crate source tree synchronously"
)]
fn win32_is_the_only_windows_module_that_opts_into_unsafe() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut unsafe_files = Vec::new();
    let mut check_file = |path: PathBuf| {
        let text = std::fs::read_to_string(&path).unwrap();
        if text.contains("unsafe_code") {
            unsafe_files.push(
                path.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    };
    check_file(root.join("windows.rs"));
    for entry in std::fs::read_dir(root.join("windows")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && path.file_name().and_then(|n| n.to_str()) != Some("tests.rs")
        {
            check_file(path);
        }
    }
    assert_eq!(unsafe_files, vec!["windows/win32.rs".to_owned()]);
}

fn decode_utf16_env_block(block: &[u16]) -> Vec<String> {
    assert!(
        block.len() >= 2 && block[block.len() - 2..] == [0, 0],
        "Windows environment block must end with double NUL"
    );
    let body = &block[..block.len() - 2];
    if body.is_empty() {
        return Vec::new();
    }
    body.split(|&unit| unit == 0)
        .map(|entry| String::from_utf16(entry).unwrap())
        .collect()
}

fn sample_windows_baseline() -> WindowsEnvBaseline {
    WindowsEnvBaseline {
        system_root: r"C:\Windows".to_owned(),
        system_drive: "C:".to_owned(),
        local_app_data: r"C:\Users\ci\AppData\Local\Packages\gf\AC".to_owned(),
        user_profile: r"C:\Users\ci\AppData\Local\Packages\gf\AC".to_owned(),
        temp_dir: r"C:\Users\ci\AppData\Local\Packages\gf\AC\Temp".to_owned(),
    }
}

#[test]
fn windows_env_block_seeds_baseline_dedups_case_insensitively_and_sorts_uppercase() {
    let baseline = sample_windows_baseline();

    let empty_policy = build_windows_env_block(&[], &baseline).unwrap();
    assert_eq!(
        decode_utf16_env_block(&empty_policy),
        vec![
            r"LOCALAPPDATA=C:\Users\ci\AppData\Local\Packages\gf\AC",
            "SystemDrive=C:",
            r"SystemRoot=C:\Windows",
            r"TEMP=C:\Users\ci\AppData\Local\Packages\gf\AC\Temp",
            r"TMP=C:\Users\ci\AppData\Local\Packages\gf\AC\Temp",
            r"USERPROFILE=C:\Users\ci\AppData\Local\Packages\gf\AC",
            r"WINDIR=C:\Windows",
        ]
    );

    let policy_env = [
        ("GOODFETCH_PLUGIN_COOKIE", "goodfetch-plugin"),
        ("temp", r"C:\custom\tmp"),
        ("foo", "first"),
        ("FOO", "second"),
        ("alpha", "1"),
        ("EMPTY_VAL", ""),
    ];
    let merged = build_windows_env_block(&policy_env, &baseline).unwrap();
    assert_eq!(
        decode_utf16_env_block(&merged),
        vec![
            "alpha=1",
            "EMPTY_VAL=",
            "FOO=second",
            "GOODFETCH_PLUGIN_COOKIE=goodfetch-plugin",
            r"LOCALAPPDATA=C:\Users\ci\AppData\Local\Packages\gf\AC",
            "SystemDrive=C:",
            r"SystemRoot=C:\Windows",
            r"temp=C:\custom\tmp",
            r"TMP=C:\Users\ci\AppData\Local\Packages\gf\AC\Temp",
            r"USERPROFILE=C:\Users\ci\AppData\Local\Packages\gf\AC",
            r"WINDIR=C:\Windows",
        ]
    );
}

#[rstest]
#[case::empty_key("", "value")]
#[case::equals_in_key("A=B", "value")]
#[case::nul_in_key("A\0B", "value")]
#[case::nul_in_value("KEY", "val\0ue")]
fn windows_env_block_rejects_invalid_policy_entries(#[case] key: &str, #[case] value: &str) {
    let baseline = sample_windows_baseline();
    let err = build_windows_env_block(&[(key, value)], &baseline).unwrap_err();
    assert!(
        matches!(
            err,
            ConfineError::Start {
                step: "build_windows_env_block",
                ref source,
            } if source.kind() == std::io::ErrorKind::InvalidInput
        ),
        "expected InvalidInput Start error for ({key:?}, {value:?}), got {err:?}"
    );
}

#[test]
fn windows_env_block_rejects_nul_in_baseline_value() {
    let mut baseline = sample_windows_baseline();
    baseline.temp_dir = "C:\\Temp\0bad".to_owned();
    let err = build_windows_env_block(&[], &baseline).unwrap_err();
    assert!(
        matches!(
            err,
            ConfineError::Start {
                step: "build_windows_env_block",
                ref source,
            } if source.kind() == std::io::ErrorKind::InvalidInput
        ),
        "expected InvalidInput Start error, got {err:?}"
    );
}

#[rstest]
#[case::standard(r"C:\Windows", "C:")]
#[case::lowercase_drive(r"d:\WinNT", "D:")]
#[case::verbatim_prefix(r"\\?\e:\Windows", "E:")]
#[case::no_drive_fallback(r"\Windows", "C:")]
#[case::empty_fallback("", "C:")]
fn windows_system_drive_extracts_drive_prefix_or_defaults_to_c(
    #[case] system_root: &str,
    #[case] expected: &str,
) {
    assert_eq!(
        WindowsEnvBaseline::system_drive_from_root(system_root),
        expected
    );
}

#[rstest]
#[case::interactive(Some("WinSta0"), "goodfetch_desk_1_2", r"WinSta0\goodfetch_desk_1_2")]
#[case::service_winsta(
    Some("Service-0x0-3e7$"),
    "goodfetch_desk_1_2",
    r"Service-0x0-3e7$\goodfetch_desk_1_2"
)]
#[case::missing_winsta(None, "goodfetch_desk_1_2", "goodfetch_desk_1_2")]
#[case::empty_winsta(Some(""), "goodfetch_desk_1_2", "goodfetch_desk_1_2")]
fn format_lp_desktop_qualifies_window_station_when_present(
    #[case] window_station: Option<&str>,
    #[case] desktop: &str,
    #[case] expected: &str,
) {
    assert_eq!(format_lp_desktop(window_station, desktop), expected);
}

#[test]
fn handle_job_notification_drains_queued_limit_before_ending_on_active_process_zero() {
    let mut queued = [JOB_MSG_ACTIVE_PROCESS_LIMIT].into_iter();
    assert_eq!(
        handle_job_notification(JOB_MSG_ACTIVE_PROCESS_ZERO, || queued.next()),
        JobNotificationAction::LimitExceeded(PluginResourceLimit::Processes)
    );

    let mut queued_after_lifecycle = [6, 7, JOB_MSG_END_OF_JOB_TIME].into_iter();
    assert_eq!(
        handle_job_notification(JOB_MSG_ACTIVE_PROCESS_ZERO, || {
            queued_after_lifecycle.next()
        }),
        JobNotificationAction::LimitExceeded(PluginResourceLimit::CpuTime)
    );

    let mut queued_non_limit = [6, 7].into_iter();
    assert_eq!(
        handle_job_notification(JOB_MSG_ACTIVE_PROCESS_ZERO, || queued_non_limit.next()),
        JobNotificationAction::JobEnded
    );

    assert_eq!(
        handle_job_notification(JOB_MSG_ACTIVE_PROCESS_ZERO, || None),
        JobNotificationAction::JobEnded
    );

    // Direct limit notification returns immediately without touching the drain closure.
    let mut called = false;
    assert_eq!(
        handle_job_notification(JOB_MSG_JOB_MEMORY_LIMIT, || {
            called = true;
            None
        }),
        JobNotificationAction::LimitExceeded(PluginResourceLimit::Memory)
    );
    assert!(!called);

    // Non-limit lifecycle notifications continue waiting without draining.
    assert_eq!(
        handle_job_notification(6, || {
            called = true;
            Some(JOB_MSG_ACTIVE_PROCESS_LIMIT)
        }),
        JobNotificationAction::Continue
    );
    assert!(!called);

    let mut drained = [6, 7, JOB_MSG_PROCESS_MEMORY_LIMIT, JOB_MSG_END_OF_JOB_TIME].into_iter();
    assert_eq!(
        drain_job_limit_notification(|| drained.next()),
        Some(PluginResourceLimit::Memory)
    );
    assert_eq!(drain_job_limit_notification(|| None), None);
}

#[rstest]
#[case::access_denied(5, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::no_safer_ui_policy(786, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::disabled_by_policy(1260, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::privilege_not_held(1314, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::not_enough_quota(1816, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::cant_access_file(1920, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::wsaeacces(10013, Report::Outcome(Outcome::Errno(Errno::Eacces)))]
#[case::file_not_found(2, Report::Outcome(Outcome::Errno(Errno::Enoent)))]
#[case::path_not_found(3, Report::Outcome(Outcome::Errno(Errno::Enoent)))]
#[case::invalid_handle(6, Report::Outcome(Outcome::Errno(Errno::Ebadf)))]
#[case::invalid_parameter(87, Report::Outcome(Outcome::Errno(Errno::Einval)))]
#[case::wsaeopnotsupp(10045, Report::Outcome(Outcome::Errno(Errno::Eopnotsupp)))]
#[case::wsaetimedout_out_of_range(10060, Report::Fault(Fault::ErrorOutOfRange))]
#[case::small_other_error(32, Report::OtherError(32))]
#[case::unmapped_out_of_range(9999, Report::Fault(Fault::ErrorOutOfRange))]
#[case::negative_out_of_range(-1, Report::Fault(Fault::ErrorOutOfRange))]
fn win32_error_maps_quota_policy_and_canonical_codes(#[case] code: i32, #[case] expected: Report) {
    assert_eq!(Report::win32_error(code), expected);
    assert_eq!(Report::of_status(expected.status()), Some(expected));
}

/// Host resource-exhaustion Win32 errors (`ERROR_MAX_THRDS_REACHED = 164`,
/// `ERROR_NO_SYSTEM_RESOURCES = 1450`, `ERROR_COMMITMENT_LIMIT = 1455`) must
/// never map to `Errno::Eacces` so host exhaustion cannot false-pass a
/// fail-closed confinement probe (ADR 0067).
#[rstest]
#[case::max_thrds_reached(164)]
#[case::no_system_resources(1450)]
#[case::commitment_limit(1455)]
fn win32_error_does_not_map_host_resource_exhaustion_to_eacces(#[case] code: i32) {
    let report = Report::win32_error(code);
    assert_ne!(report, Report::Outcome(Outcome::Errno(Errno::Eacces)));
    assert_eq!(report, Report::Fault(Fault::ErrorOutOfRange));
    assert_eq!(Report::of_status(report.status()), Some(report));
}

/// `Report::outbound_connect_error` classifies both immediate `WSAEACCES`
/// (`10013`) and WFP silent-drop timeouts (`WSAETIMEDOUT` `10060` /
/// `ErrorKind::TimedOut`) as `Errno::Eacces`, and fails closed on
/// `WSAECONNREFUSED` (`10061`), host resource-exhaustion errors
/// (`WSAENOBUFS` `10055`, `WSAEMFILE` `10024`, `ERROR_NO_SYSTEM_RESOURCES`
/// `1450`), and unrelated synthetic errors (ADR 0067).
#[rstest]
#[case::wsaeacces(
    std::io::Error::from_raw_os_error(10013),
    Report::Outcome(Outcome::Errno(Errno::Eacces))
)]
#[case::wsaetimedout(
    std::io::Error::from_raw_os_error(10060),
    Report::Outcome(Outcome::Errno(Errno::Eacces))
)]
#[case::select_timeout(
    std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out"),
    Report::Outcome(Outcome::Errno(Errno::Eacces))
)]
#[case::wsaeconnrefused(
    std::io::Error::from_raw_os_error(10061),
    Report::Fault(Fault::ErrorOutOfRange)
)]
#[case::wsaenobufs(
    std::io::Error::from_raw_os_error(10055),
    Report::Fault(Fault::ErrorOutOfRange)
)]
#[case::wsaemfile(
    std::io::Error::from_raw_os_error(10024),
    Report::Fault(Fault::ErrorOutOfRange)
)]
#[case::no_system_resources(
    std::io::Error::from_raw_os_error(1450),
    Report::Fault(Fault::ErrorOutOfRange)
)]
#[case::synthetic_other(
    std::io::Error::other("unexpected"),
    Report::Fault(Fault::ErrorOutOfRange)
)]
fn outbound_connect_error_classifies_wfp_blocks_and_rejects_refused_or_exhaustion(
    #[case] error: std::io::Error,
    #[case] expected: Report,
) {
    assert_eq!(Report::outbound_connect_error(&error), expected);
}

/// Host-side inbound TCP connect classification accepts only genuine WFP block
/// outcomes (`WSAEACCES` `10013`, `WSAETIMEDOUT` `10060`, or `connect_timeout`'s
/// `ErrorKind::TimedOut` with `raw_os_error == None`), and fails closed on
/// `WSAECONNREFUSED`, host exhaustion, address errors, and non-Winsock or
/// synthetic errors (ADR 0067).
#[rstest]
#[case::wsaeacces(std::io::Error::from_raw_os_error(10013), true)]
#[case::wsaetimedout(std::io::Error::from_raw_os_error(10060), true)]
#[case::select_timeout(
    std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out"),
    true
)]
#[case::wsaeconnrefused(std::io::Error::from_raw_os_error(10061), false)]
#[case::wsaenobufs(std::io::Error::from_raw_os_error(10055), false)]
#[case::wsaemfile(std::io::Error::from_raw_os_error(10024), false)]
#[case::wsaeaddrinuse(std::io::Error::from_raw_os_error(10048), false)]
#[case::wsaeaddrnotavail(std::io::Error::from_raw_os_error(10049), false)]
#[case::wsaenetdown(std::io::Error::from_raw_os_error(10050), false)]
#[case::no_system_resources(std::io::Error::from_raw_os_error(1450), false)]
#[case::access_denied_non_winsock(std::io::Error::from_raw_os_error(5), false)]
#[case::not_enough_quota_non_winsock(std::io::Error::from_raw_os_error(1816), false)]
#[case::synthetic_permission_denied(
    std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    false
)]
#[case::synthetic_other(std::io::Error::other("unexpected"), false)]
fn inbound_connect_blocked_accepts_only_genuine_wfp_blocks(
    #[case] error: std::io::Error,
    #[case] expected: bool,
) {
    assert_eq!(is_inbound_connect_blocked(&error), expected);
}

/// Every stdin handshake input (including raw NUL `0x00` and EOF) classifies
/// to a non-`Pending` [`HostSignal`] whose atomic `u8` encoding is disjoint
/// from [`HostSignal::Pending`], and unrecognized atomic states fail closed to
/// [`HostSignal::ClosedOrInvalid`].
#[rstest]
#[case::host_blocked(Some(HOST_BLOCKED_SIGNAL), HostSignal::HostBlocked)]
#[case::nul_byte_never_collides_with_pending(Some(0x00), HostSignal::ClosedOrInvalid)]
#[case::raw_one_is_invalid(Some(0x01), HostSignal::ClosedOrInvalid)]
#[case::raw_two_is_invalid(Some(0x02), HostSignal::ClosedOrInvalid)]
#[case::unexpected_ascii(Some(b'X'), HostSignal::ClosedOrInvalid)]
#[case::max_byte_is_invalid(Some(u8::MAX), HostSignal::ClosedOrInvalid)]
#[case::eof(None, HostSignal::ClosedOrInvalid)]
fn host_signal_classification_and_atomic_encoding_are_disjoint_from_pending(
    #[case] input: Option<u8>,
    #[case] expected: HostSignal,
) {
    let signal = classify_host_signal(input);
    assert_eq!(signal, expected);
    assert_ne!(signal.to_u8(), HostSignal::Pending.to_u8());
    assert_eq!(HostSignal::from_u8(signal.to_u8()), expected);
}

#[rstest]
#[case::pending(HostSignal::Pending.to_u8(), HostSignal::Pending)]
#[case::host_blocked(HostSignal::HostBlocked.to_u8(), HostSignal::HostBlocked)]
#[case::closed_or_invalid(HostSignal::ClosedOrInvalid.to_u8(), HostSignal::ClosedOrInvalid)]
#[case::unknown_low(3, HostSignal::ClosedOrInvalid)]
#[case::unknown_max(u8::MAX, HostSignal::ClosedOrInvalid)]
fn host_signal_from_u8_round_trips_and_fails_closed_on_unknown_values(
    #[case] encoded: u8,
    #[case] expected: HostSignal,
) {
    assert_eq!(HostSignal::from_u8(encoded), expected);
    assert!(
        (0_u8..=u8::MAX)
            .all(|byte| classify_host_signal(Some(byte)).to_u8() != HostSignal::Pending.to_u8())
    );
}

#[test]
fn inbound_handshake_ready_line_and_signal_state_machine_fail_closed() {
    use std::io;

    let line = format_ready_line(54_321);
    assert_eq!(parse_ready_line(&line), Some(54_321));
    assert_eq!(
        parse_ready_line(&format!("{}\r\n", line.trim_end())),
        Some(54_321)
    );
    assert_eq!(parse_ready_line("GOODFETCH_PROBE_READY 0\n"), None);
    assert_eq!(parse_ready_line("GOODFETCH_PROBE_READY abc\n"), None);
    assert_eq!(parse_ready_line("READY 54321\n"), None);
    assert_eq!(parse_ready_line(""), None);

    // Any accepted inbound connection/datagram reports `Outcome::Ok` regardless of signal.
    assert_eq!(
        finalize_inbound_probe(Some(Ok(())), HostSignal::HostBlocked),
        Report::Outcome(Outcome::Ok)
    );
    // An OS error from `accept`/`recv_from` delegates to `win32_error`.
    let denied = io::Error::from_raw_os_error(10013);
    assert_eq!(
        finalize_inbound_probe(Some(Err(&denied)), HostSignal::Pending),
        Report::Outcome(Outcome::Errno(Errno::Eacces))
    );
    // Only an explicit host-blocked signal with zero accepted traffic yields `Eacces`.
    assert_eq!(
        finalize_inbound_probe(None, HostSignal::HostBlocked),
        Report::Outcome(Outcome::Errno(Errno::Eacces))
    );
    // Missing/EOF handshake or safety deadline fails closed — never fakes `Eacces`.
    assert_eq!(
        finalize_inbound_probe(None, HostSignal::ClosedOrInvalid),
        Report::Fault(Fault::Request)
    );
    assert_eq!(
        finalize_inbound_probe(None, HostSignal::Pending),
        Report::Fault(Fault::ErrorOutOfRange)
    );
}
