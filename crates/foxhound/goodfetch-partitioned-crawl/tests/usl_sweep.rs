//! Multi-daemon Partitioned crawl Universal Scalability Law (USL) sweep
//! across low and high cross-Partition link skews (Spec `#4668`, `#4681`).
//!
//! - `usl_sweep_bounded_smoke` runs deterministically end-to-end on small
//!   Partition counts (`1`, `2`, `3`) against the local Proving ground and
//!   verifies structured JSON output, real cross-Partition link forwarding
//!   under high skew, and valid fitted `(alpha, beta)` USL parameters.
//! - `usl_sweep_1_2_4_8_partitions_across_link_skew` (`#[ignore = "on-demand benchmark"]`)
//!   executes the full `1/2/4/8`-Partition multi-daemon sweep across both low
//!   and high cross-Partition link skews, invoked via `xtask soak usl`.
#![expect(
    clippy::disallowed_methods,
    reason = "multi-daemon integration sweep starts Foxhound Daemons, measures wall-clock throughput, and writes optional report files"
)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test asserts daemon setup and RPC responses directly"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use goodfetch_partitioned_crawl::rendezvous::{PartitionMap, PartitionSlot};
use goodfetch_partitioned_crawl::usl::{UslFit, UslObservation, fit_usl};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::run::RunId;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    ProvingGround, RuntimeFile, TestEnv, Tool, cli as command_line, tools,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Proving ground seed for deterministic multi-domain `polite-<d>.localhost` pages.
const SWEEP_SEED: u64 = 4681;

/// Number of distinct domains available in the Proving ground's `comparison`
/// `polite-<d>.localhost` tree (`proving-ground/src/crawl/comparison.rs`).
const MAX_POLITE_DOMAINS: u64 = 1000;

/// Fan-out of the Proving ground `scale` / `comparison` tree (`SITE_FAN_OUT`).
const TREE_FAN_OUT: u64 = 10;

/// Maximum time to wait for Group replication or leadership confirmation.
const GROUP_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time to wait for one sweep point crawl to finish.
const POINT_CRAWL_TIMEOUT: Duration = Duration::from_secs(180);

/// Cross-Partition link-skew workload profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkSkew {
    /// All pages are seeded up front with `follow: "none"` so the Lead Daemon
    /// pre-partitions seeds directly and zero links are forwarded at runtime.
    Low,
    /// Only the root page on `polite-1.localhost` is seeded with `follow: "scope"`
    /// across `polite-*.localhost`, forcing cross-domain tree edges through
    /// `partition.forward_links`.
    High,
}

impl LinkSkew {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }
}

/// Measured throughput and link-forwarding metrics for one Partition count.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PartitionPoint {
    partitions: u32,
    pages_target: u64,
    verified_requests: u64,
    elapsed_secs: f64,
    throughput_pages_per_sec: f64,
    expected_cross_partition_links: u64,
    non_seed_partition_requests: u64,
    forwarding_ratio: f64,
}

/// Full USL sweep result for one link-skew workload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SkewSweepResult {
    skew: String,
    points: Vec<PartitionPoint>,
    usl_fit: UslFit,
}

/// Structured JSON report emitted by the Partitioned crawl USL sweep.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct UslSweepReport {
    seed: u64,
    partition_counts: Vec<u32>,
    pages_per_point: u64,
    sweeps: Vec<SkewSweepResult>,
}

struct StopsDaemon {
    foxhound: PathBuf,
    env: TestEnv,
}

impl Drop for StopsDaemon {
    fn drop(&mut self) {
        let _ = command_line(&self.env, &self.foxhound)
            .args(["daemon", "stop"])
            .run();
    }
}

struct DaemonGroup {
    members: Vec<StopsDaemon>,
    lead_client: DaemonClient,
    base_settings: Value,
}

