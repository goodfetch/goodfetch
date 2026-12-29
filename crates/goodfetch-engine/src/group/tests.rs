//! The peer link's accepting side, judged on the lines it answers: the
//! `hello` of a Group member of the group's Product is accepted, one of the
//! other Product is refused with `not_in_product` naming both, and every
//! message carrying a lower lead epoch than the highest recorded is
//! refused with `lead_epoch_stale`. The generated refusal cases of the peer
//! protocol (ADR 0066) run here in process.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the committed refusal cases on the test thread, not on an async worker"
)]

use std::path::PathBuf;

use goodfetch_protocol::catalog::{Product, ProtocolVersion};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::group::{LeadEpoch, PEER_PROTOCOL_VERSION};
use goodfetch_protocol::refusals::{RefusalCase, Reply};
use proptest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};

use super::{Answer, LeadEpochs, PeerLink};
use crate::product::{Channel, Identity};

fn identity(product: Product) -> Identity {
    Identity {
        product,
        product_version: ProductVersion::parse("0.4.0").unwrap(),
        channel: Channel::Homebrew,
    }
}

fn hello(product: Product, version: ProtocolVersion, epoch: u64) -> Vec<u8> {
    line(&json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "hello",
        "params": {
            "protocol_version": version,
            "product": product,
            "product_version": "0.4.0",
            "lead_epoch": epoch,
        },
    }))
}

fn lead_epoch(id: u64, epoch: u64) -> Vec<u8> {
    line(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "group.lead_epoch",
        "params": { "lead_epoch": epoch },
    }))
}

fn line(message: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).unwrap();
    line.push(b'\n');
    line
}

/// The reply an answer sends, and whether the link then closes.
fn reply(answer: Answer) -> (Value, bool) {
    let sent = answer.reply.expect("an answer with a reply");
    (serde_json::from_slice(&sent).unwrap(), answer.close)
}

/// The accepted `hello` answers with the settled version and the lead
/// epoch this Group member records.
#[test]
fn a_hello_of_the_groups_product_is_answered_with_the_version_and_the_lead_epoch() {
    let mut link = PeerLink::accepting(identity(Product::Foxhound));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(2));

    let answer = link.receive(
        &mut epochs,
        hello(Product::Foxhound, PEER_PROTOCOL_VERSION, 2),
    );

    assert_eq!(
        reply(answer),
        (
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": { "protocol_version": PEER_PROTOCOL_VERSION, "lead_epoch": 2 },
            }),
            false
        )
    );
}

/// Covers: `story:3-145`, `error:not_in_product`
#[test]
fn a_daemon_of_the_other_product_is_refused_naming_both() {
    let mut link = PeerLink::accepting(identity(Product::Foxhound));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(0));

    let (sent, close) = reply(link.receive(
        &mut epochs,
        hello(Product::Collie, PEER_PROTOCOL_VERSION, 0),
    ));

    assert_eq!(
        (&sent["error"]["data"], close),
        (
            &json!({
                "code": "not_in_product",
                "retryable": false,
                "product": "foxhound",
                "product_version": "0.4.0",
                "needs": "collie",
                "fix": "Start that Daemon with Foxhound, the group's Product (`brew install goodfetch/tap/goodfetch-foxhound`): Group members run one Product.",
                "install": "brew install goodfetch/tap/goodfetch-foxhound",
            }),
            true
        )
    );
}

/// A link whose `hello` at `epoch` was accepted, with `epoch` recorded.
fn opened(epoch: u64) -> (PeerLink, LeadEpochs) {
    let mut link = PeerLink::accepting(identity(Product::Collie));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(epoch));
    link.receive(
        &mut epochs,
        hello(Product::Collie, PEER_PROTOCOL_VERSION, epoch),
    );
    (link, epochs)
}

/// A former Lead Daemon, back with the epoch it had, is fenced off at its
/// `hello`, learns the higher epoch from the refusal, and the link closes.
///
/// Covers: `error:lead_epoch_stale`
#[test]
fn a_hello_carrying_a_lower_lead_epoch_is_refused_and_closes_the_link() {
    let mut link = PeerLink::accepting(identity(Product::Collie));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(4));

    let (sent, close) = reply(link.receive(
        &mut epochs,
        hello(Product::Collie, PEER_PROTOCOL_VERSION, 3),
    ));

    assert_eq!(
        (&sent["error"]["data"], close),
        (
            &json!({
                "code": "lead_epoch_stale",
                "retryable": false,
                "lead_epoch": 3,
                "highest_lead_epoch": 4,
            }),
            true
        )
    );
}

