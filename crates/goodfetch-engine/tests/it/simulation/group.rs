//! Daemon group lead-epoch confirmation and fencing under partitions, crashes
//! and restarts (ADRs 0055 and 0060): three Group members on `turmoil` exchange
//! `hello` and `group.lead_epoch` through [`PeerLink`], durably recording the
//! highest lead epoch they have seen in [`LeadEpochs`] and tracking confirmation
//! through [`Leadership`].
//!
//! `member-a` leads at epoch 1; mid-run, the operator promotes `member-b` to
//! epoch 2. When `member-b` reaches a strict majority it confirms automatically
//! and fences a returning `member-a` at stale epoch 1; when partitions prevent
//! a majority, the operator stops `member-a` and confirms `member-b` with
//! `group lead --confirm`. Every single-writer action is judged by
//! [`one_lead`], and every transition `goodfetch::group` emits is validated by
//! TLC against `test-support/models/lead-epoch/TraceLeadEpoch.tla`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::group::{
    ControlProtection, ControlStateRegistry, ExchangeOutcome, LeadEpochs, Leadership, PeerLink,
    ProtectionRefusal, ReplicatedState, STORE_OPERATOR_POLICY, TARGET,
};
use goodfetch_engine::{Channel, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::group::{
    ControlStateSnapshot, HELLO, LEAD_EPOCH, LEAD_EPOCH_STALE, LeadEpoch, PEER_PROTOCOL_VERSION,
};
use goodfetch_simulation::turmoil;
use goodfetch_simulation::{Fault, Host, Injection, Simulation};
use goodfetch_test_support::{
    CapturedLog, FaultPlan, FaultPlanAction, FaultPlanGenerator, FaultPlanStep, ObservationLog,
    Operation, Record, Replay, TestEnv, check_determinism, model_trace, model_traces, one_lead,
    proptest_config_for,
};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::ReferenceStateMachine;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tracing_subscriber::layer::SubscriberExt as _;

/// The scenario's name, which `just simulate` takes.
const SCENARIO: &str = "group";
/// The version of its Fault plan generator.
const GENERATOR_VERSION: u32 = 1;
/// The model whose trace the scenario writes.
const MODEL: &str = "lead-epoch";
/// The three Group members on turmoil's network.
const MEMBERS: [&str; 3] = ["member-a", "member-b", "member-c"];
const OPERATOR: &str = "operator";
/// The simulated peer-link TCP port on each Group member.
const PORT: u16 = 9443;
/// When the operator promotes `member-b` to epoch 2.
const PROMOTE_AT: Duration = Duration::from_millis(450);
/// Drain window after stopping the former Lead Daemon so any `group.lead_epoch`
/// segment already written onto the wire arrives before epoch 2 starts or is
/// confirmed by operator. Strictly exceeds turmoil's default 100 ms
/// `max_message_latency`.
const IN_FLIGHT_DRAIN: Duration = Duration::from_millis(120);
/// When the operator confirms `member-a` stopped before promoting `member-b`
/// at [`PROMOTE_AT`] (ADR 0055: `group promote` runs only once the former Lead
/// Daemon is confirmed stopped).
const STOP_OLD_LEAD_AT: Duration = Duration::from_millis(330);
/// When the operator falls back to `group lead --confirm` if `member-b` still
/// cannot reach a majority under partitions or crashes.
const OPERATOR_CONFIRM_AT: Duration = Duration::from_millis(1200);
/// When the operator finishes and judges the Observation log.
const SETTLED: Duration = Duration::from_millis(2000);
/// Timeout on a single simulated peer RPC so partitioned links fail fast.
const RPC_TIMEOUT: Duration = Duration::from_millis(80);

/// Extra observations beside [`Operation::Lead`] for deterministic replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Seen {
    /// A Lead Daemon confirmed by majority or `group lead --confirm`.
    Confirmed { epoch: u64, by_operator: bool },
    /// A Lead Daemon was fenced off by a higher lead epoch.
    Fenced { epoch: u64, higher: u64 },
}

/// Durable per-member state that survives crashes and restarts.
#[derive(Debug)]
struct Disk {
    highest: LeadEpoch,
    configured_lead: Option<LeadEpoch>,
}

type Disks = Rc<RefCell<BTreeMap<&'static str, Disk>>>;
type Live = Rc<RefCell<BTreeMap<&'static str, Rc<RefCell<Leadership>>>>>;
type Log = Rc<RefCell<ObservationLog<Seen>>>;

/// Removes a crashed host's live [`Leadership`] handle on drop so the operator
/// never confirms a down Daemon.
struct LiveGuard {
    live: Live,
    name: &'static str,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.live.borrow_mut().remove(self.name);
    }
}

/// One run of the scenario: its Observation log and its `goodfetch::group`
/// model trace.
struct GroupRun {
    log: ObservationLog<Seen>,
    trace: Vec<u8>,
}

/// Shared simulation state: durable disks, live handles, and the Observation log.
#[derive(Clone)]
struct World {
    start: SystemTime,
    disks: Disks,
    live: Live,
    log: Log,
}

impl World {
    fn new(start: SystemTime) -> Self {
        let mut disks = BTreeMap::new();
        for name in MEMBERS {
            disks.insert(
                name,
                Disk {
                    highest: LeadEpoch::new(1),
                    configured_lead: (name == MEMBERS[0]).then_some(LeadEpoch::new(1)),
                },
            );
        }
        Self {
            start,
            disks: Rc::new(RefCell::new(disks)),
            live: Rc::default(),
            log: Rc::new(RefCell::new(ObservationLog::new())),
        }
    }

    fn elapsed_ms(&self, clock: Clock) -> u64 {
        let at = clock.wall().duration_since(self.start).unwrap_or_default();
        u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
    }

    fn record_lead(&self, clock: Clock, leader: &str, epoch: LeadEpoch) {
        self.log.borrow_mut().push(
            Record::new(leader, Operation::Lead { epoch: epoch.get() }).at(self.elapsed_ms(clock)),
        );
    }

    fn record_seen(&self, clock: Clock, who: &str, seen: Seen) {
        self.log
            .borrow_mut()
            .push(Record::new(who, Operation::Other(seen)).at(self.elapsed_ms(clock)));
    }
}

fn leader_of(epoch: LeadEpoch) -> Option<&'static str> {
    match epoch.get() {
        1 => Some(MEMBERS[0]),
        2 => Some(MEMBERS[1]),
        _ => None,
    }
}

fn collie_identity() -> Identity {
    Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.4.0").unwrap(),
        channel: Channel::Homebrew,
    }
}

fn all_member_names() -> Vec<String> {
    MEMBERS.iter().map(|name| (*name).to_owned()).collect()
}

/// Runs the scenario from `seed` with `injections`, verifying [`one_lead`].
fn group(seed: u64, start: SystemTime, injections: Vec<Injection>) -> Result<GroupRun, String> {
    let world = World::new(start);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut simulation = Simulation::new(seed, start);
        for name in MEMBERS {
            let world = world.clone();
            simulation.host(name, move |host| member(host, name, world.clone()));
        }
        let operator = world.clone();
        simulation.client(OPERATOR, move |host| operate(host, operator));
        simulation
            .run_injecting(injections)
            .map_err(|error| error.to_string())
    });
    outcome?;
    let Ok(log) = Rc::try_unwrap(world.log) else {
        panic!("the hosts are done with the log");
    };
    let log = log.into_inner();
    if let Err(violation) = one_lead(&log) {
        return Err(format!("one_lead violated: {violation:?}"));
    }
    Ok(GroupRun {
        log,
        trace: captured.written(),
    })
}