impl DaemonGroup {
    fn start(
        foxhound: &Path,
        member_count: usize,
        proving_ground: &ProvingGround,
        domain_count: u64,
    ) -> Self {
        assert!(member_count >= 1, "group needs at least one member");
        let mut members = Vec::with_capacity(member_count);
        for idx in 0..member_count {
            let env = TestEnv::new();
            configure_home(&env, idx == 0);
            let status = cli_json(foxhound, &env, &["daemon", "start"], "DaemonStatus");
            assert!(status["pid"].is_number(), "daemon {idx} start: {status}");
            members.push(StopsDaemon {
                foxhound: foxhound.to_path_buf(),
                env,
            });
        }

        let base_settings = polite_settings(proving_ground, domain_count);
        let lead_env = &members[0].env;
        let formed = cli_json(
            foxhound,
            lead_env,
            &[
                "group",
                "init",
                "--name",
                "member-1",
                "--peer-address",
                "127.0.0.1:0",
            ],
            "GroupFormed",
        );
        let peer_address = formed["peer_address"].as_str().unwrap().to_owned();
        let authority_key = formed["authority_key"].as_str().unwrap().to_owned();

        for (idx, member) in members.iter().enumerate().skip(1) {
            let minted = cli_json(foxhound, lead_env, &["group", "token"], "JoinTokenMinted");
            let member_name = format!("member-{}", idx + 1);
            let joined = cli_json(
                foxhound,
                &member.env,
                &[
                    "group",
                    "join",
                    "--lead",
                    &peer_address,
                    "--token",
                    minted["token"].as_str().unwrap(),
                    "--authority-key",
                    &authority_key,
                    "--name",
                    &member_name,
                    "--peer-address",
                    "127.0.0.1:0",
                ],
                "GroupJoined",
            );
            assert!(
                joined["certificate_expires_at"].is_string(),
                "member {member_name} join: {joined}"
            );
            wait_for_replicated_setting(
                foxhound,
                &member.env,
                "politeness.sharing",
                "operator_policy",
            );
        }

        let mut lead_client = open_daemon(lead_env);
        let written = lead_client.call(
            1,
            "config.user_write",
            &json!({
                "changes": [
                    { "key": "network.resolve", "value": base_settings["network"]["resolve"] },
                    { "key": "egress.private_ranges", "value": base_settings["egress"]["private_ranges"] },
                    { "key": "fetch.tier", "value": "http" }
                ]
            }),
        );
        assert!(written.get("error").is_none(), "{written}");
        for member in members.iter().skip(1) {
            wait_for_replicated_setting(
                foxhound,
                &member.env,
                "network.resolve",
                "user_configuration",
            );
        }
        wait_for_lead_confirmed(foxhound, lead_env);

        Self {
            members,
            lead_client,
            base_settings,
        }
    }

    fn member_env(&self, member_name: &str) -> &TestEnv {
        let ordinal: usize = member_name
            .strip_prefix("member-")
            .and_then(|rest| rest.parse().ok())
            .expect("member name follows member-<n>");
        &self.members[ordinal - 1].env
    }
}

fn configure_home(env: &TestEnv, is_lead: bool) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    env.user_configuration("daemon.idle_timeout = 120000\n");
    if is_lead {
        std::fs::write(
            layout.operator_policy(),
            "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
        )
        .unwrap();
    }
}

fn cli_json(foxhound: &Path, env: &TestEnv, args: &[&str], definition: &str) -> Value {
    let checked = command_line(env, foxhound)
        .args(args)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

fn open_daemon(env: &TestEnv) -> DaemonClient {
    let runtime = HomeLayout::of(env.home()).daemon_file(DaemonFile::RuntimeFile);
    let found = RuntimeFile::read(&runtime).unwrap();
    let mut client = DaemonClient::connect(&found.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Cli)
            .token(&found.token),
    );
    assert_eq!(hello["result"]["product"], "foxhound", "{hello}");
    client
}

fn wait_for_replicated_setting(foxhound: &Path, env: &TestEnv, key: &str, layer: &str) {
    let deadline = Instant::now() + GROUP_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        let doc = cli_json(foxhound, env, &["config", "explain"], "SettingsExplanation");
        let found = doc["settings"].as_array().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry["key"] == key && entry["layer"] == layer)
        });
        if found {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("worker did not receive replicated `{key}` ({layer}) in time");
}

fn wait_for_lead_confirmed(foxhound: &Path, lead: &TestEnv) {
    let deadline = Instant::now() + GROUP_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        let status = cli_json(foxhound, lead, &["group", "lead"], "GroupLeadStatus");
        if status["confirmed"].as_bool() == Some(true) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("Lead Daemon did not confirm leadership in time");
}

fn polite_host(domain: u64) -> String {
    format!("polite-{domain}.localhost")
}

fn domain_of_page(page: u64) -> u64 {
    (page - 1) % MAX_POLITE_DOMAINS + 1
}