/// A message after `hello` carrying a lower lead epoch is refused, and the
/// link stays open.
///
/// Covers: `error:lead_epoch_stale`
#[test]
fn a_later_message_carrying_a_lower_lead_epoch_is_refused_and_the_link_stays_open() {
    let (mut link, mut epochs) = opened(4);

    let (sent, close) = reply(link.receive(&mut epochs, lead_epoch(1, 3)));

    assert_eq!(
        (&sent["error"]["data"], close),
        (
            &json!({
                "code": "lead_epoch_stale",
                "retryable": false,
                "lead_epoch": 3,
                "highest_lead_epoch": 4,
            }),
            false
        )
    );
}

/// A message carrying a higher lead epoch raises the one recorded.
#[test]
fn a_message_carrying_a_higher_lead_epoch_raises_the_one_recorded() {
    let (mut link, mut epochs) = opened(4);

    let answer = reply(link.receive(&mut epochs, lead_epoch(1, 5)));

    assert_eq!(
        (answer, epochs.highest()),
        (
            (
                json!({ "jsonrpc": "2.0", "id": 1, "result": { "lead_epoch": 5 } }),
                false
            ),
            LeadEpoch::new(5)
        )
    );
}

proptest! {
    /// Whatever lead epochs the messages carry, in whatever order, the one
    /// recorded is the highest seen so far, and exactly the messages below
    /// it are refused.
    #[test]
    fn the_recorded_lead_epoch_is_the_running_highest_and_only_lower_ones_are_refused(
        start in 0_u64..8,
        carried in proptest::collection::vec(0_u64..8, 0..16),
    ) {
        let (mut link, mut epochs) = opened(start);
        let mut highest = start;

        for (id, epoch) in (1_u64..).zip(carried) {
            let (sent, _) = reply(link.receive(&mut epochs, lead_epoch(id, epoch)));

            let refused = sent.get("error").is_some();
            prop_assert_eq!(refused, epoch < highest, "{}", sent);
            highest = highest.max(epoch);
            prop_assert_eq!(epochs.highest(), LeadEpoch::new(highest));
        }
    }
}

/// A peer link opens with `hello`: anything else first is refused, and the
/// link closes.
#[test]
fn a_peer_link_opens_with_hello() {
    let mut link = PeerLink::accepting(identity(Product::Collie));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(0));

    let (sent, close) = reply(link.receive(&mut epochs, lead_epoch(1, 0)));

    assert_eq!(
        (&sent["id"], &sent["error"]["data"]["code"], close),
        (&json!(1), &json!("invalid_request"), true)
    );
}

/// The peer protocol's generated refusal cases (ADR 0066): each
/// fabricated `hello` of a Group member, at a version of the rule's table
/// or of a pair of Products, gets its generated reply.
///
/// Covers: `story:3-95`, `story:3-108`, `format:peer-protocol`
#[rstest]
fn each_fabricated_hello_gets_its_generated_reply(
    #[files("../goodfetch-protocol/generated/refusals/peer-protocol/*.json")] path: PathBuf,
) {
    let case: RefusalCase = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let fabricated = case.hello.clone().unwrap();
    let mut link = PeerLink::accepting(identity(fabricated.engine));
    let mut epochs = LeadEpochs::new(LeadEpoch::new(0));

    let (sent, close) =
        reply(link.receive(&mut epochs, hello(fabricated.needs.unwrap(), case.found, 0)));

    match fabricated.reply {
        Reply::Accepted { protocol_version } => assert_eq!(
            (&sent["result"]["protocol_version"], close),
            (&json!(protocol_version), false),
            "{sent:#}"
        ),
        Reply::Refused { error_code } => {
            assert_eq!(
                (&sent["error"]["data"]["code"], close),
                (&json!(error_code), true),
                "{sent:#}"
            );
            let name = path.file_stem().unwrap().to_string_lossy();
            insta::assert_snapshot!(
                format!("peer_refusal_{name}"),
                serde_json::to_string_pretty(&sent).unwrap()
            );
        }
    }
}