/// One boot of a Group member: serves incoming peer links through [`PeerLink`]
/// and, when configured as Lead Daemon, exchanges epochs with peers to confirm
/// by majority before performing peer-checked single-writer actions.
async fn member(mut host: Host, name: &'static str, world: World) -> turmoil::Result {
    let (highest, configured) = {
        let mut disks = world.disks.borrow_mut();
        let disk = disks.get_mut(name).unwrap();
        if let Some(lead) = disk.configured_lead
            && lead > disk.highest
        {
            disk.highest = lead;
        }
        (disk.highest, disk.configured_lead)
    };
    let epochs = Rc::new(RefCell::new(LeadEpochs::for_member(name, highest)));
    let leadership = Rc::new(RefCell::new(match configured {
        Some(epoch) if highest > epoch => Leadership::fenced(name, epoch, highest),
        Some(epoch) => Leadership::starting(name, epoch, all_member_names()),
        None => Leadership::not_lead(name),
    }));
    world.live.borrow_mut().insert(name, Rc::clone(&leadership));
    let _guard = LiveGuard {
        live: Rc::clone(&world.live),
        name,
    };

    let listener =
        turmoil::net::TcpListener::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT)).await?;
    let serve_epochs = Rc::clone(&epochs);
    let serve_leadership = Rc::clone(&leadership);
    let serve_world = world.clone();
    let clock = *host.clock();
    #[expect(
        clippy::disallowed_methods,
        reason = "turmoil host tasks run inside turmoil's single-threaded LocalSet and are dropped when turmoil crashes the host"
    )]
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let epochs = Rc::clone(&serve_epochs);
            let leadership = Rc::clone(&serve_leadership);
            let world = serve_world.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "turmoil host connection tasks run inside turmoil's single-threaded LocalSet"
            )]
            tokio::task::spawn_local(async move {
                serve_peer(stream, name, epochs, leadership, world, clock).await;
            });
        }
    });

    let mut state = MemberLoop {
        name,
        clock,
        configured,
        announced_confirmed: false,
        announced_fenced: false,
        epochs,
        leadership,
        world,
    };
    loop {
        let pause = 25 + host.entropy().next_u64() % 20;
        tokio::time::sleep(Duration::from_millis(pause)).await;
        state.tick().await;
    }
}

struct MemberLoop {
    name: &'static str,
    clock: Clock,
    configured: Option<LeadEpoch>,
    announced_confirmed: bool,
    announced_fenced: bool,
    epochs: Rc<RefCell<LeadEpochs>>,
    leadership: Rc<RefCell<Leadership>>,
    world: World,
}

impl MemberLoop {
    async fn tick(&mut self) {
        let latest_configured = self.world.disks.borrow()[self.name].configured_lead;
        if latest_configured != self.configured {
            self.configured = latest_configured;
            self.announced_confirmed = false;
            self.announced_fenced = false;
            match self.configured {
                Some(epoch) => {
                    let mut disks = self.world.disks.borrow_mut();
                    let disk = disks.get_mut(self.name).unwrap();
                    if epoch > disk.highest {
                        disk.highest = epoch;
                    }
                    *self.epochs.borrow_mut() = LeadEpochs::for_member(self.name, disk.highest);
                    *self.leadership.borrow_mut() = if disk.highest > epoch {
                        Leadership::fenced(self.name, epoch, disk.highest)
                    } else {
                        Leadership::starting(self.name, epoch, all_member_names())
                    };
                }
                None => {
                    *self.leadership.borrow_mut() = Leadership::not_lead(self.name);
                }
            }
        }

        let Some(lead_epoch) = self.configured else {
            return;
        };

        let unconfirmed = self.leadership.borrow().unconfirmed_peers();
        for peer in unconfirmed {
            if !self.leadership.borrow().is_unconfirmed() {
                break;
            }
            if let Some(reply) = send_hello(&peer, lead_epoch).await {
                handle_peer_reply(
                    self.clock,
                    self.name,
                    &peer,
                    lead_epoch,
                    &reply,
                    &self.epochs,
                    &self.leadership,
                    &self.world,
                    &mut self.announced_fenced,
                );
            }
        }

        let status = self.leadership.borrow().status();
        if let Ok(snapshot) = status
            && snapshot.confirmed
        {
            if !self.announced_confirmed {
                self.announced_confirmed = true;
                self.world.record_seen(
                    self.clock,
                    self.name,
                    Seen::Confirmed {
                        epoch: snapshot.lead_epoch.get(),
                        by_operator: snapshot.confirmed_by_operator,
                    },
                );
                if !snapshot.confirmed_by_operator && snapshot.lead_epoch == LeadEpoch::new(2) {
                    // Once epoch 2 is confirmed on a strict majority, ADR 0055
                    // guarantees that a former Lead Daemon returning with its
                    // stale epoch-1 lead configuration cannot confirm and is
                    // fenced off.
                    self.world
                        .disks
                        .borrow_mut()
                        .get_mut(MEMBERS[0])
                        .unwrap()
                        .configured_lead = Some(LeadEpoch::new(1));
                }
            }
            if snapshot.confirmed_by_operator {
                self.world
                    .record_lead(self.clock, self.name, snapshot.lead_epoch);
            } else {
                for peer in MEMBERS {
                    if peer == self.name {
                        continue;
                    }
                    if self.leadership.borrow().can_act().is_err() {
                        break;
                    }
                    if let Some(reply) =
                        send_lead_epoch(peer, snapshot.lead_epoch, &self.leadership).await
                    {
                        handle_peer_reply(
                            self.clock,
                            self.name,
                            peer,
                            snapshot.lead_epoch,
                            &reply,
                            &self.epochs,
                            &self.leadership,
                            &self.world,
                            &mut self.announced_fenced,
                        );
                        if self.leadership.borrow().can_act().is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Handles one incoming peer TCP stream with [`PeerLink::accepting`], updating
/// durable `highest` whenever [`LeadEpochs::admit`] raises it and recording the
/// linearization point of accepted `group.lead_epoch` actions.
async fn serve_peer(
    stream: turmoil::net::TcpStream,
    name: &'static str,
    epochs: Rc<RefCell<LeadEpochs>>,
    leadership: Rc<RefCell<Leadership>>,
    world: World,
    clock: Clock,
) {
    let mut link = PeerLink::accepting(collie_identity());
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut frame = Vec::new();
    while let Ok(read) = reader.read_until(b'\n', &mut frame).await {
        if read == 0 {
            break;
        }
        let parsed: Option<Value> = serde_json::from_slice(&frame).ok();
        let is_action = parsed
            .as_ref()
            .and_then(|v| v.get("method").and_then(Value::as_str))
            == Some(LEAD_EPOCH);
        let action_epoch = parsed
            .as_ref()
            .and_then(|v| v.pointer("/params/lead_epoch").and_then(Value::as_u64))
            .map(LeadEpoch::new);

        let answer = {
            let mut guard = epochs.borrow_mut();
            let before = guard.highest();
            let answer = link.receive(&mut guard, std::mem::take(&mut frame));
            let after = guard.highest();
            if after > before {
                world.disks.borrow_mut().get_mut(name).unwrap().highest = after;
                leadership.borrow_mut().fence_if_higher(after);
            }
            answer
        };

        // Record the linearization point of an accepted single-writer action
        // while this peer still holds `highest == action_epoch`.
        if is_action
            && let (Some(epoch), Some(reply_bytes)) = (action_epoch, &answer.reply)
            && let Ok(reply_json) = serde_json::from_slice::<Value>(reply_bytes)
            && reply_json.get("result").is_some()
            && let Some(leader) = leader_of(epoch)
        {
            world.record_lead(clock, leader, epoch);
        }

        if let Some(reply) = answer.reply
            && write_half.write_all(&reply).await.is_err()
        {
            break;
        }
        if answer.close {
            break;
        }
    }
}

/// Applies one peer JSON-RPC reply to this Lead Daemon's [`LeadEpochs`] and
/// [`Leadership`].
#[expect(
    clippy::too_many_arguments,
    reason = "local simulation helper wiring host state, peer reply and observation log"
)]
fn handle_peer_reply(
    clock: Clock,
    name: &'static str,
    peer: &str,
    lead_epoch: LeadEpoch,
    reply: &Value,
    epochs: &Rc<RefCell<LeadEpochs>>,
    leadership: &Rc<RefCell<Leadership>>,
    world: &World,
    announced_fenced: &mut bool,
) {
    if let Some(peer_epoch) = reply
        .pointer("/result/lead_epoch")
        .and_then(Value::as_u64)
        .map(LeadEpoch::new)
    {
        if peer_epoch > lead_epoch {
            let _ = epochs.borrow_mut().admit(peer_epoch);
            let highest = epochs.borrow().highest();
            world.disks.borrow_mut().get_mut(name).unwrap().highest = highest;
        }
        if let ExchangeOutcome::Fenced(higher) = leadership
            .borrow_mut()
            .record_peer_exchange(peer, peer_epoch)
            && !*announced_fenced
        {
            *announced_fenced = true;
            world.record_seen(
                clock,
                name,
                Seen::Fenced {
                    epoch: lead_epoch.get(),
                    higher: higher.get(),
                },
            );
        }
    } else if reply.pointer("/error/code").and_then(Value::as_str) == Some(LEAD_EPOCH_STALE.name) {
        let higher = reply
            .pointer("/error/details/highest_lead_epoch")
            .and_then(Value::as_u64)
            .map_or_else(|| LeadEpoch::new(lead_epoch.get() + 1), LeadEpoch::new);
        let _ = epochs.borrow_mut().admit(higher);
        let highest = epochs.borrow().highest();
        world.disks.borrow_mut().get_mut(name).unwrap().highest = highest;
        if let ExchangeOutcome::Fenced(higher) =
            leadership.borrow_mut().record_peer_exchange(peer, higher)
            && !*announced_fenced
        {
            *announced_fenced = true;
            world.record_seen(
                clock,
                name,
                Seen::Fenced {
                    epoch: lead_epoch.get(),
                    higher: higher.get(),
                },
            );
        }
    }
}

/// Sends one `hello` line to `peer` over `turmoil::net::TcpStream`.
async fn send_hello(peer: &str, lead_epoch: LeadEpoch) -> Option<Value> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": HELLO,
        "params": {
            "protocol_version": PEER_PROTOCOL_VERSION,
            "product": Product::Collie,
            "product_version": "0.4.0",
            "lead_epoch": lead_epoch.get(),
        },
    });
    send_one_round(peer, &[request], None).await
}

/// Opens a peer link with `hello`, then sends one `group.lead_epoch` line
/// only while `leadership` can still act at `lead_epoch`.
async fn send_lead_epoch(
    peer: &str,
    lead_epoch: LeadEpoch,
    leadership: &Rc<RefCell<Leadership>>,
) -> Option<Value> {
    let hello = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": HELLO,
        "params": {
            "protocol_version": PEER_PROTOCOL_VERSION,
            "product": Product::Collie,
            "product_version": "0.4.0",
            "lead_epoch": lead_epoch.get(),
        },
    });
    let action = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": LEAD_EPOCH,
        "params": {
            "lead_epoch": lead_epoch.get(),
        },
    });
    send_one_round(peer, &[hello, action], Some((leadership, lead_epoch))).await
}