fn page_url(proving_ground: &ProvingGround, site_size: u64, page: u64) -> String {
    let host = polite_host(domain_of_page(page));
    proving_ground.url(&host, &format!("/sites/{site_size}/{page}"))
}

fn polite_settings(proving_ground: &ProvingGround, domain_count: u64) -> Value {
    let description = proving_ground.description();
    let loopback_ip = description
        .resolve
        .get("polite-1.localhost")
        .expect("Proving ground resolves polite-1.localhost")
        .clone();
    let count = domain_count.clamp(1, MAX_POLITE_DOMAINS);
    let mut resolve = serde_json::Map::new();
    let mut private_ranges = Vec::new();
    for domain in 1..=count {
        let host = polite_host(domain);
        resolve.insert(host.clone(), json!([loopback_ip]));
        private_ranges.push(host);
    }
    json!({
        "fetch": { "tier": "http" },
        "frontier": { "learning": false },
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "site_preferences": { "respect_robots_txt": false },
        "politeness": {
            "domain": {
                "concurrency": 4,
                "delay": 0
            }
        },
        "crawl": {
            "handler": { "concurrency": 8 },
            "scope": {
                "strategy": "all",
                "exclude": ["**/private"]
            }
        }
    })
}

fn parse_partition_map(started: &Value) -> Option<PartitionMap> {
    let parts = started["result"]["partitions"].as_array()?;
    if parts.is_empty() {
        return None;
    }
    let slots: Vec<PartitionSlot> = parts
        .iter()
        .map(|entry| PartitionSlot {
            partition: u32::try_from(entry["partition"].as_u64().unwrap()).unwrap(),
            member: entry["member"].as_str().unwrap().to_owned(),
            run_id: RunId::parse(entry["run_id"].as_str().unwrap()).unwrap(),
            peer_address: String::new(),
        })
        .collect();
    Some(PartitionMap::new(1, slots))
}

fn count_expected_cross_partition_links(map: &PartitionMap, site_size: u64) -> u64 {
    let mut crossed = 0_u64;
    for parent in 1..=site_size {
        let first_child = (parent - 1) * TREE_FAN_OUT + 2;
        if first_child > site_size {
            break;
        }
        let last_child = (parent * TREE_FAN_OUT + 1).min(site_size);
        let parent_domain = polite_host(domain_of_page(parent));
        let parent_part = map.owner_of(&parent_domain).partition;
        for child in first_child..=last_child {
            let child_domain = polite_host(domain_of_page(child));
            if map.owner_of(&child_domain).partition != parent_part {
                crossed += 1;
            }
        }
    }
    crossed
}

fn measure_partition_point(
    group: &mut DaemonGroup,
    proving_ground: &ProvingGround,
    call_id: &mut u64,
    skew: LinkSkew,
    partitions: u32,
    pages_target: u64,
) -> PartitionPoint {
    let run_id = format!("usl-{}-p{partitions}", skew.as_str());
    let mut settings = group.base_settings.clone();
    let (seeds, follow) = match skew {
        LinkSkew::Low => {
            let all_seeds: Vec<Value> = (1..=pages_target)
                .map(|page| json!({ "url": page_url(proving_ground, pages_target, page), "label": "page" }))
                .collect();
            (all_seeds, "none")
        }
        LinkSkew::High => {
            settings["crawl"]["keep_alive"] = json!(true);
            (
                vec![json!({ "url": page_url(proving_ground, pages_target, 1), "label": "page" })],
                "scope",
            )
        }
    };

    let mut next_id = || {
        *call_id += 1;
        *call_id
    };

    let started_at = Instant::now();
    let started = group.lead_client.call(
        next_id(),
        "crawl.start",
        &json!({
            "run_id": run_id,
            "partitions": partitions,
            "seeds": seeds,
            "extraction": {
                "formats": { "metadata": true },
                "follow": follow
            },
            "settings": settings,
            "detached": true
        }),
    );
    assert!(
        started.get("error").is_none(),
        "crawl.start failed for {run_id}: {started}"
    );

    let report = match skew {
        LinkSkew::Low => wait_for_finished_report(&mut group.lead_client, &mut next_id, &run_id),
        LinkSkew::High => wait_for_target_requests_and_stop(
            &mut group.lead_client,
            &mut next_id,
            &run_id,
            pages_target,
        ),
    };
    let elapsed_secs = started_at.elapsed().as_secs_f64().max(1e-6);

    let verified_requests = report["result"]["usage"]["requests"].as_u64().unwrap_or(0);
    assert!(
        verified_requests >= pages_target,
        "{run_id}: expected at least {pages_target} verified requests, saw {verified_requests} ({report})"
    );

    let (expected_cross_partition_links, non_seed_partition_requests) =
        measure_cross_partition_forwarding(group, skew, &started, pages_target);

    let total_tree_edges = pages_target.saturating_sub(1).max(1);
    #[expect(
        clippy::cast_precision_loss,
        reason = "page and link counts are bounded benchmark counts well within 52-bit f64 precision"
    )]
    let (throughput_pages_per_sec, forwarding_ratio) = (
        (verified_requests as f64) / elapsed_secs,
        (expected_cross_partition_links as f64) / (total_tree_edges as f64),
    );

    PartitionPoint {
        partitions,
        pages_target,
        verified_requests,
        elapsed_secs,
        throughput_pages_per_sec,
        expected_cross_partition_links,
        non_seed_partition_requests,
        forwarding_ratio,
    }
}