mod peer_framing {
    goodfetch_test_support::fuzz_replay!(super::super::fuzz_peer_framing, "fuzz/peer_framing");
}

/// Runs `probe` inside a real attached engine's handler (where
/// `peering::running(engine)` is `None`) with `group::contribution()`
/// registered so `group-store.sqlite` is attached, returning the handler's JSON
/// result.
fn run_without_peering_probe<F, Fut>(env: &goodfetch_test_support::TestEnv, probe: F) -> Value
where
    F: FnOnce(crate::engine_context::EngineContext) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, crate::call_error::CallError>> + Send + 'static,
{
    use std::sync::Arc;

    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::composition::{CallContext, Composition, Contribution, Handler};
    use crate::engine::{Dependencies, Engine};
    use crate::entropy::Entropy;
    use crate::home::{Home, RunStateLocation};
    use crate::run_state::RunStateOptions;
    use crate::sync::Mutex;
    use crate::tasks::BlockingPolicy;
    use crate::transport::{self, Network};

    const PROBE: Operation = Operation {
        name: "test.protected_gate_probe",
        description: "Probes group protected-control-state gates.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    let probe = Arc::new(Mutex::new(Some(probe)));
    let contribution = Contribution::new("test_protected_gate").with_handler(Handler::new(
        &PROBE,
        move |_: Value, ctx: CallContext| {
            let probe = Arc::clone(&probe);
            async move {
                let run = probe
                    .lock()
                    .take()
                    .expect("probe handler is called once per test case");
                run(ctx.engine().clone()).await
            }
        },
    ));
    let engine = Engine::new(
        identity(Product::Collie),
        &Composition::default()
            .with(super::contribution())
            .with(contribution),
    )
    .unwrap();

    goodfetch_test_support::runtime().block_on(async {
        let deps = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: crate::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: crate::clock::Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: crate::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let talk = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let open = line(&json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "sdk_typescript",
                    "needs": "collie",
                    "product_version": "0.4.0",
                },
            }));
            writer.write_all(&open).await.unwrap();
            let hello_reply: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(hello_reply.get("result").is_some(), "{hello_reply}");

            let call = line(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": PROBE.name,
                "params": {},
            }));
            writer.write_all(&call).await.unwrap();
            let reply: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            writer.shutdown().await.unwrap();
            reply
        };
        let (served, reply) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), talk);
        served.unwrap();
        reply
    })
}