async fn send_one_round(
    peer: &str,
    requests: &[Value],
    require_lead: Option<(&Rc<RefCell<Leadership>>, LeadEpoch)>,
) -> Option<Value> {
    tokio::time::timeout(RPC_TIMEOUT, async move {
        let stream = turmoil::net::TcpStream::connect((peer, PORT)).await.ok()?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut last_reply = None;
        for request in requests {
            if let Some((leadership, epoch)) = require_lead
                && leadership.borrow().can_act() != Ok(epoch)
            {
                return last_reply;
            }
            let mut bytes = serde_json::to_vec(request).ok()?;
            bytes.push(b'\n');
            write_half.write_all(&bytes).await.ok()?;
            let mut line = Vec::new();
            let read = reader.read_until(b'\n', &mut line).await.ok()?;
            if read == 0 {
                return last_reply;
            }
            let reply: Value = serde_json::from_slice(&line).ok()?;
            let has_error = reply.get("error").is_some();
            last_reply = Some(reply);
            if has_error {
                break;
            }
        }
        last_reply
    })
    .await
    .ok()?
}

/// Stops `member` from leading (both its durable lead configuration and any
/// live [`Leadership`] handle) so no further single-writer RPCs are sent.
fn stop_lead(world: &World, member: &'static str) {
    world
        .disks
        .borrow_mut()
        .get_mut(member)
        .unwrap()
        .configured_lead = None;
    if let Some(old_lead) = world.live.borrow().get(member).cloned() {
        *old_lead.borrow_mut() = Leadership::not_lead(member);
    }
}

/// The operator: confirms `member-a` stopped before promoting `member-b` to
/// epoch 2 mid-run (ADR 0055), falls back to `group lead --confirm` if
/// partitions block majority confirmation, and waits until the group settles.
async fn operate(host: Host, world: World) -> turmoil::Result {
    tokio::time::sleep(STOP_OLD_LEAD_AT).await;
    // ADR 0055: `group promote` runs only once the former Lead Daemon is
    // confirmed stopped. Drain any epoch-1 `group.lead_epoch` already on the
    // wire before promoting `member-b` to epoch 2. Once `member-b` confirms
    // epoch 2 by majority, `member-a`'s stale epoch-1 lead configuration is
    // restored so majority confirmation + peer-link fencing are exercised
    // against a returning former Lead Daemon under partitions and restarts.
    stop_lead(&world, MEMBERS[0]);
    tokio::time::sleep(PROMOTE_AT.saturating_sub(STOP_OLD_LEAD_AT)).await;
    world
        .disks
        .borrow_mut()
        .get_mut(MEMBERS[1])
        .unwrap()
        .configured_lead = Some(LeadEpoch::new(2));

    tokio::time::sleep(OPERATOR_CONFIRM_AT.saturating_sub(PROMOTE_AT)).await;
    // If member-b is alive and still unconfirmed (e.g. partitioned from both
    // peers), keep member-a stopped per ADR 0055's `--confirm` contract, drain
    // any in-flight RPCs, and confirm member-b by operator.
    let needs_operator_confirm = world
        .live
        .borrow()
        .get(MEMBERS[1])
        .is_some_and(|lead| lead.borrow().is_unconfirmed());
    let remaining = if needs_operator_confirm {
        stop_lead(&world, MEMBERS[0]);
        tokio::time::sleep(IN_FLIGHT_DRAIN).await;
        if let Some(new_lead) = world.live.borrow().get(MEMBERS[1]).cloned()
            && let Ok(snapshot) = new_lead.borrow_mut().confirm_by_operator()
        {
            world.record_seen(
                *host.clock(),
                MEMBERS[1],
                Seen::Confirmed {
                    epoch: snapshot.lead_epoch.get(),
                    by_operator: snapshot.confirmed_by_operator,
                },
            );
        }
        SETTLED
            .saturating_sub(OPERATOR_CONFIRM_AT)
            .saturating_sub(IN_FLIGHT_DRAIN)
    } else {
        SETTLED.saturating_sub(OPERATOR_CONFIRM_AT)
    };

    tokio::time::sleep(remaining).await;
    Ok(())
}

/// Faults the seed draws: partitions, heals, crashes and restarts across the
/// three Group members.
fn drawn_faults(seed: u64) -> Vec<Injection> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test draws its Simulation's faults from its seed (ADR 0060)"
    )]
    let mut entropy = Entropy::seeded(seed);
    let mut injections = Vec::new();
    let pairs = [
        (MEMBERS[0], MEMBERS[1]),
        (MEMBERS[0], MEMBERS[2]),
        (MEMBERS[1], MEMBERS[2]),
    ];
    for (left, right) in pairs {
        if entropy.next_u64().is_multiple_of(2) {
            let cut = Duration::from_millis(100 + entropy.next_u64() % 600);
            injections.push(Injection {
                at: cut,
                host: left.to_owned(),
                fault: Fault::Partition {
                    peer: right.to_owned(),
                },
            });
            if entropy.next_u64().is_multiple_of(2) {
                injections.push(Injection {
                    at: cut + Duration::from_millis(200 + entropy.next_u64() % 400),
                    host: left.to_owned(),
                    fault: Fault::Heal {
                        peer: right.to_owned(),
                    },
                });
            }
        }
    }
    for member in MEMBERS {
        if entropy.next_u64().is_multiple_of(2) {
            let crash = Duration::from_millis(150 + entropy.next_u64() % 700);
            injections.push(Injection {
                at: crash,
                host: member.to_owned(),
                fault: Fault::Crash,
            });
            injections.push(Injection {
                at: crash + Duration::from_millis(150 + entropy.next_u64() % 300),
                host: member.to_owned(),
                fault: Fault::Restart,
            });
        }
    }
    injections
}

fn group_of_seed(seed: u64, env: &TestEnv) -> GroupRun {
    group(seed, env.start_time(), drawn_faults(seed))
        .unwrap_or_else(|error| panic!("the group scenario of seed {seed} failed: {error}"))
}

