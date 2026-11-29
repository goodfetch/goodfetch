//! Daemon group Audit log Simulation under partitions, restarts and duplicate
//! deliveries (ADRs 0055 and 0060, issue 671).
//!
//! Three Group members (`lead`, `member-a`, `member-b`) run on `turmoil`:
//! each member records its own Audit log entries in a real SQLite [`AuditLog`]
//! (`lead` directly tagged `"lead"`, `member-a` and `member-b` locally then
//! forwarded over simulated TCP to `lead` using [`PeerAuditAppendParams`]).
//! `lead` appends every incoming entry through `audit`'s single writer, one
//! transaction per entry, tagged with the sending member and deduplicated by
//! `(member, member_sequence)`. Non-lead Group members also inject deliberate
//! duplicate retransmissions alongside partitions and crashes/restarts.
//!
//! Invariants judged on every run:
//! 1. Replicated-store registration: `STORE_AUDIT_LOG` is declared in
//!    [`ControlStateRegistry::with_defaults`] as [`ControlStateMode::SingleWriter`].
//! 2. Hash-chain integrity: `lead`'s Audit log verifies intact (`intact: true`).
//! 3. Completeness and exact-once delivery: every entry from all three members
//!    lands in `lead`'s Audit log tagged with its exact `group_member`, with
//!    zero lost entries and zero duplicates.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::audit::{AuditLog, MemberAppendOutcome, Origin};
use goodfetch_engine::control_state::{ControlStateRegistry, STORE_AUDIT_LOG};
use goodfetch_engine::home::Home;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::audit::{Actor, AuditEntry, SECRET_REFERENCE_USED};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::group::{
    ControlStateMode, LeadEpoch, PEER_PROTOCOL_VERSION, PeerAuditAppendParams,
    PeerAuditAppendResult, PeerAuditEntry,
};
use goodfetch_simulation::turmoil;
use goodfetch_simulation::{Fault, Host, Injection, Simulation};
use goodfetch_test_support::{
    FaultPlan, FaultPlanAction, FaultPlanGenerator, FaultPlanStep, ObservationLog, Operation,
    Record, Replay, TestEnv, check_determinism, proptest_config_for,
};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::ReferenceStateMachine;
use serde::Serialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

const SCENARIO: &str = "group_audit";
const GENERATOR_VERSION: u32 = 1;
const LEAD: &str = "lead";
const NON_LEAD_MEMBERS: [&str; 2] = ["member-a", "member-b"];
const MEMBERS: [&str; 3] = [LEAD, NON_LEAD_MEMBERS[0], NON_LEAD_MEMBERS[1]];
const OPERATOR: &str = "operator";
const PORT: u16 = 9559;
const ENTRIES_PER_MEMBER: u64 = 4;
const HEAL_ALL_AT: Duration = Duration::from_millis(1200);
const SETTLED: Duration = Duration::from_millis(2400);
const RPC_TIMEOUT: Duration = Duration::from_millis(80);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Seen {
    Recorded {
        member: String,
        event: u64,
    },
    AppendedAtLead {
        member: String,
        member_sequence: u64,
    },
    DuplicateSkipped {
        member: String,
        member_sequence: u64,
    },
    Settled {
        total_entries: usize,
    },
}

/// Persistent homes surviving simulated restarts for each Group member.
struct Homes {
    lead: TestEnv,
    members: BTreeMap<&'static str, TestEnv>,
    /// Tracks how many local events each non-lead Group member has emitted across restarts.
    emitted: BTreeMap<&'static str, u64>,
    /// Tracks whether each non-lead Group member already sent its deliberate duplicate retry.
    duplicated: BTreeMap<&'static str, bool>,
}

impl Homes {
    fn new() -> Self {
        let mut members = BTreeMap::new();
        let mut emitted = BTreeMap::new();
        let mut duplicated = BTreeMap::new();
        for member in NON_LEAD_MEMBERS {
            members.insert(member, TestEnv::in_memory());
            emitted.insert(member, 0);
            duplicated.insert(member, false);
        }
        Self {
            lead: TestEnv::in_memory(),
            members,
            emitted,
            duplicated,
        }
    }
}

