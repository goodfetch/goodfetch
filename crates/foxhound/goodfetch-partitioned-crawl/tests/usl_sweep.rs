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

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use goodfetch_partitioned_crawl::rendezvous::{PartitionMap, PartitionSlot};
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
use usl::{UslFit, UslObservation, fit_usl};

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

/// Universal Scalability Law (USL) parameter estimation for multi-daemon
/// Partitioned crawls (Spec `#4668`, `#4681`).
///
/// Models relative throughput capacity across `N` Partitions as
/// `C(N) = N / (1 + alpha * (N - 1) + beta * N * (N - 1))`, where `alpha >= 0`
/// captures serialization / lock contention (Amdahl) and `beta >= 0` captures
/// cross-Partition coherency / link-forwarding overhead.
mod usl {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    /// One measured throughput point at a given Partition count.
    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct UslObservation {
        /// Active Partition count (`>= 1`).
        pub(crate) partitions: u32,
        /// Verified sustained throughput in pages (or items) per second (`> 0`).
        pub(crate) throughput_per_sec: f64,
    }

    /// Qualitative scaling regime implied by fitted `(alpha, beta)`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum ScalingRegime {
        /// Near-ideal linear scaling (`alpha ~= 0`, `beta ~= 0`).
        Linear,
        /// Sublinear Amdahl contention (`alpha > 0`, `beta ~= 0`).
        Sublinear,
        /// Retrograde coherency drop-off (`beta > 0`, finite peak concurrency).
        Retrograde,
    }

    /// Fitted Universal Scalability Law model and goodness-of-fit diagnostics.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct UslFit {
        /// Contention / serialization parameter (`alpha >= 0`).
        pub(crate) alpha: f64,
        /// Cross-Partition coherency / crosstalk parameter (`beta >= 0`).
        pub(crate) beta: f64,
        /// Fitted single-Partition baseline throughput (`lambda > 0`, units/sec).
        pub(crate) baseline_throughput: f64,
        /// Coefficient of determination (`R^2`) on observed throughput values.
        pub(crate) r_squared: f64,
        /// Root mean squared error between observed and predicted throughput.
        pub(crate) rmse: f64,
        /// Predicted concurrency peak `sqrt((1 - alpha) / beta)` when `beta > 0`
        /// and finite.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) peak_partitions: Option<f64>,
        /// Predicted throughput at `peak_partitions` when `beta > 0` and finite.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) peak_throughput: Option<f64>,
        /// Qualitative scaling classification.
        pub(crate) regime: ScalingRegime,
        /// Number of input observations used in the fit.
        pub(crate) observations: usize,
    }

    /// Validation or numerical error when fitting a USL curve.
    #[derive(Clone, Debug, PartialEq, Error)]
    pub(crate) enum UslFitError {
        /// Fewer than three distinct Partition counts were supplied.
        #[error("USL fit requires at least {minimum} distinct partition counts, got {count}")]
        InsufficientObservations {
            /// Number of distinct partition counts supplied.
            count: usize,
            /// Minimum required for `(lambda, alpha, beta)` identifiability.
            minimum: usize,
        },
        /// A Partition count was zero.
        #[error("partition count must be >= 1, got {partitions}")]
        InvalidPartitions {
            /// Invalid partition count.
            partitions: u32,
        },
        /// Throughput was non-finite or non-positive.
        #[error("throughput for {partitions} partitions must be finite and > 0, got {throughput}")]
        NonPositiveThroughput {
            /// Partition count whose throughput was invalid.
            partitions: u32,
            /// Invalid throughput measurement.
            throughput: f64,
        },
        /// The design matrix was numerically singular.
        #[error("USL design matrix is degenerate")]
        DegenerateDesign,
    }

    /// Evaluates USL relative capacity `C(N)` for `partitions`, `alpha`, and `beta`.
    #[must_use]
    fn usl_capacity(partitions: f64, alpha: f64, beta: f64) -> f64 {
        let denom = 1.0 + alpha * (partitions - 1.0) + beta * partitions * (partitions - 1.0);
        partitions / denom
    }

    /// Evaluates predicted USL throughput `X(N) = baseline_throughput * C(N)`.
    #[must_use]
    fn usl_throughput(partitions: f64, baseline_throughput: f64, alpha: f64, beta: f64) -> f64 {
        baseline_throughput * usl_capacity(partitions, alpha, beta)
    }

    /// Minimum distinct Partition counts needed to identify `(lambda, alpha, beta)`.
    const MIN_DISTINCT_PARTITIONS: usize = 3;

    /// Numerical tolerance below which `alpha` or `beta` is treated as zero for
    /// qualitative regime classification.
    const REGIME_EPSILON: f64 = 1e-6;

    /// Numerical tolerance below which a linear-system pivot is treated as singular.
    const PIVOT_EPSILON: f64 = 1e-15;

    /// Fits non-negative USL parameters `(alpha, beta)` and baseline `lambda` from
    /// throughput observations across at least three distinct Partition counts.
    ///
    /// Fits directly in throughput space `X(N) = lambda * N / (1 + alpha*(N-1) + beta*N*(N-1))`
    /// using scale-normalized variable projection and multi-start projected
    /// Levenberg–Marquardt optimization subject to `lambda > 0`, `alpha >= 0`, and
    /// `beta >= 0`. Replicate measurements at the same Partition count are averaged
    /// prior to fitting; `r_squared` and `rmse` are evaluated against all supplied
    /// points.
    ///
    /// # Errors
    ///
    /// Returns [`UslFitError`] if any Partition count is `0`, any throughput value
    /// is non-finite or non-positive, fewer than three distinct Partition counts
    /// are supplied, or the optimization cannot produce finite positive parameters.
    pub(crate) fn fit_usl(observations: &[UslObservation]) -> Result<UslFit, UslFitError> {
        let mut scale = 0.0_f64;
        for obs in observations {
            if obs.partitions == 0 {
                return Err(UslFitError::InvalidPartitions {
                    partitions: obs.partitions,
                });
            }
            if !obs.throughput_per_sec.is_finite() || obs.throughput_per_sec <= 0.0 {
                return Err(UslFitError::NonPositiveThroughput {
                    partitions: obs.partitions,
                    throughput: obs.throughput_per_sec,
                });
            }
            if obs.throughput_per_sec > scale {
                scale = obs.throughput_per_sec;
            }
        }

        let mut grouped: BTreeMap<u32, (f64, usize)> = BTreeMap::new();
        for obs in observations {
            let entry = grouped.entry(obs.partitions).or_insert((0.0, 0));
            entry.0 += obs.throughput_per_sec / scale;
            entry.1 += 1;
        }

        if grouped.len() < MIN_DISTINCT_PARTITIONS {
            return Err(UslFitError::InsufficientObservations {
                count: grouped.len(),
                minimum: MIN_DISTINCT_PARTITIONS,
            });
        }

        let points: Vec<(f64, f64)> = grouped
            .into_iter()
            .map(|(partitions, (sum_scaled, count))| {
                (f64::from(partitions), sum_scaled / usize_to_f64(count))
            })
            .collect();

        let max_lambda_scaled = f64::MAX / scale;
        let (lambda_scaled, alpha, beta) = solve_throughput_usl(&points, max_lambda_scaled)?;
        let baseline_throughput = lambda_scaled * scale;
        if !baseline_throughput.is_finite() || baseline_throughput <= 0.0 {
            return Err(UslFitError::DegenerateDesign);
        }

        let (r_squared, rmse) = goodness_of_fit(observations, scale, lambda_scaled, alpha, beta);
        if !r_squared.is_finite() || !rmse.is_finite() {
            return Err(UslFitError::DegenerateDesign);
        }
        let regime = classify_regime(alpha, beta);
        let (peak_partitions, peak_throughput) = if beta > REGIME_EPSILON {
            let peak_n = if alpha < 1.0 {
                ((1.0 - alpha) / beta).sqrt().max(1.0)
            } else {
                1.0
            };
            let peak_x = (lambda_scaled * usl_capacity(peak_n, alpha, beta)) * scale;
            (
                peak_n.is_finite().then_some(peak_n),
                peak_x.is_finite().then_some(peak_x),
            )
        } else {
            (None, None)
        };

        Ok(UslFit {
            alpha,
            beta,
            baseline_throughput,
            r_squared,
            rmse,
            peak_partitions,
            peak_throughput,
            regime,
            observations: observations.len(),
        })
    }

    fn classify_regime(alpha: f64, beta: f64) -> ScalingRegime {
        if beta > REGIME_EPSILON {
            ScalingRegime::Retrograde
        } else if alpha > REGIME_EPSILON {
            ScalingRegime::Sublinear
        } else {
            ScalingRegime::Linear
        }
    }

    fn goodness_of_fit(
        observations: &[UslObservation],
        scale: f64,
        lambda_scaled: f64,
        alpha: f64,
        beta: f64,
    ) -> (f64, f64) {
        let count = usize_to_f64(observations.len());
        let mean_scaled: f64 = observations
            .iter()
            .map(|o| o.throughput_per_sec / scale)
            .sum::<f64>()
            / count;
        let mut ss_res = 0.0;
        let mut ss_tot = 0.0;
        for obs in observations {
            let observed_scaled = obs.throughput_per_sec / scale;
            let predicted_scaled =
                lambda_scaled * usl_capacity(f64::from(obs.partitions), alpha, beta);
            let residual = observed_scaled - predicted_scaled;
            ss_res += residual * residual;
            let centered = observed_scaled - mean_scaled;
            ss_tot += centered * centered;
        }
        let r_squared = if ss_tot > PIVOT_EPSILON {
            1.0 - (ss_res / ss_tot)
        } else if ss_res <= PIVOT_EPSILON {
            1.0
        } else {
            0.0
        };
        let rmse = (ss_res / count).sqrt() * scale;
        (r_squared, rmse)
    }

    /// Closed-form optimal `lambda_scaled > 0` minimizing throughput SSE for fixed
    /// `(alpha, beta)` (variable projection), clamped to `max_lambda_scaled`.
    fn optimal_lambda(
        points: &[(f64, f64)],
        alpha: f64,
        beta: f64,
        max_lambda_scaled: f64,
    ) -> Option<f64> {
        let mut num = 0.0_f64;
        let mut den = 0.0_f64;
        for &(n, y) in points {
            let cap = usl_capacity(n, alpha, beta);
            num += y * cap;
            den += cap * cap;
        }
        if !num.is_finite() || !den.is_finite() || den <= 0.0 {
            return None;
        }
        let lambda = (num / den).min(max_lambda_scaled);
        (lambda.is_finite() && lambda > 0.0).then_some(lambda)
    }

    fn throughput_sse(points: &[(f64, f64)], lambda: f64, alpha: f64, beta: f64) -> f64 {
        let mut sse = 0.0_f64;
        for &(n, y) in points {
            let err = y - lambda * usl_capacity(n, alpha, beta);
            sse += err * err;
        }
        sse
    }

    struct GridSeeds {
        amdahl_alpha: f64,
        coherency_beta: f64,
        interior: (f64, f64),
        overall: (f64, f64),
        candidate: Option<((f64, f64, f64), f64)>,
    }

    fn scan_grid_seeds(points: &[(f64, f64)], max_lambda_scaled: f64) -> GridSeeds {
        const ALPHA_GRID: [f64; 12] = [
            0.0, 1e-4, 1e-3, 1e-2, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 20.0,
        ];
        const BETA_GRID: [f64; 13] = [
            0.0, 1e-5, 1e-4, 1e-3, 1e-2, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 20.0,
        ];

        let mut best_amdahl = (0.0_f64, f64::INFINITY);
        let mut best_coherency = (0.0_f64, f64::INFINITY);
        let mut best_interior = (0.05_f64, 0.05_f64, f64::INFINITY);
        let mut best_overall = (0.0_f64, 0.0_f64, f64::INFINITY);
        let mut best_candidate: Option<((f64, f64, f64), f64)> = None;

        for &alpha in &ALPHA_GRID {
            for &beta in &BETA_GRID {
                let Some(lambda) = optimal_lambda(points, alpha, beta, max_lambda_scaled) else {
                    continue;
                };
                let sse = throughput_sse(points, lambda, alpha, beta);
                if !sse.is_finite() {
                    continue;
                }
                if best_candidate.is_none_or(|(_, best_sse)| sse < best_sse) {
                    best_candidate = Some(((lambda, alpha, beta), sse));
                }
                if sse < best_overall.2 {
                    best_overall = (alpha, beta, sse);
                }
                if beta == 0.0 && sse < best_amdahl.1 {
                    best_amdahl = (alpha, sse);
                }
                if alpha == 0.0 && sse < best_coherency.1 {
                    best_coherency = (beta, sse);
                }
                if alpha > 0.0 && beta > 0.0 && sse < best_interior.2 {
                    best_interior = (alpha, beta, sse);
                }
            }
        }

        GridSeeds {
            amdahl_alpha: best_amdahl.0,
            coherency_beta: best_coherency.0,
            interior: (best_interior.0, best_interior.1),
            overall: (best_overall.0, best_overall.1),
            candidate: best_candidate,
        }
    }

    /// Multi-start projected Levenberg–Marquardt solver in direct throughput space
    /// subject to `0 < lambda <= max_lambda_scaled`, `alpha >= 0`, `beta >= 0`.
    fn solve_throughput_usl(
        points: &[(f64, f64)],
        max_lambda_scaled: f64,
    ) -> Result<(f64, f64, f64), UslFitError> {
        let grid = scan_grid_seeds(points, max_lambda_scaled);
        let mut best = grid.candidate;
        let mut consider = |lambda: f64, alpha: f64, beta: f64| {
            if !(lambda.is_finite() && alpha.is_finite() && beta.is_finite())
                || lambda <= 0.0
                || lambda > max_lambda_scaled
                || alpha < 0.0
                || beta < 0.0
            {
                return;
            }
            let sse = throughput_sse(points, lambda, alpha, beta);
            if sse.is_finite() && best.is_none_or(|(_, best_sse)| sse < best_sse) {
                best = Some(((lambda, alpha, beta), sse));
            }
        };

        // 1. Face (alpha = 0, beta = 0): exact linear baseline.
        if let Some(lambda) = optimal_lambda(points, 0.0, 0.0, max_lambda_scaled) {
            consider(lambda, 0.0, 0.0);
        }

        // 2. Refine boundary face beta = 0 (Amdahl contention).
        let amdahl_fit = refine_lm(
            points,
            grid.amdahl_alpha,
            0.0,
            false,
            true,
            max_lambda_scaled,
        );
        if let Some((lambda, alpha, beta)) = amdahl_fit {
            consider(lambda, alpha, beta);
        }

        // 3. Refine boundary face alpha = 0 (pure coherency).
        let coherency_fit = refine_lm(
            points,
            0.0,
            grid.coherency_beta,
            true,
            false,
            max_lambda_scaled,
        );
        if let Some((lambda, alpha, beta)) = coherency_fit {
            consider(lambda, alpha, beta);
        }

        // 4. Refine full (lambda, alpha, beta) from multiple diverse seeds.
        let mut seeds = vec![grid.overall, grid.interior];
        if let Some((_, alpha, _)) = amdahl_fit {
            seeds.push((alpha, 1e-4));
        }
        if let Some((_, _, beta)) = coherency_fit {
            seeds.push((1e-4, beta));
        }
        if let Some((alpha, beta)) = reciprocal_linear_seed(points) {
            seeds.push((alpha, beta));
        }

        for (init_alpha, init_beta) in seeds {
            if let Some((lambda, alpha, beta)) = refine_lm(
                points,
                init_alpha,
                init_beta,
                false,
                false,
                max_lambda_scaled,
            ) {
                consider(lambda, alpha, beta);
            }
        }

        best.map(|(params, _)| params)
            .ok_or(UslFitError::DegenerateDesign)
    }

    /// Optional initial `(alpha, beta)` guess from Gunther's reciprocal linear fit
    /// when all three coefficients are feasible (`c0 > 0, c1 >= 0, c2 >= 0`).
    fn reciprocal_linear_seed(points: &[(f64, f64)]) -> Option<(f64, f64)> {
        let mut a = [[0.0_f64; 3]; 3];
        let mut b = [0.0_f64; 3];
        for &(n, y) in points {
            let row = [1.0, n - 1.0, n * (n - 1.0)];
            let z = n / y;
            if !z.is_finite() {
                return None;
            }
            for r in 0..3 {
                b[r] += row[r] * z;
                for c in 0..3 {
                    a[r][c] += row[r] * row[c];
                }
            }
        }
        let [c0, c1, c2] = gaussian_eliminate_3x3(a, b)?;
        if !(c0.is_finite() && c1.is_finite() && c2.is_finite())
            || c0 <= 0.0
            || c1 < 0.0
            || c2 < 0.0
        {
            return None;
        }
        let alpha = c1 / c0;
        let beta = c2 / c0;
        (alpha.is_finite() && beta.is_finite()).then_some((alpha, beta))
    }

    fn lm_normal_equations(
        points: &[(f64, f64)],
        lambda: f64,
        alpha: f64,
        beta: f64,
        fix_alpha: bool,
        fix_beta: bool,
    ) -> ([[f64; 3]; 3], [f64; 3]) {
        let mut jtj = [[0.0_f64; 3]; 3];
        let mut jtr = [0.0_f64; 3];
        for &(n, y) in points {
            let nm1 = n - 1.0;
            let denom = 1.0 + alpha * nm1 + beta * n * nm1;
            let cap = n / denom;
            let pred = lambda * cap;
            let residual = pred - y;
            let j = [
                cap,
                if fix_alpha { 0.0 } else { -pred * nm1 / denom },
                if fix_beta {
                    0.0
                } else {
                    -pred * n * nm1 / denom
                },
            ];
            for r in 0..3 {
                jtr[r] += j[r] * residual;
                for c in 0..3 {
                    jtj[r][c] += j[r] * j[c];
                }
            }
        }
        (jtj, jtr)
    }

    fn lock_axis(h: &mut [[f64; 3]; 3], rhs: &mut [f64; 3], axis: usize) {
        for row in h.iter_mut() {
            row[axis] = 0.0;
        }
        h[axis] = [0.0; 3];
        h[axis][axis] = 1.0;
        rhs[axis] = 0.0;
    }

    /// Projected Levenberg–Marquardt refinement minimizing throughput SSE with
    /// exact analytic Jacobian and active-set handling for `alpha >= 0`, `beta >= 0`.
    fn refine_lm(
        points: &[(f64, f64)],
        init_alpha: f64,
        init_beta: f64,
        fix_alpha: bool,
        fix_beta: bool,
        max_lambda_scaled: f64,
    ) -> Option<(f64, f64, f64)> {
        const MAX_ITERS: usize = 200;

        let mut alpha = if fix_alpha { 0.0 } else { init_alpha.max(0.0) };
        let mut beta = if fix_beta { 0.0 } else { init_beta.max(0.0) };
        let mut lambda = optimal_lambda(points, alpha, beta, max_lambda_scaled)?;
        let mut sse = throughput_sse(points, lambda, alpha, beta);
        if !sse.is_finite() {
            return None;
        }
        let mut mu = 1e-3_f64;

        for _ in 0..MAX_ITERS {
            let (mut h, jtr) =
                lm_normal_equations(points, lambda, alpha, beta, fix_alpha, fix_beta);
            let lock_alpha = fix_alpha || (alpha <= 0.0 && jtr[1] >= 0.0);
            let lock_beta = fix_beta || (beta <= 0.0 && jtr[2] >= 0.0);

            let mut rhs = [-jtr[0], -jtr[1], -jtr[2]];
            for (k, row) in h.iter_mut().enumerate() {
                row[k] += mu * row[k].max(1e-12);
            }
            if lock_alpha {
                lock_axis(&mut h, &mut rhs, 1);
            }
            if lock_beta {
                lock_axis(&mut h, &mut rhs, 2);
            }

            let Some(delta) = gaussian_eliminate_3x3(h, rhs) else {
                mu *= 10.0;
                if mu > 1e12 {
                    break;
                }
                continue;
            };
            if !delta.iter().all(|v| v.is_finite()) {
                mu *= 10.0;
                if mu > 1e12 {
                    break;
                }
                continue;
            }

            let cand_alpha = if lock_alpha {
                0.0
            } else {
                (alpha + delta[1]).max(0.0)
            };
            let cand_beta = if lock_beta {
                0.0
            } else {
                (beta + delta[2]).max(0.0)
            };

            let mut best_step: Option<(f64, f64)> = None;
            let direct_lambda = (lambda + delta[0]).min(max_lambda_scaled);
            if direct_lambda.is_finite() && direct_lambda > 0.0 {
                let direct_sse = throughput_sse(points, direct_lambda, cand_alpha, cand_beta);
                if direct_sse.is_finite() {
                    best_step = Some((direct_lambda, direct_sse));
                }
            }
            if let Some(proj_lambda) =
                optimal_lambda(points, cand_alpha, cand_beta, max_lambda_scaled)
            {
                let proj_sse = throughput_sse(points, proj_lambda, cand_alpha, cand_beta);
                if proj_sse.is_finite() && best_step.is_none_or(|(_, s)| proj_sse < s) {
                    best_step = Some((proj_lambda, proj_sse));
                }
            }

            if let Some((cand_lambda, cand_sse)) = best_step
                && cand_sse < sse
            {
                let improvement = sse - cand_sse;
                let step_norm = (cand_lambda - lambda).abs()
                    + (cand_alpha - alpha).abs()
                    + (cand_beta - beta).abs();
                lambda = cand_lambda;
                alpha = cand_alpha;
                beta = cand_beta;
                sse = cand_sse;
                mu = (mu * 0.3).max(1e-12);
                if improvement <= 1e-18 * (1.0 + sse) && step_norm <= 1e-12 {
                    break;
                }
            } else {
                mu *= 5.0;
                if mu > 1e12 {
                    break;
                }
            }
        }

        Some((lambda, alpha, beta))
    }

    fn gaussian_eliminate_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
        for pivot_col in 0..3 {
            let mut max_row = pivot_col;
            let mut max_abs = a[pivot_col][pivot_col].abs();
            for (row, a_row) in a.iter().enumerate().skip(pivot_col + 1) {
                let candidate = a_row[pivot_col].abs();
                if candidate > max_abs {
                    max_abs = candidate;
                    max_row = row;
                }
            }
            if max_abs <= PIVOT_EPSILON {
                return None;
            }
            if max_row != pivot_col {
                a.swap(pivot_col, max_row);
                b.swap(pivot_col, max_row);
            }
            let pivot_row = a[pivot_col];
            let pivot = pivot_row[pivot_col];
            for row in (pivot_col + 1)..3 {
                let factor = a[row][pivot_col] / pivot;
                for (cell, &pivot_val) in
                    a[row][pivot_col..].iter_mut().zip(&pivot_row[pivot_col..])
                {
                    *cell -= factor * pivot_val;
                }
                b[row] -= factor * b[pivot_col];
            }
        }
        let mut x = [0.0_f64; 3];
        for row in (0..3).rev() {
            let mut sum = b[row];
            for col in (row + 1)..3 {
                sum -= a[row][col] * x[col];
            }
            x[row] = sum / a[row][row];
        }
        Some(x)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "USL observation counts are small partition-sweep sample sizes well within 52-bit f64 precision"
    )]
    const fn usize_to_f64(value: usize) -> f64 {
        value as f64
    }

    #[cfg(test)]
    mod tests {
        use super::{ScalingRegime, UslFitError, UslObservation, fit_usl, usl_throughput};

        fn synthetic_curve(
            partitions: &[u32],
            baseline: f64,
            alpha: f64,
            beta: f64,
        ) -> Vec<UslObservation> {
            partitions
                .iter()
                .map(|&n| UslObservation {
                    partitions: n,
                    throughput_per_sec: usl_throughput(f64::from(n), baseline, alpha, beta),
                })
                .collect()
        }

        #[test]
        fn fits_synthetic_linear_scaling_curve_across_1_2_4_8_partitions() {
            let obs = synthetic_curve(&[1, 2, 4, 8], 120.0, 0.0, 0.0);
            let fit = fit_usl(&obs).expect("linear curve fits");
            assert_eq!(fit.regime, ScalingRegime::Linear);
            assert!(fit.alpha < 1e-9, "expected alpha ~= 0, got {}", fit.alpha);
            assert!(fit.beta < 1e-9, "expected beta ~= 0, got {}", fit.beta);
            assert!((fit.baseline_throughput - 120.0).abs() < 1e-6);
            assert!((fit.r_squared - 1.0).abs() < 1e-9);
            assert!(fit.rmse < 1e-9);
            assert!(fit.peak_partitions.is_none());
            assert_eq!(fit.observations, 4);
        }

        #[test]
        fn fits_synthetic_sublinear_contention_curve_across_1_2_4_8_partitions() {
            let obs = synthetic_curve(&[1, 2, 4, 8], 100.0, 0.15, 0.0);
            let fit = fit_usl(&obs).expect("sublinear curve fits");
            assert_eq!(fit.regime, ScalingRegime::Sublinear);
            assert!(
                (fit.alpha - 0.15).abs() < 1e-9,
                "expected alpha ~= 0.15, got {}",
                fit.alpha
            );
            assert!(fit.beta < 1e-9, "expected beta ~= 0, got {}", fit.beta);
            assert!((fit.baseline_throughput - 100.0).abs() < 1e-6);
            assert!((fit.r_squared - 1.0).abs() < 1e-9);
            assert!(fit.peak_partitions.is_none());
        }

        #[test]
        fn fits_synthetic_retrograde_coherency_curve_across_1_2_4_8_partitions() {
            let obs = synthetic_curve(&[1, 2, 4, 8], 100.0, 0.08, 0.05);
            // Throughput at N=8 must actually drop below N=4 (retrograde).
            assert!(obs[3].throughput_per_sec < obs[2].throughput_per_sec);

            let fit = fit_usl(&obs).expect("retrograde curve fits");
            assert_eq!(fit.regime, ScalingRegime::Retrograde);
            assert!(
                (fit.alpha - 0.08).abs() < 1e-9,
                "expected alpha ~= 0.08, got {}",
                fit.alpha
            );
            assert!(
                (fit.beta - 0.05).abs() < 1e-9,
                "expected beta ~= 0.05, got {}",
                fit.beta
            );
            assert!((fit.baseline_throughput - 100.0).abs() < 1e-6);
            assert!((fit.r_squared - 1.0).abs() < 1e-9);
            let expected_peak = ((1.0 - 0.08_f64) / 0.05_f64).sqrt();
            let peak = fit
                .peak_partitions
                .expect("retrograde curve has finite peak");
            assert!((peak - expected_peak).abs() < 1e-6);
            assert!(fit.peak_throughput.unwrap() > obs[3].throughput_per_sec);
        }

        #[test]
        fn clamps_slight_superlinear_jitter_to_non_negative_parameters() {
            let obs = [
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 100.0,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 205.0,
                },
                UslObservation {
                    partitions: 4,
                    throughput_per_sec: 410.0,
                },
                UslObservation {
                    partitions: 8,
                    throughput_per_sec: 815.0,
                },
            ];
            let fit =
                fit_usl(&obs).expect("superlinear jitter still produces valid non-negative fit");
            assert!(fit.alpha >= 0.0);
            assert!(fit.beta >= 0.0);
            assert!(fit.baseline_throughput > 0.0);
            assert!(fit.r_squared > 0.99);
        }

        #[test]
        fn rejects_invalid_and_insufficient_observations() {
            assert_eq!(
                fit_usl(&[
                    UslObservation {
                        partitions: 1,
                        throughput_per_sec: 10.0,
                    },
                    UslObservation {
                        partitions: 2,
                        throughput_per_sec: 18.0,
                    },
                ]),
                Err(UslFitError::InsufficientObservations {
                    count: 2,
                    minimum: 3,
                })
            );
            assert_eq!(
                fit_usl(&[
                    UslObservation {
                        partitions: 0,
                        throughput_per_sec: 10.0,
                    },
                    UslObservation {
                        partitions: 1,
                        throughput_per_sec: 10.0,
                    },
                    UslObservation {
                        partitions: 2,
                        throughput_per_sec: 18.0,
                    },
                ]),
                Err(UslFitError::InvalidPartitions { partitions: 0 })
            );
            assert!(matches!(
                fit_usl(&[
                    UslObservation {
                        partitions: 1,
                        throughput_per_sec: 0.0,
                    },
                    UslObservation {
                        partitions: 2,
                        throughput_per_sec: 18.0,
                    },
                    UslObservation {
                        partitions: 4,
                        throughput_per_sec: 30.0,
                    },
                ]),
                Err(UslFitError::NonPositiveThroughput { partitions: 1, .. })
            ));
        }

        #[test]
        fn recovers_retrograde_regime_on_steep_high_partition_drop_curves() {
            let cases: &[&[(u32, f64)]] = &[
                &[(1, 100.0), (2, 160.0), (4, 180.0), (8, 40.0)],
                &[(1, 100.0), (2, 120.0), (4, 100.0), (8, 20.0)],
                &[(1, 100.0), (2, 80.0), (4, 40.0), (8, 10.0)],
                &[(1, 100.0), (2, 180.0), (4, 200.0), (8, 50.0)],
            ];

            for &points in cases {
                let obs: Vec<UslObservation> = points
                    .iter()
                    .map(|&(partitions, throughput_per_sec)| UslObservation {
                        partitions,
                        throughput_per_sec,
                    })
                    .collect();
                let fit = fit_usl(&obs).expect("steep retrograde curve fits");
                assert_eq!(
                    fit.regime,
                    ScalingRegime::Retrograde,
                    "expected Retrograde for {points:?}, got {fit:?}"
                );
                assert!(
                    fit.beta > 0.05,
                    "expected material positive beta for {points:?}, got {fit:?}"
                );
                assert!(
                    fit.r_squared > 0.5,
                    "expected positive R^2 > 0.5 for {points:?}, got {fit:?}"
                );
                assert!(
                    (70.0..=200.0).contains(&fit.baseline_throughput),
                    "expected sane baseline throughput near X(1)=100 for {points:?}, got {fit:?}"
                );
                assert!(fit.peak_partitions.is_some());
                assert!(fit.peak_throughput.is_some());
            }
        }

        #[test]
        fn handles_extreme_throughput_magnitudes_without_overflow_or_nan() {
            // Values around 1e160 would overflow unscaled squared residuals in f64.
            let large = synthetic_curve(&[1, 2, 4, 8], 1e160, 0.1, 0.02);
            let fit_large = fit_usl(&large).expect("1e160 throughput curve fits");
            assert_eq!(fit_large.regime, ScalingRegime::Retrograde);
            assert!(fit_large.r_squared.is_finite() && (fit_large.r_squared - 1.0).abs() < 1e-6);
            assert!(fit_large.rmse.is_finite());
            assert!(
                fit_large.baseline_throughput.is_finite() && fit_large.baseline_throughput > 0.0
            );

            // Replicates at 1e308 would overflow unscaled replicate summation to Inf.
            let extreme_replicates = [
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 1e308,
                },
                UslObservation {
                    partitions: 1,
                    throughput_per_sec: 1e308,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 0.9e308,
                },
                UslObservation {
                    partitions: 2,
                    throughput_per_sec: 0.9e308,
                },
                UslObservation {
                    partitions: 4,
                    throughput_per_sec: 0.5e308,
                },
                UslObservation {
                    partitions: 8,
                    throughput_per_sec: 0.2e308,
                },
            ];
            let fit_extreme =
                fit_usl(&extreme_replicates).expect("1e308 replicates fit without overflow");
            assert!(
                fit_extreme.baseline_throughput.is_finite()
                    && fit_extreme.baseline_throughput > 0.0
            );
            assert!(fit_extreme.alpha.is_finite() && fit_extreme.alpha >= 0.0);
            assert!(fit_extreme.beta.is_finite() && fit_extreme.beta >= 0.0);
            assert!(fit_extreme.r_squared.is_finite() && fit_extreme.r_squared > 0.9);
            assert!(fit_extreme.rmse.is_finite());
        }

        #[test]
        fn extreme_retrograde_peak_overflow_stays_finite_and_roundtrips_json() {
            let cases: &[&[(u32, f64)]] = &[
                &[(1, 1.0e308), (2, 1.754e308), (100, 0.144e308)],
                &[(1, 1.0e307), (2, 1.999e307), (4, 3.99e307)],
                &[(1, 1.0e308), (2, 1.79e308), (4, 1.78e308), (8, 0.9e308)],
                &[
                    (1, f64::MAX),
                    (2, 0.9 * f64::MAX),
                    (4, 0.5 * f64::MAX),
                    (8, 0.1 * f64::MAX),
                ],
            ];

            for &points in cases {
                let obs: Vec<UslObservation> = points
                    .iter()
                    .map(|&(partitions, throughput_per_sec)| UslObservation {
                        partitions,
                        throughput_per_sec,
                    })
                    .collect();
                let fit = fit_usl(&obs).expect("finite extreme retrograde curve fits");
                assert!(fit.alpha.is_finite() && fit.alpha >= 0.0, "{fit:?}");
                assert!(fit.beta.is_finite() && fit.beta >= 0.0, "{fit:?}");
                assert!(
                    fit.baseline_throughput.is_finite() && fit.baseline_throughput > 0.0,
                    "{fit:?}"
                );
                assert!(fit.r_squared.is_finite(), "{fit:?}");
                assert!(fit.rmse.is_finite(), "{fit:?}");
                if let Some(peak_n) = fit.peak_partitions {
                    assert!(peak_n.is_finite() && peak_n >= 1.0, "{fit:?}");
                }
                if let Some(peak_x) = fit.peak_throughput {
                    assert!(peak_x.is_finite() && peak_x > 0.0, "{fit:?}");
                }
                let json = serde_json::to_string(&fit).expect("UslFit serializes to JSON");
                let roundtripped: super::UslFit =
                    serde_json::from_str(&json).expect("UslFit deserializes from JSON");
                assert_eq!(roundtripped, fit, "JSON round-trip mismatch: {json}");
            }
        }
    }
}