fn seeds(env: &TestEnv) -> Vec<u64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test draws its Simulations' seeds from its own (ADR 0060)"
    )]
    let mut entropy = Entropy::seeded(env.seed());
    (0..4).map(|_| entropy.next_u64()).collect()
}

/// Covers: story:3-106, story:3-108
#[test]
fn the_same_seed_gives_the_same_observation_log_and_model_trace() {
    let env = TestEnv::new();

    let checked = check_determinism(seeds(&env), |seed| {
        let run = group_of_seed(seed, &env);
        Replay::new(&run.log, &run.trace)
    });

    assert_eq!(checked, Ok(()));
}

/// The trace `just simulation` validates against the lead-epoch model: the
/// seed's run, kept in `GOODFETCH_MODEL_TRACES` when it names a folder.
///
/// Covers: story:3-106, story:3-108
#[test]
fn the_run_of_the_seed_writes_its_lead_epoch_trace() {
    let env = TestEnv::new();

    let run = group_of_seed(env.seed(), &env);

    let trace = String::from_utf8(run.trace).unwrap();
    let transitions: Vec<String> = trace
        .lines()
        .map(|line| {
            let line: Value = serde_json::from_str(line).unwrap();
            line["transition"].as_str().unwrap().to_owned()
        })
        .collect();
    assert!(
        transitions
            .iter()
            .any(|transition| transition == "confirm_majority" || transition == "confirm_operator"),
        "a Lead Daemon confirms by majority or operator: {trace}"
    );
    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!("{SCENARIO}-seed-{}.ndjson", env.seed()),
            &trace,
        );
    }
}

/// Explicit scenario: when partitions isolate `member-b` from both peers,
/// `group lead --confirm` confirms epoch 2 and `one_lead` still holds.
///
/// Covers: story:3-106, story:3-108
#[test]
fn operator_confirm_lets_a_partitioned_lead_act_without_violating_one_lead() {
    let env = TestEnv::new();
    let injections = vec![
        Injection {
            at: Duration::from_millis(300),
            host: MEMBERS[1].to_owned(),
            fault: Fault::Partition {
                peer: MEMBERS[0].to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(300),
            host: MEMBERS[1].to_owned(),
            fault: Fault::Partition {
                peer: MEMBERS[2].to_owned(),
            },
        },
    ];

    let run = group(env.seed(), env.start_time(), injections).unwrap();
    let trace = String::from_utf8(run.trace).unwrap();
    assert!(
        trace.contains("\"transition\":\"confirm_operator\""),
        "expected operator confirmation under total partition: {trace}"
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test's own thread writes the trace once its Simulation has ended"
)]
fn keep(folder: &Path, name: &str, trace: &str) {
    std::fs::create_dir_all(folder).unwrap();
    std::fs::write(folder.join(name), trace).unwrap();
}

/// Partitions, heals, crashes and restarts of the three Group members, each at
/// or after the one before.
struct GroupFaults;

impl ReferenceStateMachine for GroupFaults {
    /// The simulated moment of the last step, in milliseconds.
    type State = u64;
    type Transition = FaultPlanStep;

    fn init_state() -> BoxedStrategy<u64> {
        Just(0).boxed()
    }

    fn transitions(now: &u64) -> BoxedStrategy<FaultPlanStep> {
        const PAIRS: [(&str, &str); 3] = [
            (MEMBERS[0], MEMBERS[1]),
            (MEMBERS[0], MEMBERS[2]),
            (MEMBERS[1], MEMBERS[2]),
        ];
        let now = *now;
        prop_oneof![
            (
                0..150_u64,
                prop::sample::select(MEMBERS.as_slice()),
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
                other => return Err(format!("the group scenario injects no {other:?}")),
            };
            Ok(Injection {
                at: Duration::from_millis(step.at),
                host: step.host.clone(),
                fault,
            })
        })
        .collect()
}

/// Covers: story:3-106, story:3-108
#[test]
fn group_partitions_and_restarts_fault_plans() {
    let env = TestEnv::new();

    let checked = generator(&env).check::<GroupFaults, _>(1..8, |plan| {
        group(plan.seed, env.start_time(), injections(plan)?).map(drop)
    });

    if let Err(failure) = checked {
        panic!("{failure}");
    }
}

/// Simulation test of ADR 0055's VM path (issue 246): promotion from a Group
/// backup, demotion, a membership change gated on previous-membership majority,
/// and a returning former Lead Daemon fenced off across the membership change,
/// judged by BOTH `one_lead` AND the Usage ledger Limits invariant, with its
/// `goodfetch::group` trace checked for `promote`, `demote`, `add_member` and
/// `fence`.
///
/// Covers: story:3-113
#[test]
fn vm_promotion_demotion_and_returning_lead_across_membership_change_hold_one_lead_and_limits() {
    use goodfetch_engine::group::LeadRefusal;
    use goodfetch_engine::ledger::{Holder, Ledger, SliceSizing};
    use goodfetch_protocol::run::{LimitScope, LimitSetter, Period, PeriodLength};
    use goodfetch_protocol::usage::{Limit, REQUESTS};
    use jiff::Timestamp;

    const LIMIT_AMOUNT: u64 = 20;

    let env = TestEnv::new();
    let start_ts = Timestamp::try_from(env.start_time()).unwrap();
    let scope = LimitScope {
        kind: "daemon".to_owned(),
        id: "0.4".to_owned(),
    };

    let ledger_a = Ledger::at(env.folder().join("lead-a-usage.sqlite"), None);
    ledger_a
        .add_limit(
            &Limit {
                scope: scope.clone(),
                usage_kind: REQUESTS.to_owned(),
                currency: None,
                period: Some(Period {
                    every: PeriodLength::Day,
                    time_zone: "UTC".to_owned(),
                }),
                amount: LIMIT_AMOUNT,
                must_understand: true,
                set_by: LimitSetter::Person,
            },
            start_ts,
        )
        .unwrap();

    let stored = ledger_a
        .non_redirect_limits()
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let mut obs = ObservationLog::<Seen>::new();
    let mut completed_charges = 0_u64;

    let ledger_b = Ledger::at(env.folder().join("lead-b-usage.sqlite"), None);
    let run_folder_a = env.folder().join("run-a");
    let run_folder_b = env.folder().join("run-b");

    tracing::subscriber::with_default(subscriber, || {
        // 1. Epoch 1: member-a leads `{member-a, member-b, member-c}` and grants
        //    a slice of 8 requests before being backed up and demoted.
        let mut epochs_a = LeadEpochs::for_member("member-a", LeadEpoch::new(1));
        let mut epochs_b = LeadEpochs::for_member("member-b", LeadEpoch::new(1));
        let mut epochs_c = LeadEpochs::for_member("member-c", LeadEpoch::new(1));
        let mut lead_a = Leadership::starting("member-a", LeadEpoch::new(1), all_member_names());
        assert_eq!(
            lead_a.record_peer_exchange("member-b", LeadEpoch::new(1)),
            ExchangeOutcome::Confirmed
        );
        obs.push(Record::new("member-a", Operation::Lead { epoch: 1 }).at(10));

        let (taken_1, _) = ledger_a
            .take_slice_direct_with_thresholds(
                &stored,
                &Holder {
                    run_id: "run-a".to_owned(),
                    epoch: 1,
                    folder: run_folder_a,
                },
                start_ts,
                SliceSizing {
                    minimum: 8,
                    share: 1,
                },
                8,
                &[],
            )
            .unwrap();
        let granted_1 = taken_1.unwrap().size;
        assert!(granted_1 <= LIMIT_AMOUNT);
        completed_charges += granted_1;

        // Take a consistent Group backup snapshot of the Usage ledger.
        let backup_ledger = ledger_a.snapshot_for_backup().unwrap();

        // 2. Operator demotes member-a (`group demote`), and promotes member-b
        //    from the Group backup at epoch 2 (`group promote --from-backup`).
        assert!(lead_a.demote());
        let mut lead_b = Leadership::promoted("member-b", LeadEpoch::new(2), all_member_names());
        epochs_b = LeadEpochs::for_member("member-b", LeadEpoch::new(2));
        assert_eq!(epochs_b.highest(), LeadEpoch::new(2));
        ledger_b.restore_from_backup(&backup_ledger).unwrap();

        // 3. Before a majority of previous members `{member-a, member-b, member-c}`
        //    records epoch 2, member-b cannot change membership even if hand-confirmed.
        lead_b.confirm_by_operator().unwrap();
        assert!(matches!(
            lead_b.can_change_membership(),
            Err(LeadRefusal::MembershipBlocked { .. })
        ));

        // 4. member-c receives epoch 2 and acknowledges: now 2/3 of previous
        //    membership has recorded epoch 2, unblocking membership changes!
        epochs_c.admit(LeadEpoch::new(2)).unwrap();
        lead_b.record_peer_exchange("member-c", LeadEpoch::new(2));
        assert_eq!(lead_b.can_change_membership().unwrap(), LeadEpoch::new(2));
        lead_b.on_member_added("member-d".to_owned());
        obs.push(Record::new("member-b", Operation::Lead { epoch: 2 }).at(50));

        // 5. Promoted member-b grants remaining capacity without exceeding LIMIT_AMOUNT.
        let remaining = LIMIT_AMOUNT - granted_1;
        let (taken_2, _) = ledger_b
            .take_slice_direct_with_thresholds(
                &stored,
                &Holder {
                    run_id: "run-b".to_owned(),
                    epoch: 1,
                    folder: run_folder_b,
                },
                start_ts,
                SliceSizing {
                    minimum: remaining,
                    share: 1,
                },
                remaining,
                &[],
            )
            .unwrap();
        if let Some(s) = taken_2 {
            completed_charges += s.size;
        }
        // Further request past LIMIT_AMOUNT is refused (Limit invariant!).
        let (over, _) = ledger_b
            .take_slice_direct_with_thresholds(
                &stored,
                &Holder {
                    run_id: "run-over".to_owned(),
                    epoch: 1,
                    folder: env.folder().join("run-over"),
                },
                start_ts,
                SliceSizing {
                    minimum: 1,
                    share: 1,
                },
                1,
                &[],
            )
            .unwrap();
        assert!(over.is_none(), "promoted Lead Daemon must not exceed Limit");

        // 6. Returning former Lead Daemon member-a restarts with stale epoch 1
        //    and contacts member-c (which holds epoch 2): refused and fenced!
        let mut restarting_a =
            Leadership::starting("member-a", LeadEpoch::new(1), all_member_names());
        assert_eq!(
            epochs_c
                .admit(LeadEpoch::new(1))
                .unwrap_err()
                .highest_lead_epoch,
            LeadEpoch::new(2),
            "member-c must refuse stale epoch 1"
        );
        epochs_a.admit(LeadEpoch::new(2)).unwrap();
        assert_eq!(
            restarting_a.record_peer_exchange("member-c", LeadEpoch::new(2)),
            ExchangeOutcome::Fenced(LeadEpoch::new(2))
        );
        assert!(restarting_a.can_act().is_err());
    });

    // Judge both `one_lead` and Limits invariants!
    assert_eq!(one_lead(&obs), Ok(()));
    assert!(
        completed_charges <= LIMIT_AMOUNT,
        "total completed charges {completed_charges} exceeded Limit {LIMIT_AMOUNT}"
    );

    let trace = String::from_utf8(captured.written()).unwrap();
    for expected in ["promote", "demote", "add_member", "fence", "refuse_stale"] {
        assert!(
            trace.contains(&format!("\"transition\":\"{expected}\"")),
            "expected `{expected}` transition in trace:\n{trace}"
        );
    }
    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!("{SCENARIO}-vm-promotion-seed-{}.ndjson", env.seed()),
            &trace,
        );
    }
}