type SharedHomes = Rc<RefCell<Homes>>;
type LogHandle = Rc<RefCell<ObservationLog<Seen>>>;

fn record_obs(log: &LogHandle, host: &str, seen: Seen) {
    let at_ms =
        u64::try_from(turmoil::sim_elapsed().unwrap_or_default().as_millis()).unwrap_or(u64::MAX);
    log.borrow_mut()
        .push(Record::new(host, Operation::Other(seen)).at(at_ms));
}

fn open_audit(env: &TestEnv, member: &str) -> Arc<AuditLog> {
    let audit = Arc::new(AuditLog::of(
        &Home::new(env.home().to_path_buf()),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    ));
    audit.set_group_member(Some(member.to_owned()));
    audit
}

fn to_peer_entry(entry: AuditEntry) -> PeerAuditEntry {
    PeerAuditEntry {
        member_sequence: entry.sequence,
        time: entry.time,
        kind: entry.kind,
        actor: entry.actor,
        surface: entry.surface,
        layer: entry.layer,
        run_id: entry.run_id,
        details: entry.details,
        chained: entry.chained,
    }
}

async fn run_lead(host: Host, homes: SharedHomes, log: LogHandle) -> turmoil::Result {
    let audit = {
        let homes = homes.borrow();
        open_audit(&homes.lead, LEAD)
    };

    // Emit the Lead Daemon's own Audit log entries tagged `"lead"`.
    let lead_audit = Arc::clone(&audit);
    let lead_log = Rc::clone(&log);
    let clock = *host.clock();
    #[expect(
        clippy::disallowed_methods,
        reason = "turmoil host tasks run inside turmoil's single-threaded LocalSet and are dropped when turmoil crashes the host"
    )]
    let emitter = tokio::task::spawn_local(async move {
        for event in 1..=ENTRIES_PER_MEMBER {
            let _ = lead_audit
                .record(
                    &Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                    },
                    &SECRET_REFERENCE_USED,
                    json!({ "member": LEAD, "event": event }),
                    clock.timestamp(),
                )
                .await;
            record_obs(
                &lead_log,
                LEAD,
                Seen::Recorded {
                    member: LEAD.to_owned(),
                    event,
                },
            );
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    });

    let listener =
        turmoil::net::TcpListener::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT)).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let audit = Arc::clone(&audit);
        let log = Rc::clone(&log);
        let _ = &emitter;
        #[expect(
            clippy::disallowed_methods,
            reason = "turmoil host connection tasks run inside turmoil's single-threaded LocalSet"
        )]
        tokio::task::spawn_local(handle_lead_connection(stream, audit, log));
    }
}

async fn handle_lead_connection(
    stream: turmoil::net::TcpStream,
    audit: Arc<AuditLog>,
    log: LogHandle,
) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let Ok(Some(line)) = lines.next_line().await else {
        return;
    };
    let Ok(params) = serde_json::from_str::<PeerAuditAppendParams>(&line) else {
        return;
    };
    let mut appended = 0_u64;
    let mut highest = 0_u64;
    for entry in params.entries {
        let member_seq = entry.member_sequence;
        match audit.record_from_member(params.member.clone(), entry).await {
            Ok(MemberAppendOutcome::Appended {
                highest_member_sequence,
                ..
            }) => {
                appended += 1;
                highest = highest.max(highest_member_sequence);
                record_obs(
                    &log,
                    LEAD,
                    Seen::AppendedAtLead {
                        member: params.member.clone(),
                        member_sequence: member_seq,
                    },
                );
            }
            Ok(MemberAppendOutcome::Duplicate {
                highest_member_sequence,
            }) => {
                highest = highest.max(highest_member_sequence);
                record_obs(
                    &log,
                    LEAD,
                    Seen::DuplicateSkipped {
                        member: params.member.clone(),
                        member_sequence: member_seq,
                    },
                );
            }
            Err(_) => return,
        }
    }
    let reply = PeerAuditAppendResult {
        protocol_version: PEER_PROTOCOL_VERSION,
        lead_epoch: params.lead_epoch,
        appended,
        highest_member_sequence: highest,
    };
    if let Ok(mut encoded) = serde_json::to_string(&reply) {
        encoded.push('\n');
        let _ = writer.write_all(encoded.as_bytes()).await;
        let _ = writer.flush().await;
    }
}