/// Regression for rev-B2: `require_protected_action_allowed` and
/// `publish_protected_control_store` allow genuinely standalone Daemons, return
/// `not_lead_daemon` when `peering::running` is `None` while `engine.in_group()`
/// is true or `group-store.sqlite` records membership, and fail closed if
/// `group-store.sqlite` cannot be read.
///
/// Covers: `story:3-113`, `error:not_lead_daemon`
#[test]
fn protected_control_state_gates_fail_closed_when_peering_is_not_running() {
    use std::time::Duration;

    use goodfetch_protocol::group::NOT_LEAD_DAEMON;
    use tokio_util::sync::CancellationToken;

    use super::identity::KeptIdentity;
    use super::{
        GroupAuthority, GroupMemberName, STORE_OPERATOR_POLICY, publish_protected_control_store,
        require_protected_action_allowed, store,
    };

    let sample_policy = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 42000\n";

    // 1. Standalone engine (not in group, empty store): both succeed.
    let env_standalone = goodfetch_test_support::TestEnv::new();
    let standalone = run_without_peering_probe(&env_standalone, move |engine| async move {
        assert!(super::peering::running(&engine).is_none());
        let cancel = CancellationToken::new();
        let deadline = engine.clock().now() + Duration::from_secs(1);
        let req_ok = require_protected_action_allowed(&engine).await.is_ok();
        let pub_is_none = publish_protected_control_store(
            &engine,
            STORE_OPERATOR_POLICY,
            Some(sample_policy.to_owned()),
            deadline,
            &cancel,
        )
        .await
        .is_ok_and(|snap| snap.is_none());
        Ok(json!({ "req_ok": req_ok, "pub_is_none": pub_is_none }))
    });
    assert_eq!(
        standalone["result"],
        json!({ "req_ok": true, "pub_is_none": true }),
        "{standalone}"
    );

    // 2. `peering::running` is `None` but `engine.in_group()` is true: both
    //    refuse with `not_lead_daemon`.
    let env_flag = goodfetch_test_support::TestEnv::new();
    let by_flag = run_without_peering_probe(&env_flag, move |engine| async move {
        assert!(super::peering::running(&engine).is_none());
        engine.set_group_member(Some("worker-a".to_owned()));
        let cancel = CancellationToken::new();
        let deadline = engine.clock().now() + Duration::from_secs(1);
        let req_code = require_protected_action_allowed(&engine)
            .await
            .err()
            .map(|err| err.code().to_owned());
        let pub_code = publish_protected_control_store(
            &engine,
            STORE_OPERATOR_POLICY,
            Some(sample_policy.to_owned()),
            deadline,
            &cancel,
        )
        .await
        .err()
        .map(|err| err.code().to_owned());
        Ok(json!({ "req_code": req_code, "pub_code": pub_code }))
    });
    assert_eq!(
        by_flag["result"],
        json!({
            "req_code": NOT_LEAD_DAEMON.name,
            "pub_code": NOT_LEAD_DAEMON.name,
        }),
        "{by_flag}"
    );

    // 3. `peering::running` is `None` and `engine.in_group()` is false, but
    //    `group-store.sqlite` records group membership: both refuse with
    //    `not_lead_daemon`.
    let env_store = goodfetch_test_support::TestEnv::new();
    let by_store = run_without_peering_probe(&env_store, move |engine| async move {
        assert!(super::peering::running(&engine).is_none());
        assert!(!engine.in_group());
        let group_store = engine
            .user_store(&store::STORE)
            .expect("group store registered");
        let now = engine.clock().wall();
        let mut authority = GroupAuthority::create(now).unwrap();
        let kept = KeptIdentity::lead(
            &mut authority,
            &GroupMemberName::new("lead").unwrap(),
            "127.0.0.1:0".to_owned(),
            now,
        )
        .unwrap();
        let _ = store::form(group_store, authority.kept(), kept, now)
            .await
            .unwrap()
            .unwrap();

        let cancel = CancellationToken::new();
        let deadline = engine.clock().now() + Duration::from_secs(1);
        let req_code = require_protected_action_allowed(&engine)
            .await
            .err()
            .map(|err| err.code().to_owned());
        let pub_code = publish_protected_control_store(
            &engine,
            STORE_OPERATOR_POLICY,
            Some(sample_policy.to_owned()),
            deadline,
            &cancel,
        )
        .await
        .err()
        .map(|err| err.code().to_owned());
        Ok(json!({ "req_code": req_code, "pub_code": pub_code }))
    });
    assert_eq!(
        by_store["result"],
        json!({
            "req_code": NOT_LEAD_DAEMON.name,
            "pub_code": NOT_LEAD_DAEMON.name,
        }),
        "{by_store}"
    );

    // 4. Unreadable/corrupt `group-store.sqlite`: both fail closed instead of
    //    treating the engine as standalone.
    let env_corrupt = goodfetch_test_support::TestEnv::new();
    let store_path = goodfetch_protocol::home::per_major(
        env_corrupt.home(),
        &ProductVersion::parse("0.4.0").unwrap(),
    )
    .join(store::STORE.file());
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    std::fs::write(&store_path, b"not a valid sqlite database").unwrap();
    let corrupt = run_without_peering_probe(&env_corrupt, move |engine| async move {
        assert!(super::peering::running(&engine).is_none());
        let cancel = CancellationToken::new();
        let deadline = engine.clock().now() + Duration::from_secs(1);
        let req_err = require_protected_action_allowed(&engine).await.is_err();
        let pub_err = publish_protected_control_store(
            &engine,
            STORE_OPERATOR_POLICY,
            Some(sample_policy.to_owned()),
            deadline,
            &cancel,
        )
        .await
        .is_err();
        Ok(json!({ "req_err": req_err, "pub_err": pub_err }))
    });
    assert_eq!(
        corrupt["result"],
        json!({ "req_err": true, "pub_err": true }),
        "{corrupt}"
    );
}