/// Port carrying simulated control-state push and re-report RPCs alongside
/// [`PORT`]'s `PeerLink` handshake in the confirmation-across-promotion
/// simulation.
const CONTROL_PORT: u16 = PORT + 1;

const REVOCATION_V1_ACTIVE: &str = "webhook=active";
const REVOCATION_V2_REVOKED: &str = "webhook=revoked";
const REVOCATION_V3_POST_PROMOTE: &str = "webhook=revoked-and-audited";

/// Observations recorded by the confirmation-across-promotion simulation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProtectionSeen {
    /// Lead Daemon confirmed by majority or operator.
    Confirmed { epoch: u64, by_operator: bool },
    /// Non-lead cached authority was refused for a protected action.
    CachedAuthorityRefused { member: String },
    /// Protected write was refused while too few peers were reachable.
    ProtectionRefused { epoch: u64, version: u64 },
    /// Protected write confirmed once a strict majority persisted it.
    ProtectionConfirmed { epoch: u64, version: u64 },
    /// Promoted Lead Daemon suspended a disputed action while unreconciled.
    DisputedActionSuspended { epoch: u64 },
    /// Promoted Lead Daemon recovered an acknowledged change from a peer.
    RecoveredAfterPromotion { epoch: u64, version: u64 },
    /// Returning former Lead Daemon was fenced off at a higher epoch.
    Fenced { epoch: u64, higher: u64 },
}

#[derive(Clone, Debug)]
struct ProtectionBackup {
    snapshot: ControlStateSnapshot,
    members: Vec<String>,
}

#[derive(Debug)]
struct ProtectionDisk {
    highest: LeadEpoch,
    configured_lead: Option<LeadEpoch>,
    promoted_from: Option<ProtectionBackup>,
    replicated: ReplicatedState,
}

type LiveLeadershipMap = Rc<RefCell<BTreeMap<&'static str, Rc<RefCell<Leadership>>>>>;
type LiveProtectionMap = Rc<RefCell<BTreeMap<&'static str, Rc<RefCell<ControlProtection>>>>>;

#[derive(Clone)]
struct ProtectionWorld {
    start: SystemTime,
    disks: Rc<RefCell<BTreeMap<&'static str, ProtectionDisk>>>,
    live_lead: LiveLeadershipMap,
    live_prot: LiveProtectionMap,
    backup: Rc<RefCell<Option<ProtectionBackup>>>,
    log: Rc<RefCell<ObservationLog<ProtectionSeen>>>,
    seen: Rc<RefCell<Vec<ProtectionSeen>>>,
}

impl ProtectionWorld {
    fn new(start: SystemTime) -> Self {
        let registry = std::sync::Arc::new(ControlStateRegistry::with_defaults());
        let mut disks = BTreeMap::new();
        for name in MEMBERS {
            disks.insert(
                name,
                ProtectionDisk {
                    highest: LeadEpoch::new(1),
                    configured_lead: (name == MEMBERS[0]).then_some(LeadEpoch::new(1)),
                    promoted_from: None,
                    replicated: ReplicatedState::new(std::sync::Arc::clone(&registry)),
                },
            );
        }
        Self {
            start,
            disks: Rc::new(RefCell::new(disks)),
            live_lead: Rc::default(),
            live_prot: Rc::default(),
            backup: Rc::new(RefCell::new(None)),
            log: Rc::new(RefCell::new(ObservationLog::new())),
            seen: Rc::new(RefCell::new(Vec::new())),
        }
    }

    fn elapsed_ms(&self, clock: Clock) -> u64 {
        let at = clock.wall().duration_since(self.start).unwrap_or_default();
        u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
    }

    fn record_lead(&self, clock: Clock, leader: &str, epoch: LeadEpoch) {
        self.log.borrow_mut().push(
            Record::new(leader, Operation::Lead { epoch: epoch.get() }).at(self.elapsed_ms(clock)),
        );
    }

    fn record_seen(&self, clock: Clock, who: &str, seen: ProtectionSeen) {
        self.seen.borrow_mut().push(seen.clone());
        self.log
            .borrow_mut()
            .push(Record::new(who, Operation::Other(seen)).at(self.elapsed_ms(clock)));
    }
}

struct ProtectionRun {
    log: ObservationLog<ProtectionSeen>,
    seen: Vec<ProtectionSeen>,
    trace: Vec<u8>,
}

async fn send_control_rpc(peer: &str, request: &Value) -> Option<Value> {
    tokio::time::timeout(RPC_TIMEOUT, async move {
        let stream = turmoil::net::TcpStream::connect((peer, CONTROL_PORT))
            .await
            .ok()?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut bytes = serde_json::to_vec(request).ok()?;
        bytes.push(b'\n');
        write_half.write_all(&bytes).await.ok()?;
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line).await.ok()?;
        if read == 0 {
            return None;
        }
        serde_json::from_slice(&line).ok()
    })
    .await
    .ok()?
}