async fn send_to_lead(params: &PeerAuditAppendParams) -> Option<PeerAuditAppendResult> {
    let connect = tokio::time::timeout(RPC_TIMEOUT, turmoil::net::TcpStream::connect((LEAD, PORT)))
        .await
        .ok()?
        .ok()?;
    let (reader, mut writer) = connect.into_split();
    let mut encoded = serde_json::to_string(params).ok()?;
    encoded.push('\n');
    tokio::time::timeout(RPC_TIMEOUT, writer.write_all(encoded.as_bytes()))
        .await
        .ok()?
        .ok()?;
    let _ = writer.flush().await;
    let mut lines = BufReader::new(reader).lines();
    let reply = tokio::time::timeout(RPC_TIMEOUT, lines.next_line())
        .await
        .ok()?
        .ok()??;
    serde_json::from_str(&reply).ok()
}

async fn run_member(
    host: Host,
    member: &'static str,
    homes: SharedHomes,
    log: LogHandle,
) -> turmoil::Result {
    let audit = {
        let homes = homes.borrow();
        open_audit(homes.members.get(member).unwrap(), member)
    };
    let clock = *host.clock();
    let version = ProductVersion::parse("0.1.0").unwrap();
    let mut acked: u64 = 0;

    loop {
        // Emit next local event if this Group member has not yet emitted all of them.
        let next_event = {
            let mut homes = homes.borrow_mut();
            let count = homes.emitted.get_mut(member).unwrap();
            if *count < ENTRIES_PER_MEMBER {
                *count += 1;
                Some(*count)
            } else {
                None
            }
        };
        if let Some(event) = next_event {
            let _ = audit
                .record(
                    &Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                    },
                    &SECRET_REFERENCE_USED,
                    json!({ "member": member, "event": event }),
                    clock.timestamp(),
                )
                .await;
            record_obs(
                &log,
                member,
                Seen::Recorded {
                    member: member.to_owned(),
                    event,
                },
            );
        }

        // Send all unacknowledged local entries to the Lead Daemon.
        let pending = audit.entries_after(acked).unwrap_or_default();
        if !pending.is_empty() {
            let params = PeerAuditAppendParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: version.clone(),
                lead_epoch: LeadEpoch::new(1),
                member: member.to_owned(),
                entries: pending.into_iter().map(to_peer_entry).collect(),
            };
            if let Some(reply) = send_to_lead(&params).await {
                acked = acked.max(reply.highest_member_sequence);
                // Deliberately re-send the first entry once to prove Lead deduplication.
                let should_dup = {
                    let mut homes = homes.borrow_mut();
                    let flag = homes.duplicated.get_mut(member).unwrap();
                    if !*flag && acked >= 1 {
                        *flag = true;
                        true
                    } else {
                        false
                    }
                };
                if should_dup
                    && let Ok(first) = audit.entries_after(0)
                    && let Some(first_entry) = first.into_iter().next()
                {
                    let dup_params = PeerAuditAppendParams {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        product: Product::Collie,
                        product_version: version.clone(),
                        lead_epoch: LeadEpoch::new(1),
                        member: member.to_owned(),
                        entries: vec![to_peer_entry(first_entry)],
                    };
                    let _ = send_to_lead(&dup_params).await;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn verify_lead_audit(homes: &Homes, log: &LogHandle) -> Result<(), String> {
    let lead_audit = open_audit(&homes.lead, LEAD);
    let verified = lead_audit
        .verify()
        .map_err(|error| format!("lead audit verify failed: {error}"))?;
    if !verified.intact {
        return Err(format!(
            "lead Audit log chain is broken at {:?}",
            verified.first_broken
        ));
    }
    let exported = lead_audit
        .export()
        .map_err(|error| format!("lead audit export failed: {error}"))?;

    let mut seen: BTreeSet<(String, u64)> = BTreeSet::new();
    for item in &exported {
        let member =
            item.entry.group_member.clone().ok_or_else(|| {
                format!("entry {} is missing group_member tag", item.entry.sequence)
            })?;
        let details_member = item.entry.details["member"]
            .as_str()
            .ok_or_else(|| format!("entry {} missing details.member", item.entry.sequence))?;
        if member != details_member {
            return Err(format!(
                "entry {} tagged as {member} but originated from {details_member}",
                item.entry.sequence
            ));
        }
        let event = item.entry.details["event"]
            .as_u64()
            .ok_or_else(|| format!("entry {} missing details.event", item.entry.sequence))?;
        if !seen.insert((member.clone(), event)) {
            return Err(format!("duplicate Audit entry for ({member}, {event})"));
        }
    }

    let expected_total = MEMBERS.len() * usize::try_from(ENTRIES_PER_MEMBER).unwrap();
    if seen.len() != expected_total {
        return Err(format!(
            "expected {expected_total} distinct Audit entries across 3 members, found {}",
            seen.len()
        ));
    }
    for member in MEMBERS {
        for event in 1..=ENTRIES_PER_MEMBER {
            if !seen.contains(&(member.to_owned(), event)) {
                return Err(format!("missing Audit entry for ({member}, {event})"));
            }
        }
    }

    record_obs(
        log,
        OPERATOR,
        Seen::Settled {
            total_entries: exported.len(),
        },
    );
    Ok(())
}

fn run_group_audit(
    seed: u64,
    start: SystemTime,
    mut injections: Vec<Injection>,
) -> Result<ObservationLog<Seen>, String> {
    // Ensure all partitions heal and crashed Group members restart before settlement.
    for member in NON_LEAD_MEMBERS {
        injections.push(Injection {
            at: HEAL_ALL_AT,
            host: LEAD.to_owned(),
            fault: Fault::Heal {
                peer: member.to_owned(),
            },
        });
        injections.push(Injection {
            at: HEAL_ALL_AT,
            host: member.to_owned(),
            fault: Fault::Restart,
        });
    }

    let homes = Rc::new(RefCell::new(Homes::new()));
    let log: LogHandle = Rc::new(RefCell::new(ObservationLog::new()));
    let mut sim = Simulation::new(seed, start);

    {
        let homes = Rc::clone(&homes);
        let log = Rc::clone(&log);
        sim.host(LEAD, move |host| {
            run_lead(host, Rc::clone(&homes), Rc::clone(&log))
        });
    }
    for member in NON_LEAD_MEMBERS {
        let homes = Rc::clone(&homes);
        let log = Rc::clone(&log);
        sim.host(member, move |host| {
            run_member(host, member, Rc::clone(&homes), Rc::clone(&log))
        });
    }
    sim.client(OPERATOR, move |_host| async move {
        tokio::time::sleep(SETTLED).await;
        Ok(())
    });

    let outcome = sim
        .run_injecting(injections)
        .map_err(|error| error.to_string());
    drop(sim);
    outcome?;
    verify_lead_audit(&homes.borrow(), &log)?;
    let log = Rc::try_unwrap(log)
        .map_err(|_| "simulation still holds observation log".to_owned())?
        .into_inner();
    Ok(log)
}

/// The Audit log is registered with area 3's replicated-store registry as a
/// single-writer store at the Lead Daemon, and in area 3's Simulation three
/// members' entries land in the Lead Daemon's Audit log tagged with their
/// member with none lost or duplicated, deterministically from one seed.
///
/// Covers: story:4-73
#[test]
fn group_audit_simulation_delivers_all_three_members_tagged_without_loss_or_duplicates() {
    assert_eq!(
        ControlStateRegistry::with_defaults().mode(STORE_AUDIT_LOG),
        Some(ControlStateMode::SingleWriter),
        "Audit log must appear in area 3's replicated-store registry as SingleWriter"
    );

    let env = TestEnv::new();
    let seed = env.seed();
    let start = env.start_time();

    let checked = check_determinism([seed], |s| {
        let log = run_group_audit(s, start, Vec::new()).unwrap();
        Replay::new(&log, b"")
    });
    assert_eq!(
        checked,
        Ok(()),
        "group_audit simulation must be deterministic from its seed"
    );

    let first = run_group_audit(seed, start, Vec::new()).unwrap();

    let saw_dup_skipped = first.records().iter().any(|record| {
        matches!(
            record.operation,
            Operation::Other(Seen::DuplicateSkipped { .. })
        )
    });
    assert!(
        saw_dup_skipped,
        "expected deliberate duplicate retries to be skipped at the Lead Daemon"
    );
}

struct GroupAuditFaults;

impl ReferenceStateMachine for GroupAuditFaults {
    type State = u64;
    type Transition = FaultPlanStep;

    fn init_state() -> BoxedStrategy<u64> {
        Just(0).boxed()
    }

    fn transitions(now: &u64) -> BoxedStrategy<FaultPlanStep> {
        const PAIRS: [(&str, &str); 2] = [(LEAD, NON_LEAD_MEMBERS[0]), (LEAD, NON_LEAD_MEMBERS[1])];
        let now = *now;
        prop_oneof![
            (
                0..150_u64,
                prop::sample::select(NON_LEAD_MEMBERS.as_slice()),
                prop_oneof![Just(FaultPlanAction::Crash), Just(FaultPlanAction::Restart)],
            )
                .prop_map(move |(after, host, action)| FaultPlanStep {
                    at: now + after,
                    host: host.to_owned(),
                    action,
                }),
            (
                0..150_u64,
                prop::sample::select(PAIRS.as_slice()),
                prop::bool::ANY,
            )
                .prop_map(move |(after, (host, peer), partition)| FaultPlanStep {
                    at: now + after,
                    host: host.to_owned(),
                    action: if partition {
                        FaultPlanAction::Partition {
                            peer: peer.to_owned(),
                        }
                    } else {
                        FaultPlanAction::Heal {
                            peer: peer.to_owned(),
                        }
                    },
                }),
        ]
        .boxed()
    }

    fn apply(_now: u64, step: &FaultPlanStep) -> u64 {
        step.at
    }

    fn preconditions(now: &u64, step: &FaultPlanStep) -> bool {
        step.at >= *now
    }
}

fn generator(env: &TestEnv) -> FaultPlanGenerator {
    let committed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/it/simulation/fixtures/fault_plans")
        .join(SCENARIO);
    FaultPlanGenerator::new(env, SCENARIO, GENERATOR_VERSION)
        .with_committed_plans(&committed)
        .with_config(Config {
            failure_persistence: None,
            ..proptest_config_for(env.suite(), Simulation::fault_plan_seed(env.seed()))
        })
}

fn injections(plan: &FaultPlan) -> Result<Vec<Injection>, String> {
    plan.steps
        .iter()
        .map(|step| {
            let fault = match &step.action {
                FaultPlanAction::Crash => Fault::Crash,
                FaultPlanAction::Restart => Fault::Restart,
                FaultPlanAction::Partition { peer } => Fault::Partition { peer: peer.clone() },
                FaultPlanAction::Heal { peer } => Fault::Heal { peer: peer.clone() },
                other => return Err(format!("group_audit scenario injects no {other:?}")),
            };
            Ok(Injection {
                at: Duration::from_millis(step.at),
                host: step.host.clone(),
                fault,
            })
        })
        .collect()
}

/// Covers: story:4-73
#[test]
fn group_audit_partitions_and_restarts_fault_plans() {
    let env = TestEnv::new();
    let checked = generator(&env).check::<GroupAuditFaults, _>(1..8, |plan| {
        run_group_audit(plan.seed, env.start_time(), injections(plan)?).map(drop)
    });
    if let Err(failure) = checked {
        panic!("{failure}");
    }
}