fn measure_cross_partition_forwarding(
    group: &DaemonGroup,
    skew: LinkSkew,
    started: &Value,
    pages_target: u64,
) -> (u64, u64) {
    if skew == LinkSkew::Low {
        return (0, 0);
    }
    let Some(map) = parse_partition_map(started) else {
        return (0, 0);
    };
    let expected = count_expected_cross_partition_links(&map, pages_target);
    let seed_owner = map.owner_of(&polite_host(1)).partition;
    let mut remote_requests = 0_u64;
    for slot in &map.slots {
        if slot.partition == seed_owner {
            continue;
        }
        let mut member_client = open_daemon(group.member_env(&slot.member));
        let usage = member_client.call(1, "run.usage", &json!({ "run_id": slot.run_id.as_str() }));
        assert!(usage.get("error").is_none(), "member usage failed: {usage}");
        remote_requests += usage["result"]["requests"].as_u64().unwrap_or(0);
    }
    (expected, remote_requests)
}

fn wait_for_finished_report(
    lead_client: &mut DaemonClient,
    next_id: &mut impl FnMut() -> u64,
    run_id: &str,
) -> Value {
    let deadline = Instant::now() + POINT_CRAWL_TIMEOUT;
    loop {
        let report = lead_client.call(next_id(), "run.report", &json!({ "run_id": run_id }));
        assert!(report.get("error").is_none(), "run.report failed: {report}");
        if report["result"]["lifecycle"] == json!("finished") {
            return report;
        }
        assert!(
            Instant::now() < deadline,
            "{run_id}: crawl did not finish within {POINT_CRAWL_TIMEOUT:?}: {report}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_target_requests_and_stop(
    lead_client: &mut DaemonClient,
    next_id: &mut impl FnMut() -> u64,
    run_id: &str,
    pages_target: u64,
) -> Value {
    let deadline = Instant::now() + POINT_CRAWL_TIMEOUT;
    loop {
        let usage = lead_client.call(next_id(), "run.usage", &json!({ "run_id": run_id }));
        assert!(usage.get("error").is_none(), "run.usage failed: {usage}");
        let completed = usage["result"]["requests"].as_u64().unwrap_or(0);
        if completed >= pages_target {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{run_id}: reached only {completed}/{pages_target} requests within {POINT_CRAWL_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let stopped = lead_client.call(next_id(), "run.stop", &json!({ "run_id": run_id }));
    assert!(stopped.get("error").is_none(), "run.stop failed: {stopped}");
    stopped
}

fn execute_usl_sweep(partition_counts: &[u32], pages_per_point: u64) -> UslSweepReport {
    let manifest = tools().expect("GOODFETCH_TEST_TOOLS manifest is present");
    let foxhound = manifest
        .path(Tool::Foxhound)
        .expect("goodfetch-foxhound tool is built");
    let max_partitions = usize::try_from(*partition_counts.iter().max().unwrap()).unwrap();
    let pg_env = TestEnv::new();
    let proving_ground =
        ProvingGround::start(&pg_env, SWEEP_SEED).expect("Proving ground starts for USL sweep");
    let mut group = DaemonGroup::start(foxhound, max_partitions, &proving_ground, pages_per_point);

    let mut call_id = 10_u64;
    let mut sweeps = Vec::with_capacity(2);
    for skew in [LinkSkew::Low, LinkSkew::High] {
        let mut points = Vec::with_capacity(partition_counts.len());
        for &partitions in partition_counts {
            points.push(measure_partition_point(
                &mut group,
                &proving_ground,
                &mut call_id,
                skew,
                partitions,
                pages_per_point,
            ));
        }
        let observations: Vec<UslObservation> = points
            .iter()
            .map(|point| UslObservation {
                partitions: point.partitions,
                throughput_per_sec: point.throughput_pages_per_sec,
            })
            .collect();
        let usl_fit = fit_usl(&observations).expect("sweep observations fit USL model");
        sweeps.push(SkewSweepResult {
            skew: skew.as_str().to_owned(),
            points,
            usl_fit,
        });
    }

    UslSweepReport {
        seed: SWEEP_SEED,
        partition_counts: partition_counts.to_vec(),
        pages_per_point,
        sweeps,
    }
}

/// Bounded end-to-end verification of the Partitioned crawl USL harness on
/// small Partition counts (`1`, `2`, `3`) across both low and high
/// cross-Partition link skews.
#[test]
fn usl_sweep_bounded_smoke() {
    let report = execute_usl_sweep(&[1, 2, 3], 24);
    let report_env = TestEnv::new();
    let report_path = report_env.folder().join("usl-smoke-report.json");
    let serialized = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(&report_path, &serialized).unwrap();
    let parsed: UslSweepReport =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();

    assert_eq!(parsed.partition_counts, vec![1, 2, 3]);
    assert_eq!(parsed.sweeps.len(), 2);

    let low = parsed.sweeps.iter().find(|s| s.skew == "low").unwrap();
    let high = parsed.sweeps.iter().find(|s| s.skew == "high").unwrap();

    for sweep in [low, high] {
        assert_eq!(sweep.points.len(), 3);
        assert!(sweep.usl_fit.alpha.is_finite() && sweep.usl_fit.alpha >= 0.0);
        assert!(sweep.usl_fit.beta.is_finite() && sweep.usl_fit.beta >= 0.0);
        assert!(sweep.usl_fit.baseline_throughput > 0.0);
        assert!(sweep.usl_fit.r_squared.is_finite());
        for point in &sweep.points {
            assert!(point.verified_requests >= 24);
            assert!(point.throughput_pages_per_sec > 0.0);
        }
    }

    // Low skew seeds all domains directly with `follow: "none"` -> zero cross-Partition forwarding.
    assert!(
        low.points
            .iter()
            .all(|p| p.expected_cross_partition_links == 0 && p.non_seed_partition_requests == 0),
        "low skew must not forward links across Partitions: {serialized}"
    );

    // High skew seeds only `polite-1.localhost` -> non-seed Partitions receive real forwarded links.
    for point in high.points.iter().filter(|p| p.partitions >= 2) {
        assert!(
            point.expected_cross_partition_links > 0,
            "high skew p={} must cross Partition boundaries: {serialized}",
            point.partitions
        );
        assert!(
            point.non_seed_partition_requests > 0,
            "high skew p={} must deliver forwarded links to non-seed Partitions: {serialized}",
            point.partitions
        );
    }
}

/// On-demand multi-daemon `1/2/4/8`-Partition Universal Scalability Law sweep
/// across low and high cross-Partition link skews (`#4681`).
///
/// Invoked via `cargo run --bin xtask -- soak usl`.
#[test]
#[ignore = "on-demand benchmark"]
fn usl_sweep_1_2_4_8_partitions_across_link_skew() {
    let report = execute_usl_sweep(&[1, 2, 4, 8], 200);
    let serialized = serde_json::to_string_pretty(&report).unwrap();
    if let Ok(path) = std::env::var("GOODFETCH_BENCH_REPORT_PATH") {
        std::fs::write(&path, &serialized).unwrap();
    }

    assert_eq!(report.partition_counts, vec![1, 2, 4, 8]);
    assert_eq!(report.sweeps.len(), 2);
    for sweep in &report.sweeps {
        assert_eq!(sweep.points.len(), 4);
        assert!(sweep.usl_fit.alpha.is_finite() && sweep.usl_fit.alpha >= 0.0);
        assert!(sweep.usl_fit.beta.is_finite() && sweep.usl_fit.beta >= 0.0);
        assert!(sweep.usl_fit.baseline_throughput > 0.0);
    }
}