async fn serve_protection_control(
    stream: turmoil::net::TcpStream,
    name: &'static str,
    epochs: Rc<RefCell<LeadEpochs>>,
    leadership: Rc<RefCell<Leadership>>,
    protection: Rc<RefCell<ControlProtection>>,
    world: ProtectionWorld,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut frame = Vec::new();
    let Ok(read) = reader.read_until(b'\n', &mut frame).await else {
        return;
    };
    if read == 0 {
        return;
    }
    let Ok(req) = serde_json::from_slice::<Value>(&frame) else {
        return;
    };
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let sent_epoch = req
        .pointer("/params/lead_epoch")
        .and_then(Value::as_u64)
        .map_or(LeadEpoch::new(0), LeadEpoch::new);
    let admit_res = {
        let mut guard = epochs.borrow_mut();
        let before = guard.highest();
        let res = guard.admit(sent_epoch);
        let after = guard.highest();
        if after > before {
            world.disks.borrow_mut().get_mut(name).unwrap().highest = after;
            leadership.borrow_mut().fence_if_higher(after);
        }
        res
    };
    let reply = match admit_res {
        Err(details) => json!({
            "error": {
                "code": LEAD_EPOCH_STALE.name,
                "details": { "highest_lead_epoch": details.highest_lead_epoch.get() }
            }
        }),
        Ok(()) => match method {
            "control.push" => {
                if let Ok(snap) = serde_json::from_value::<ControlStateSnapshot>(
                    req["params"]["snapshot"].clone(),
                ) {
                    let mut disks = world.disks.borrow_mut();
                    let disk = disks.get_mut(name).unwrap();
                    let _ = disk.replicated.apply(snap);
                    let versions = disk.replicated.versions();
                    json!({ "result": { "lead_epoch": epochs.borrow().highest().get(), "versions": versions } })
                } else {
                    json!({ "error": { "code": "invalid_params" } })
                }
            }
            "control.re_report" => {
                let peer = req["params"]["member"].as_str().unwrap_or("");
                let snaps: Vec<ControlStateSnapshot> =
                    serde_json::from_value(req["params"]["snapshots"].clone()).unwrap_or_default();
                let mut peer_versions = BTreeMap::new();
                {
                    let mut disks = world.disks.borrow_mut();
                    let disk = disks.get_mut(name).unwrap();
                    for snap in snaps {
                        if snap.version > 0 {
                            peer_versions.insert(snap.store.clone(), snap.version);
                        }
                        if disk.replicated.apply(snap.clone()).is_ok() {
                            protection
                                .borrow_mut()
                                .record_local_durable(&snap.store, snap.version);
                        }
                    }
                }
                let mut prot = protection.borrow_mut();
                prot.record_peer_versions(peer, &peer_versions);
                let ready = prot.record_recovery_member(peer);
                json!({ "result": { "lead_epoch": epochs.borrow().highest().get(), "ready": ready } })
            }
            _ => json!({ "error": { "code": "method_not_found" } }),
        },
    };
    if let Ok(mut bytes) = serde_json::to_vec(&reply) {
        bytes.push(b'\n');
        let _ = write_half.write_all(&bytes).await;
    }
}

async fn push_control_to_peers(
    lead_name: &'static str,
    lead_epoch: LeadEpoch,
    snap: &ControlStateSnapshot,
    protection: &Rc<RefCell<ControlProtection>>,
) {
    for peer in MEMBERS {
        if peer == lead_name {
            continue;
        }
        let req = json!({
            "method": "control.push",
            "params": {
                "lead_epoch": lead_epoch.get(),
                "snapshot": snap,
            }
        });
        if let Some(reply) = send_control_rpc(peer, &req).await
            && let Some(versions) = reply
                .pointer("/result/versions")
                .and_then(|v| serde_json::from_value::<BTreeMap<String, u64>>(v.clone()).ok())
        {
            protection
                .borrow_mut()
                .record_peer_versions(peer, &versions);
        }
    }
}

async fn run_member_a_protection(
    host: &Host,
    epochs: &Rc<RefCell<LeadEpochs>>,
    leadership: &Rc<RefCell<Leadership>>,
    protection: &Rc<RefCell<ControlProtection>>,
    world: &ProtectionWorld,
) {
    let clock = *host.clock();
    let initial_epoch = LeadEpoch::new(1);
    let already_started_before = world.backup.borrow().is_some();

    if already_started_before {
        // Restarted returning former Lead Daemon at stale epoch 1: contact
        // `member-c` over `PeerLink` and get fenced at epoch 2!
        let mut fenced = false;
        while !fenced {
            for peer in [MEMBERS[2], MEMBERS[1]] {
                if let Some(reply) = send_hello(peer, initial_epoch).await
                    && reply.pointer("/error/data/code").and_then(Value::as_str)
                        == Some(LEAD_EPOCH_STALE.name)
                {
                    let higher = reply
                        .pointer("/error/data/details/highest_lead_epoch")
                        .and_then(Value::as_u64)
                        .map_or(LeadEpoch::new(2), LeadEpoch::new);
                    let _ = epochs.borrow_mut().admit(higher);
                    world
                        .disks
                        .borrow_mut()
                        .get_mut(MEMBERS[0])
                        .unwrap()
                        .highest = higher;
                    if let ExchangeOutcome::Fenced(h) =
                        leadership.borrow_mut().record_peer_exchange(peer, higher)
                    {
                        world.record_seen(
                            clock,
                            MEMBERS[0],
                            ProtectionSeen::Fenced {
                                epoch: 1,
                                higher: h.get(),
                            },
                        );
                        fenced = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(leadership.borrow().can_act().is_err());
        return;
    }

    // Phase 1: confirm epoch 1 by majority over `PeerLink`.
    while leadership.borrow().is_unconfirmed() {
        let unconfirmed = leadership.borrow().unconfirmed_peers();
        for peer in unconfirmed {
            if let Some(reply) = send_hello(&peer, initial_epoch).await
                && let Some(ep) = reply
                    .pointer("/result/lead_epoch")
                    .and_then(Value::as_u64)
                    .map(LeadEpoch::new)
            {
                let outcome = leadership.borrow_mut().record_peer_exchange(&peer, ep);
                if outcome == ExchangeOutcome::Confirmed {
                    world.record_seen(
                        clock,
                        MEMBERS[0],
                        ProtectionSeen::Confirmed {
                            epoch: 1,
                            by_operator: false,
                        },
                    );
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    world.record_lead(clock, MEMBERS[0], initial_epoch);

    // Publish baseline v1, replicate to both peers, and take `backup_v1`.
    let snap_v1 = {
        let mut disks = world.disks.borrow_mut();
        disks
            .get_mut(MEMBERS[0])
            .unwrap()
            .replicated
            .publish(STORE_OPERATOR_POLICY, Some(REVOCATION_V1_ACTIVE.to_owned()))
            .unwrap()
            .unwrap()
    };
    protection
        .borrow_mut()
        .record_local_durable(&snap_v1.store, snap_v1.version);
    while !protection.borrow().is_confirmed(&snap_v1.store, 1)
        || world.disks.borrow()[MEMBERS[1]]
            .replicated
            .version(STORE_OPERATOR_POLICY)
            < 1
        || world.disks.borrow()[MEMBERS[2]]
            .replicated
            .version(STORE_OPERATOR_POLICY)
            < 1
    {
        push_control_to_peers(MEMBERS[0], initial_epoch, &snap_v1, protection).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    *world.backup.borrow_mut() = Some(ProtectionBackup {
        snapshot: snap_v1,
        members: all_member_names(),
    });

    // Phase 2 (after partition at 250ms): attempt protected v2 while isolated.
    tokio::time::sleep(Duration::from_millis(260)).await;
    let snap_v2 = {
        let mut disks = world.disks.borrow_mut();
        disks
            .get_mut(MEMBERS[0])
            .unwrap()
            .replicated
            .publish(
                STORE_OPERATOR_POLICY,
                Some(REVOCATION_V2_REVOKED.to_owned()),
            )
            .unwrap()
            .unwrap()
    };
    protection
        .borrow_mut()
        .record_local_durable(&snap_v2.store, snap_v2.version);
    for _ in 0..4 {
        push_control_to_peers(MEMBERS[0], initial_epoch, &snap_v2, protection).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(matches!(
        protection
            .borrow()
            .check_confirmed(STORE_OPERATOR_POLICY, 2),
        Err(ProtectionRefusal::InsufficientReplication {
            acked_by: 1,
            total_members: 3,
            ..
        })
    ));
    world.record_seen(
        clock,
        MEMBERS[0],
        ProtectionSeen::ProtectionRefused {
            epoch: 1,
            version: 2,
        },
    );

    // Phase 3 (after member-a <-> member-c heals at 550ms, while member-b stays
    // partitioned): delayed replication persists v2 on member-c -> 2/3 confirms!
    while !protection.borrow().is_confirmed(STORE_OPERATOR_POLICY, 2) {
        push_control_to_peers(MEMBERS[0], initial_epoch, &snap_v2, protection).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    world.record_seen(
        clock,
        MEMBERS[0],
        ProtectionSeen::ProtectionConfirmed {
            epoch: 1,
            version: 2,
        },
    );
    assert_eq!(
        world.disks.borrow()[MEMBERS[1]]
            .replicated
            .version(STORE_OPERATOR_POLICY),
        1,
        "member-b must still hold pre-revocation v1 when member-a crashes"
    );
}

async fn run_member_b_protection(
    host: &Host,
    epochs: &Rc<RefCell<LeadEpochs>>,
    leadership: &Rc<RefCell<Leadership>>,
    protection: &Rc<RefCell<ControlProtection>>,
    world: &ProtectionWorld,
) {
    let clock = *host.clock();

    // While non-lead with cached v1, cached authority alone cannot pass.
    while world.disks.borrow()[MEMBERS[1]]
        .replicated
        .version(STORE_OPERATOR_POLICY)
        < 1
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        protection.borrow().require_action_allowed(),
        Err(ProtectionRefusal::NotLead)
    );
    world.record_seen(
        clock,
        MEMBERS[1],
        ProtectionSeen::CachedAuthorityRefused {
            member: MEMBERS[1].to_owned(),
        },
    );

    // Wait for operator to trigger promotion from `backup_v1` at epoch 2.
    let backup = loop {
        if let Some(backup) = world
            .disks
            .borrow_mut()
            .get_mut(MEMBERS[1])
            .unwrap()
            .promoted_from
            .take()
        {
            break backup;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // Phase 4: promote from older backup (v1) at epoch 2 & hand-confirm.
    let promoted_epoch = LeadEpoch::new(2);
    {
        let mut disks = world.disks.borrow_mut();
        let disk = disks.get_mut(MEMBERS[1]).unwrap();
        disk.highest = promoted_epoch;
        let _ = disk.replicated.apply(backup.snapshot.clone());
    }
    *epochs.borrow_mut() = LeadEpochs::for_member(MEMBERS[1], promoted_epoch);
    *leadership.borrow_mut() =
        Leadership::promoted(MEMBERS[1], promoted_epoch, backup.members.clone());
    *protection.borrow_mut() = ControlProtection::promoted(MEMBERS[1], backup.members);
    protection.borrow_mut().record_local_durable(
        &backup.snapshot.store,
        world.disks.borrow()[MEMBERS[1]]
            .replicated
            .version(STORE_OPERATOR_POLICY),
    );
    let snap = leadership.borrow_mut().confirm_by_operator().unwrap();
    world.record_seen(
        clock,
        MEMBERS[1],
        ProtectionSeen::Confirmed {
            epoch: snap.lead_epoch.get(),
            by_operator: snap.confirmed_by_operator,
        },
    );

    // While partitioned from `member-c`, disputed actions stay suspended even
    // though leadership was confirmed by operator!
    assert!(matches!(
        protection.borrow().require_action_allowed(),
        Err(ProtectionRefusal::Recovering { .. })
    ));
    world.record_seen(
        clock,
        MEMBERS[1],
        ProtectionSeen::DisputedActionSuspended { epoch: 2 },
    );

    // Phase 5: once partition to `member-c` heals, send `hello(2)` so
    // `member-c` raises epoch to 2 and re-reports its durable v2!
    loop {
        if let Some(reply) = send_hello(MEMBERS[2], promoted_epoch).await
            && let Some(ep) = reply
                .pointer("/result/lead_epoch")
                .and_then(Value::as_u64)
                .map(LeadEpoch::new)
            && ep == promoted_epoch
        {
            leadership.borrow_mut().record_peer_exchange(MEMBERS[2], ep);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    while !protection.borrow().is_reconciled() {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(protection.borrow().require_action_allowed(), Ok(()));
    let recovered = world.disks.borrow()[MEMBERS[1]]
        .replicated
        .get(STORE_OPERATOR_POLICY)
        .cloned()
        .expect("recovered policy");
    assert_eq!(recovered.version, 2);
    assert_eq!(
        recovered.content.as_deref(),
        Some(REVOCATION_V2_REVOKED),
        "promotion from older backup must never revive revoked v1 state"
    );
    world.record_seen(
        clock,
        MEMBERS[1],
        ProtectionSeen::RecoveredAfterPromotion {
            epoch: 2,
            version: 2,
        },
    );
    world.record_lead(clock, MEMBERS[1], promoted_epoch);

    // Publish post-promotion v3 and confirm across 2/3 majority (`member-b` + `member-c`).
    let snap_v3 = {
        let mut disks = world.disks.borrow_mut();
        disks
            .get_mut(MEMBERS[1])
            .unwrap()
            .replicated
            .publish(
                STORE_OPERATOR_POLICY,
                Some(REVOCATION_V3_POST_PROMOTE.to_owned()),
            )
            .unwrap()
            .unwrap()
    };
    protection
        .borrow_mut()
        .record_local_durable(&snap_v3.store, snap_v3.version);
    while !protection.borrow().is_confirmed(STORE_OPERATOR_POLICY, 3) {
        push_control_to_peers(MEMBERS[1], promoted_epoch, &snap_v3, protection).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    world.record_seen(
        clock,
        MEMBERS[1],
        ProtectionSeen::ProtectionConfirmed {
            epoch: 2,
            version: 3,
        },
    );
}

async fn run_member_c_protection(epochs: &Rc<RefCell<LeadEpochs>>, world: &ProtectionWorld) {
    // Wait until `member-b` raises our epoch to 2, then re-report our cached
    // control-state snapshots (including v2!) to promoted `member-b`.
    while epochs.borrow().highest() < LeadEpoch::new(2) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let snapshots = world.disks.borrow()[MEMBERS[2]]
        .replicated
        .snapshots_newer_than(&BTreeMap::new());
    let req = json!({
        "method": "control.re_report",
        "params": {
            "lead_epoch": 2,
            "member": MEMBERS[2],
            "snapshots": snapshots,
        }
    });
    loop {
        if let Some(reply) = send_control_rpc(MEMBERS[1], &req).await
            && reply.pointer("/result/ready").and_then(Value::as_bool) == Some(true)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn protection_member(
    host: Host,
    name: &'static str,
    world: ProtectionWorld,
) -> turmoil::Result {
    let (highest, configured) = {
        let disks = world.disks.borrow();
        let disk = &disks[name];
        (disk.highest, disk.configured_lead)
    };
    let epochs = Rc::new(RefCell::new(LeadEpochs::for_member(name, highest)));
    let leadership = Rc::new(RefCell::new(match configured {
        Some(epoch) if highest > epoch => Leadership::fenced(name, epoch, highest),
        Some(epoch) => Leadership::starting(name, epoch, all_member_names()),
        None => Leadership::not_lead(name),
    }));
    let protection = Rc::new(RefCell::new(match configured {
        Some(_) => ControlProtection::starting(name, all_member_names()),
        None => ControlProtection::not_lead(name),
    }));
    world
        .live_lead
        .borrow_mut()
        .insert(name, Rc::clone(&leadership));
    world
        .live_prot
        .borrow_mut()
        .insert(name, Rc::clone(&protection));

    let peer_listener =
        turmoil::net::TcpListener::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT)).await?;
    let p_epochs = Rc::clone(&epochs);
    let p_lead = Rc::clone(&leadership);
    let p_world = world.clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "turmoil host tasks run inside turmoil's single-threaded LocalSet"
    )]
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = peer_listener.accept().await {
            let epochs = Rc::clone(&p_epochs);
            let leadership = Rc::clone(&p_lead);
            let world = p_world.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "turmoil host connection tasks run inside turmoil's single-threaded LocalSet"
            )]
            tokio::task::spawn_local(async move {
                let mut link = PeerLink::accepting(collie_identity());
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut frame = Vec::new();
                while let Ok(read) = reader.read_until(b'\n', &mut frame).await {
                    if read == 0 {
                        break;
                    }
                    let answer = {
                        let mut guard = epochs.borrow_mut();
                        let before = guard.highest();
                        let answer = link.receive(&mut guard, std::mem::take(&mut frame));
                        let after = guard.highest();
                        if after > before {
                            world.disks.borrow_mut().get_mut(name).unwrap().highest = after;
                            leadership.borrow_mut().fence_if_higher(after);
                        }
                        answer
                    };
                    if let Some(reply) = answer.reply
                        && write_half.write_all(&reply).await.is_err()
                    {
                        break;
                    }
                    if answer.close {
                        break;
                    }
                }
            });
        }
    });

    let ctrl_listener =
        turmoil::net::TcpListener::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), CONTROL_PORT)).await?;
    let c_epochs = Rc::clone(&epochs);
    let c_lead = Rc::clone(&leadership);
    let c_prot = Rc::clone(&protection);
    let c_world = world.clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "turmoil host tasks run inside turmoil's single-threaded LocalSet"
    )]
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = ctrl_listener.accept().await {
            let epochs = Rc::clone(&c_epochs);
            let leadership = Rc::clone(&c_lead);
            let protection = Rc::clone(&c_prot);
            let world = c_world.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "turmoil host connection tasks run inside turmoil's single-threaded LocalSet"
            )]
            tokio::task::spawn_local(async move {
                serve_protection_control(stream, name, epochs, leadership, protection, world).await;
            });
        }
    });

    match name {
        "member-a" => {
            run_member_a_protection(&host, &epochs, &leadership, &protection, &world).await;
        }
        "member-b" => {
            run_member_b_protection(&host, &epochs, &leadership, &protection, &world).await;
        }
        "member-c" => run_member_c_protection(&epochs, &world).await,
        _ => {}
    }
    std::future::pending::<turmoil::Result>().await
}

fn confirmation_across_promotion_sim(
    seed: u64,
    start: SystemTime,
) -> Result<ProtectionRun, String> {
    let world = ProtectionWorld::new(start);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let injections = vec![
        // Phase 2: isolate member-a from both peers so protection is unavailable.
        Injection {
            at: Duration::from_millis(250),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Partition {
                peer: MEMBERS[1].to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(250),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Partition {
                peer: MEMBERS[2].to_owned(),
            },
        },
        // Phase 3: heal member-a <-> member-c only (delayed replication to member-b).
        Injection {
            at: Duration::from_millis(550),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Heal {
                peer: MEMBERS[2].to_owned(),
            },
        },
        // Phase 4: crash member-a and partition member-b <-> member-c before promotion.
        Injection {
            at: Duration::from_millis(800),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Crash,
        },
        Injection {
            at: Duration::from_millis(800),
            host: MEMBERS[1].to_owned(),
            fault: Fault::Partition {
                peer: MEMBERS[2].to_owned(),
            },
        },
        // Phase 5: heal member-b <-> member-c so member-c re-reports v2.
        Injection {
            at: Duration::from_millis(1200),
            host: MEMBERS[1].to_owned(),
            fault: Fault::Heal {
                peer: MEMBERS[2].to_owned(),
            },
        },
        // Phase 6: returning former Lead Daemon restarts with stale epoch 1.
        Injection {
            at: Duration::from_millis(1500),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Heal {
                peer: MEMBERS[1].to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(1500),
            host: MEMBERS[0].to_owned(),
            fault: Fault::Restart,
        },
    ];

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut simulation = Simulation::new(seed, start);
        for name in MEMBERS {
            let world = world.clone();
            simulation.host(name, move |host| {
                protection_member(host, name, world.clone())
            });
        }
        let op_world = world.clone();
        simulation.client(OPERATOR, move |_host| async move {
            // Wait past member-a crash + in-flight drain, then promote member-b
            // from the backup predating acknowledged change v2.
            tokio::time::sleep(Duration::from_millis(950)).await;
            let backup = op_world
                .backup
                .borrow()
                .clone()
                .expect("backup_v1 taken in phase 1");
            op_world
                .disks
                .borrow_mut()
                .get_mut(MEMBERS[1])
                .unwrap()
                .promoted_from = Some(backup);
            tokio::time::sleep(Duration::from_millis(1050)).await;
            Ok(())
        });
        simulation
            .run_injecting(injections)
            .map_err(|error| error.to_string())
    });
    outcome?;
    let Ok(log) = Rc::try_unwrap(world.log) else {
        panic!("the hosts are done with the log");
    };
    let log = log.into_inner();
    if let Err(violation) = one_lead(&log) {
        return Err(format!("one_lead violated: {violation:?}"));
    }
    let observed = world.seen.borrow().clone();
    Ok(ProtectionRun {
        log,
        seen: observed,
        trace: captured.written(),
    })
}

/// Full Group simulation of ADR 0055 `## Confirmation across promotion`
/// (ticket `#246` AC #9/#10):
/// - Group backup predates an acknowledged protected control-state change;
/// - Protection is unavailable under partition (wait + refusal) and cached
///   authority on a non-lead member alone is refused;
/// - Delayed replication persists the change on a strict majority while the
///   future successor still lags at the pre-change version;
/// - Promotion from the older backup suspends disputed actions even after hand
///   `--confirm` until a strict majority of previous members re-reports,
///   recovering the acknowledged change without reviving the old state;
/// - A returning former Lead Daemon restarting with stale epoch 1 is fenced;
/// - Judged by [`one_lead`], deterministic replay, and a `goodfetch::group`
///   trace valid against `test-support/models/lead-epoch/TraceLeadEpoch.tla`.
///
/// Covers: `story:3-113`
#[test]
fn confirmation_across_promotion_recovers_acknowledged_changes_under_delayed_replication() {
    let env = TestEnv::new();
    let run = confirmation_across_promotion_sim(env.seed(), env.start_time())
        .expect("confirmation-across-promotion simulation must succeed");

    // Verify deterministic replay across seeds.
    assert_eq!(
        check_determinism(seeds(&env), |seed| {
            let replayed = confirmation_across_promotion_sim(seed, env.start_time()).unwrap();
            Replay::new(&replayed.log, &replayed.trace)
        }),
        Ok(())
    );

    let seen = &run.seen;
    for expected in [
        ProtectionSeen::CachedAuthorityRefused {
            member: MEMBERS[1].to_owned(),
        },
        ProtectionSeen::ProtectionRefused {
            epoch: 1,
            version: 2,
        },
        ProtectionSeen::ProtectionConfirmed {
            epoch: 1,
            version: 2,
        },
        ProtectionSeen::DisputedActionSuspended { epoch: 2 },
        ProtectionSeen::RecoveredAfterPromotion {
            epoch: 2,
            version: 2,
        },
        ProtectionSeen::ProtectionConfirmed {
            epoch: 2,
            version: 3,
        },
        ProtectionSeen::Fenced {
            epoch: 1,
            higher: 2,
        },
    ] {
        assert!(
            seen.contains(&expected),
            "missing expected simulation observation {expected:?} in {seen:?}"
        );
    }

    let trace = String::from_utf8(run.trace).unwrap();
    let valid_transitions = [
        "raise",
        "refuse_stale",
        "promote",
        "demote",
        "ack",
        "confirm_majority",
        "confirm_operator",
        "fence",
        "add_member",
        "remove_member",
    ];
    for line in trace.lines() {
        let parsed: Value = serde_json::from_str(line).unwrap();
        let transition = parsed["transition"].as_str().unwrap();
        assert!(
            valid_transitions.contains(&transition),
            "unexpected transition `{transition}` in TraceLeadEpoch trace:\n{trace}"
        );
    }
    for required in [
        "confirm_majority",
        "promote",
        "confirm_operator",
        "raise",
        "ack",
        "refuse_stale",
        "fence",
    ] {
        assert!(
            trace.contains(&format!("\"transition\":\"{required}\"")),
            "expected `{required}` transition in trace:\n{trace}"
        );
    }
    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!(
                "{SCENARIO}-confirmation-across-promotion-seed-{}.ndjson",
                env.seed()
            ),
            &trace,
        );
    }
}
