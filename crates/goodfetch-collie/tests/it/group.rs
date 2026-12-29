//! The `group` commands through Collie's executable (spec 213, ADR 0055):
//! the group store is the Daemon's, so an Attached engine forwards each
//! `group.*` call to the major's Daemon, starting it when none runs. A
//! Daemon joins over loopback: each test home runs a Daemon of its own.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests write Operator policy files and read the Run index SQLite file from their own threads"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use data_encoding::BASE64;
use goodfetch_engine::home::Home;
use goodfetch_protocol::catalog::{ErrorGroup, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::group::PEER_PROTOCOL_VERSION;
use goodfetch_protocol::home::GROUP_STORE;
use goodfetch_protocol::refusals::{RefusalCase, Reply};
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Endpoint, EndpointRunner, Listener, ListenerKind, ListenerTls, Process,
    RuntimeFile, TestEnv, Toxiproxy, cli,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{Value, json};

use crate::daemon::{StopsTheDaemon, runtime_file, short_idle, wait_until_stopped};
use crate::endpoint::audit_verifier;
use crate::engine_choice::daemon_dispatched;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const LOCAL_PEER: &str = "127.0.0.1:0";

/// An authority key no group has: the SHA-256 form, of 32 zero bytes.
const NO_GROUPS_KEY: &str = "sha256/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// The one document `arguments` prints under `--json`, of `definition`.
fn answered(env: &TestEnv, arguments: &[&str], definition: &str) -> Value {
    let checked = cli(env, COLLIE)
        .args(arguments)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

/// The error code `arguments` fails with under `--json`.
fn refused(env: &TestEnv, arguments: &[&str]) -> Value {
    let checked = cli(env, COLLIE)
        .args(arguments)
        .arg("--json")
        .json("CommandFailed")
        .unwrap();
    assert_ne!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0]["error"]["code"].clone()
}

/// The one document `arguments` prints under `--json`, of `definition`, with
/// `BROWSERS_PATH_VARIABLE` pointed at `browsers`.
pub(crate) fn answered_with_browsers(
    env: &TestEnv,
    browsers: &str,
    arguments: &[&str],
    definition: &str,
) -> Value {
    let checked = cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .args(arguments)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

/// Starts a tracked Collie Daemon via `daemon launched` with
/// `BROWSERS_PATH_VARIABLE` set to `browsers`, waiting for its ready line.
pub(crate) fn spawn_launched_daemon(env: &TestEnv, browsers: &str) -> Process {
    let mut command = env.process_command(COLLIE);
    command
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .args(["daemon", "launched"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let proc = env.spawn(&mut command).unwrap();
    let mut ready_line = String::new();
    BufReader::new(proc.child().stdout.take().unwrap())
        .read_line(&mut ready_line)
        .unwrap();
    let _runtime: RuntimeFile = serde_json::from_str(&ready_line).unwrap();
    proc
}

/// Writes an Operator policy setting `politeness.sharing = "per_daemon"` so
/// a multi-member group test without a Valkey Politeness store is admitted.
pub(crate) fn allow_per_daemon_politeness(env: &TestEnv) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
    )
    .unwrap();
}

/// A test home whose Daemon idles for a minute, with no Operator policy.
fn bare_home() -> TestEnv {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    env
}

/// A test home whose Daemon idles for a minute, with Operator policy
/// permitting per-Daemon Politeness in a multi-member group.
fn home() -> TestEnv {
    let env = bare_home();
    allow_per_daemon_politeness(&env);
    env
}

/// Tests that reuse a peer address need it to stay free while the peer is down.
/// Give each nextest process its own host away from localhost and the
/// fixture aliases when Linux can verify that the host is local.
fn restartable_peer_bind() -> String {
    // Read the socket policy on the test thread. A nonlocal bind can
    // succeed even when dialing the candidate would use the default gateway.
    let requires_local_bind = cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/sys/net/ipv4/ip_nonlocal_bind")
            .is_ok_and(|value| value.trim() == "0");
    if !requires_local_bind {
        return LOCAL_PEER.to_owned();
    }
    let [_, high, middle, low] = std::process::id().to_be_bytes();
    let host = Ipv4Addr::new(127, high | 0x80, middle, low);
    let bind = SocketAddr::from((host, 0));

    // Some network namespaces have only 127.0.0.1. Probe the host alone.
    // The Daemon still chooses the port and must reclaim it on restart.
    #[expect(
        clippy::disallowed_types,
        reason = "the test checks its own loopback address outside the engine (ADR 0060)"
    )]
    let probe = std::net::TcpListener::bind(bind);
    match probe {
        Ok(_) => bind.to_string(),
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => LOCAL_PEER.to_owned(),
        Err(error) => panic!("checking the peer listener address {host}: {error}"),
    }
}

/// The arguments of `group join` to `lead` with `token`, pinning `key`,
/// as the Group member `name`.
fn join<'a>(lead: &'a str, token: &'a str, key: &'a str, name: &'a str) -> [&'a str; 12] {
    join_at(lead, token, key, name, LOCAL_PEER)
}

/// The arguments of `group join` of [`join`], listening for peer links at
/// `peer_address`.
fn join_at<'a>(
    lead: &'a str,
    token: &'a str,
    key: &'a str,
    name: &'a str,
    peer_address: &'a str,
) -> [&'a str; 12] {
    [
        "group",
        "join",
        "--lead",
        lead,
        "--token",
        token,
        "--authority-key",
        key,
        "--name",
        name,
        "--peer-address",
        peer_address,
    ]
}

/// What `group join` answers on `member`, joined as `name` with a token
/// the Lead Daemon `lead`, which `formed` answered, mints, listening for
/// peer links at `peer_address`.
fn joined_as(
    lead: &TestEnv,
    formed: &Value,
    member: &TestEnv,
    name: &str,
    peer_address: &str,
) -> Value {
    let minted = answered(lead, &["group", "token"], "JoinTokenMinted");
    answered(
        member,
        &join_at(
            formed["peer_address"].as_str().unwrap(),
            minted["token"].as_str().unwrap(),
            minted["authority_key"].as_str().unwrap(),
            name,
            peer_address,
        ),
        "GroupJoined",
    )
}

/// What `group join` answers on `member`, joined as `worker` with a token
/// the Lead Daemon `lead`, which `formed` answered, mints, listening for
/// peer links at `peer_address`.
fn joined(lead: &TestEnv, formed: &Value, member: &TestEnv, peer_address: &str) -> Value {
    joined_as(lead, formed, member, "worker", peer_address)
}

fn formed(env: &TestEnv, peer_address: &str) -> Value {
    answered(
        env,
        &[
            "group",
            "init",
            "--name",
            "lead",
            "--peer-address",
            peer_address,
        ],
        "GroupFormed",
    )
}

/// `group init` forms the group in the Daemon it starts, and `group token`
/// mints a join token there for that group's authority.
///
/// Covers: `command:group.init`, `command:group.token`
#[test]
fn group_init_and_token_run_on_the_daemon_for_one_authority() {
    let env = home();
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    let formed = formed(&env, LOCAL_PEER);
    let minted = answered(&env, &["group", "token"], "JoinTokenMinted");

    assert_eq!(
        (
            formed["lead_epoch"].as_u64(),
            &minted["authority_key"],
            ["group.init", "group.token"].map(|method| daemon_dispatched(&env, method)),
        ),
        (Some(1), &formed["authority_key"], [true; 2]),
    );
}

/// A Daemon joins the Lead Daemon's group over the peer link with a join
/// token and the authority key: before it, a wrong key, an address where
/// nothing listens and a taken name are refused, and leave the token
/// valid; after it, the token admits no other Daemon.
///
/// Covers: `command:group.join`, `operation:group.join`, `story:3-95`, `story:3-106`,
/// `error:authority_key_mismatch`, `error:group_lead_unreachable`,
/// `error:group_member_exists`, `error:join_token_refused`
#[test]
fn a_daemon_joins_the_lead_daemons_group_once_per_token() {
    let (lead, member, late) = (home(), home(), home());
    let _stops = [&lead, &member, &late].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let minted = answered(&lead, &["group", "token"], "JoinTokenMinted");
    let (address, token, key) = (
        formed["peer_address"].as_str().unwrap(),
        minted["token"].as_str().unwrap(),
        minted["authority_key"].as_str().unwrap(),
    );

    let before = [
        refused(&member, &join(address, token, NO_GROUPS_KEY, "worker")),
        refused(&member, &join("127.0.0.1:1", token, key, "worker")),
        refused(&member, &join(address, token, key, "lead")),
    ];
    let joined = answered(&member, &join(address, token, key, "worker"), "GroupJoined");
    let again = refused(&late, &join(address, token, key, "late"));

    assert_eq!(
        before.map(|code| code.as_str().unwrap().to_owned()),
        [
            "authority_key_mismatch",
            "group_lead_unreachable",
            "group_member_exists",
        ]
    );
    assert_eq!(
        (joined["lead_epoch"].as_u64(), again.as_str()),
        (Some(1), Some("join_token_refused"))
    );
    assert!(daemon_dispatched(&member, "group.join"));
}

/// A Group member leaves its group, which frees its name and its peer
/// listener's address for a join again; the Lead Daemon cannot leave, and
/// a Daemon in no group has none to leave.
///
/// Covers: `command:group.leave`, `operation:group.leave`, `error:lead_cannot_leave`,
/// `error:not_in_a_group`
#[test]
fn a_group_member_leaves_and_may_join_again() {
    let (lead, member) = (home(), home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let first = joined(&lead, &formed, &member, &restartable_peer_bind());
    let address = first["peer_address"].as_str().unwrap();

    let lead_leaves = refused(&lead, &["group", "leave"]);
    let left = answered(&member, &["group", "leave"], "GroupLeft");
    let again = refused(&member, &["group", "leave"]);
    let rejoined = joined(&lead, &formed, &member, address);

    assert_eq!(
        (
            lead_leaves.as_str(),
            left["name"].as_str(),
            again.as_str(),
            rejoined["peer_address"].as_str(),
        ),
        (
            Some("lead_cannot_leave"),
            Some("worker"),
            Some("not_in_a_group"),
            Some(address),
        )
    );
    assert!(daemon_dispatched(&member, "group.leave"));
}

/// The Lead Daemon revokes a Group member once, after which the member
/// leaves on its side alone, the Lead Daemon refusing its certificate; a
/// Group member revokes no one, and the Lead Daemon is not revoked.
///
/// Covers: `command:group.revoke`, `operation:group.revoke`, `error:group_member_unknown`,
/// `error:not_lead_daemon`, `error:lead_cannot_leave`
#[test]
fn the_lead_daemon_revokes_a_group_member_once() {
    let (lead, member) = (home(), home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    joined(&lead, &formed, &member, LOCAL_PEER);
    let revoke = |name| ["group", "revoke", "--name", name];

    let refusals = [
        refused(&member, &revoke("worker")),
        refused(&lead, &revoke("lead")),
    ];
    let revoked = answered(&lead, &revoke("worker"), "GroupMemberRevoked");
    let twice = refused(&lead, &revoke("worker"));
    let left = answered(&member, &["group", "leave"], "GroupLeft");

    assert_eq!(
        refusals.map(|code| code.as_str().unwrap().to_owned()),
        ["not_lead_daemon", "lead_cannot_leave"]
    );
    assert_eq!(
        (
            revoked["name"].as_str(),
            twice.as_str(),
            left["name"].as_str()
        ),
        (Some("worker"), Some("group_member_unknown"), Some("worker"))
    );
}

/// Stops `env`'s Daemon and waits until its serving lock is free so a
/// restart binds the same peer address cleanly.
fn stop_daemon(env: &TestEnv) {
    let output = cli(env, COLLIE).args(["daemon", "stop"]).run().unwrap();
    assert_eq!(output.exit, Some(0), "{output}");
    wait_until_stopped(env);
}

/// Three Daemons on loopback form a group with the per-test CA from
/// `group init`; after all three stop, the Lead Daemon refuses to act until
/// it exchanges lead epochs with a majority (2 of 3) or an operator confirms
/// it with `group lead --confirm`.
///
/// Covers: `command:group.lead`, `operation:group.lead`, `error:lead_unconfirmed`,
/// `story:3-106`, `story:3-108`
#[test]
fn three_daemons_form_a_group_and_confirm_lead_by_majority_or_operator() {
    let (lead, one, two) = (home(), home(), home());
    let _stops = [&lead, &one, &two].map(|env| StopsTheDaemon::of(env, COLLIE));
    let bind = restartable_peer_bind();
    let formed = formed(&lead, &bind);
    joined_as(&lead, &formed, &one, "worker-one", &bind);
    joined_as(&lead, &formed, &two, "worker-two", &bind);

    let initial = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    let worker_lead = refused(&one, &["group", "lead"]);
    assert_eq!(
        (
            initial["name"].as_str(),
            initial["lead_epoch"].as_u64(),
            initial["confirmed"].as_bool(),
            initial["confirmed_by_operator"].as_bool(),
            worker_lead.as_str(),
        ),
        (
            Some("lead"),
            Some(1),
            Some(true),
            Some(false),
            Some("not_lead_daemon")
        )
    );

    // Stop all three and restart only the Lead Daemon: with 1 of 3 reachable,
    // it stays unconfirmed and refuses `group token`.
    for env in [&two, &one, &lead] {
        stop_daemon(env);
    }
    let unconfirmed = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    let blocked = refused(&lead, &["group", "token"]);
    assert_eq!(
        (unconfirmed["confirmed"].as_bool(), blocked.as_str()),
        (Some(false), Some("lead_unconfirmed"))
    );

    // Restarting one Group member gives a 2-of-3 majority; the Lead Daemon
    // confirms automatically and mints tokens again.
    let started = cli(&one, COLLIE).args(["daemon", "start"]).run().unwrap();
    assert_eq!(started.exit, Some(0), "{started}");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut majority = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    while majority["confirmed"].as_bool() != Some(true) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        majority = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    }
    assert_eq!(
        (
            majority["confirmed"].as_bool(),
            majority["confirmed_by_operator"].as_bool()
        ),
        (Some(true), Some(false))
    );
    let _minted = answered(&lead, &["group", "token"], "JoinTokenMinted");

    // Isolated again after stopping both: `group lead --confirm` confirms by
    // hand with the required warning and unblocks `group token`.
    stop_daemon(&one);
    stop_daemon(&lead);
    assert_eq!(
        refused(&lead, &["group", "token"]).as_str(),
        Some("lead_unconfirmed")
    );
    let confirmed = answered(&lead, &["group", "lead", "--confirm"], "GroupLeadStatus");
    assert_eq!(
        (
            confirmed["confirmed"].as_bool(),
            confirmed["confirmed_by_operator"].as_bool(),
            confirmed["warning"].as_str().is_some_and(|w| !w.is_empty()),
        ),
        (Some(true), Some(true), true)
    );
    let _minted = answered(&lead, &["group", "token"], "JoinTokenMinted");
}

/// A group of more than one Group member is refused without a Politeness store
/// or `politeness.sharing = "per_daemon"` in the Operator policy; user
/// configuration alone is not enough, and the refusal leaves the join token
/// valid once the Operator policy permits it.
///
/// Covers: `error:group_politeness_unshared`, `story:3-106`
#[test]
fn a_second_member_is_refused_without_shared_politeness_or_operator_policy() {
    let (lead, member) = (bare_home(), bare_home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, &restartable_peer_bind());
    let minted = answered(&lead, &["group", "token"], "JoinTokenMinted");
    let (address, token, key) = (
        formed["peer_address"].as_str().unwrap(),
        minted["token"].as_str().unwrap(),
        minted["authority_key"].as_str().unwrap(),
    );

    // Default settings refuse the second member without spending the token.
    let without_policy = refused(&member, &join(address, token, key, "worker"));
    assert_eq!(without_policy.as_str(), Some("group_politeness_unshared"));

    // User configuration `politeness.sharing = "per_daemon"` is not enough:
    // only the Operator policy (or `politeness.store`) allows a multi-member
    // group without shared Politeness.
    lead.user_configuration("daemon.idle_timeout = 60000\npoliteness.sharing = \"per_daemon\"\n");
    stop_daemon(&lead);
    let _lead_up = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    let user_config_only = refused(&member, &join(address, token, key, "worker"));
    assert_eq!(user_config_only.as_str(), Some("group_politeness_unshared"));

    // Adding `politeness.sharing = "per_daemon"` in Operator policy lets the
    // same join token succeed.
    allow_per_daemon_politeness(&lead);
    stop_daemon(&lead);
    let _lead_up = answered(&lead, &["group", "lead"], "GroupLeadStatus");
    let admitted = answered(&member, &join(address, token, key, "worker"), "GroupJoined");
    assert_eq!(admitted["lead_epoch"].as_u64(), Some(1));
}

/// Reads `(owner_json, presence)` for `run_id` from `env`'s Run index SQLite file.
fn run_index_owner(env: &TestEnv, run_id: &str) -> Option<(Option<Value>, String)> {
    let version = ProductVersion::parse(VERSION).unwrap();
    let path = Home::new(env.home().to_path_buf()).run_index(&version);
    let connection = rusqlite::Connection::open(path).ok()?;
    connection
        .query_row(
            "SELECT owner, presence FROM runs WHERE run_id = ?1",
            [run_id],
            |row| {
                let owner: Option<String> = row.get(0)?;
                let presence: String = row.get(1)?;
                Ok((owner.and_then(|s| serde_json::from_str(&s).ok()), presence))
            },
        )
        .ok()
}

/// A Group member feeds the Lead Daemon's group Run index with rows naming
/// that member as `owner`, and `runs reindex` on the Group member re-reports
/// its runs to the Lead Daemon.
///
/// Covers: `story:3-106`
#[test]
fn a_group_member_feeds_the_lead_daemons_run_index_and_runs_reindex_re_reports() {
    let (lead, member) = (home(), home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let _joined = joined(&lead, &formed, &member, LOCAL_PEER);

    // Start and finish a Run on the member's Daemon so its local Run index
    // writes a row and feeds it to the Lead Daemon.
    let runtime = RuntimeFile::read(&runtime_file(&member)).unwrap();
    let mut client = DaemonClient::connect(&runtime.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .token(&runtime.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": "group-run-1", "group_member": "worker" }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let finished = client.call(2, "run.finish", &json!({ "run_id": "group-run-1" }));
    assert!(finished.get("result").is_some(), "{finished}");
    drop(client);

    // Wait for the live feed to deliver the row to the Lead Daemon's Run index.
    let expected_owner = Some(json!({ "group_member": "worker" }));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = run_index_owner(&lead, "group-run-1");
    while seen.as_ref().and_then(|(o, _)| o.as_ref()) != expected_owner.as_ref()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
        seen = run_index_owner(&lead, "group-run-1");
    }
    assert_eq!(seen, Some((expected_owner.clone(), "present".to_owned())));

    let listed = answered(&lead, &["run", "list"], "RunList");
    assert!(
        listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["run_id"] == json!("group-run-1")),
        "Lead Daemon run.list should include the member's Run: {listed}"
    );

    // Rebuilding the Lead Daemon's own index marks remote rows missing (their
    // folders live on the member). Running `runs reindex` on the member
    // re-reports them back to the Lead Daemon as present with `owner = worker`.
    let lead_reindexed = answered(&lead, &["runs", "reindex"], "RunsReindexOutput");
    assert_eq!(lead_reindexed["missing"].as_u64(), Some(1));
    assert_eq!(
        run_index_owner(&lead, "group-run-1"),
        Some((None, "missing".to_owned()))
    );

    let member_reindexed = answered(&member, &["runs", "reindex"], "RunsReindexOutput");
    assert_eq!(member_reindexed["present"].as_u64(), Some(1));
    assert_eq!(
        run_index_owner(&lead, "group-run-1"),
        Some((expected_owner, "present".to_owned()))
    );
}

/// Reads `(key_der, cert_der, ca_der, lead_server_name)` from `env`'s group store.
fn stored_peer_identity(env: &TestEnv) -> (Vec<u8>, Vec<u8>, Vec<u8>, String) {
    let version = ProductVersion::parse(VERSION).unwrap();
    let path = Home::new(env.home().to_path_buf())
        .per_major(&version)
        .join(GROUP_STORE);
    let connection = rusqlite::Connection::open(path).unwrap();
    let (key, cert, authority, lead_name): (String, String, String, String) = connection
        .query_row(
            "SELECT key, certificate, authority, lead_name FROM identity WHERE only = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    (
        BASE64.decode(key.as_bytes()).unwrap(),
        BASE64.decode(cert.as_bytes()).unwrap(),
        BASE64.decode(authority.as_bytes()).unwrap(),
        format!("{lead_name}.group.goodfetch.invalid"),
    )
}

/// Reads `(authority_name, ca_key_der)` from a Lead Daemon's group store.
fn stored_authority(env: &TestEnv) -> (String, Vec<u8>) {
    let version = ProductVersion::parse(VERSION).unwrap();
    let path = Home::new(env.home().to_path_buf())
        .per_major(&version)
        .join(GROUP_STORE);
    let connection = rusqlite::Connection::open(path).unwrap();
    let (name, key): (String, String) = connection
        .query_row(
            "SELECT name, key FROM authority WHERE only = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (name, BASE64.decode(key.as_bytes()).unwrap())
}

/// Signs a client certificate `(cert_der, key_der)` with `issuer` over the
/// given validity window.
fn sign_client_cert(
    issuer: &rcgen::Issuer<'_, rcgen::KeyPair>,
    name: &str,
    not_before: SystemTime,
    not_after: SystemTime,
) -> (Vec<u8>, Vec<u8>) {
    let mut params =
        rcgen::CertificateParams::new(vec![format!("{name}.group.goodfetch.invalid")]).unwrap();
    params.not_before = not_before.into();
    params.not_after = not_after.into();
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = params.signed_by(&key, issuer).unwrap();
    (cert.der().to_vec(), key.serialize_der())
}

/// Opens a live mutual-TLS peer link with `cert_der`/`key_der`, completes
/// `hello`, and returns the open stream so a test can observe it close on
/// revocation (ADR 0055, issue 670).
#[expect(
    clippy::disallowed_types,
    reason = "test opens a raw TCP link directly to the live peer listener to verify revocation closes existing links"
)]
fn open_live_peer_link(
    address: SocketAddr,
    lead_name: &str,
    ca_der: &[u8],
    cert_der: &[u8],
    key_der: &[u8],
    hello: &serde_json::Map<String, Value>,
) -> BufReader<StreamOwned<ClientConnection, std::net::TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der.to_vec())).unwrap();
    let config = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(goodfetch_test_support::ring_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(
                vec![CertificateDer::from(cert_der.to_vec())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der.to_vec())),
            )
            .unwrap(),
    );
    let tcp = std::net::TcpStream::connect(address).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let server_name = ServerName::try_from(lead_name.to_owned()).unwrap();
    let mut tls = StreamOwned::new(ClientConnection::new(config, server_name).unwrap(), tcp);
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": Value::Object(hello.clone()),
    });
    writeln!(tls, "{request}").unwrap();
    tls.flush().unwrap();
    let mut reader = BufReader::new(tls);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert!(reply.get("result").is_some(), "live peer hello: {reply}");
    reader
}

/// The peer link is a column of the endpoint table (ADR 0067): it accepts a
/// valid Group member certificate and refuses another group's CA, a revoked
/// Group member, an expired certificate, a plain connection and a non-`hello`
/// first message, recording every refusal in the Audit log; revoking a Group
/// member closes its existing open link and refuses subsequent connections.
///
/// Covers: `story:3-106`, `story:3-108`, `story:4-21`, `story:4-30`
#[test]
fn the_peer_link_passes_its_column_of_the_endpoint_table() {
    let (lead, valid, to_revoke) = (home(), home(), home());
    let _stops = [&lead, &valid, &to_revoke].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let address: SocketAddr = formed["peer_address"].as_str().unwrap().parse().unwrap();
    let _ = joined_as(&lead, &formed, &valid, "valid-member", LOCAL_PEER);
    let _ = joined_as(&lead, &formed, &to_revoke, "revoked-member", LOCAL_PEER);

    let hello = json!({
        "protocol_version": PEER_PROTOCOL_VERSION,
        "product": Product::Collie,
        "product_version": VERSION,
        "lead_epoch": 1,
    })
    .as_object()
    .unwrap()
    .clone();

    let (valid_key, valid_cert, ca_cert, lead_name) = stored_peer_identity(&valid);
    let (revoked_key, revoked_cert, _, _) = stored_peer_identity(&to_revoke);
    let mut open_revoked_link = open_live_peer_link(
        address,
        &lead_name,
        &ca_cert,
        &revoked_cert,
        &revoked_key,
        &hello,
    );
    let _ = answered(
        &lead,
        &["group", "revoke", "--name", "revoked-member"],
        "GroupMemberRevoked",
    );
    let mut closed_buf = String::new();
    match open_revoked_link.read_line(&mut closed_buf) {
        Ok(0) => {}
        Err(error)
            if error.kind() != std::io::ErrorKind::WouldBlock
                && error.kind() != std::io::ErrorKind::TimedOut => {}
        other => panic!(
            "revoking a Group member must close its existing peer link, got {other:?} (buf={closed_buf:?})"
        ),
    }

    // Expired certificate signed by the group's own authority.
    let (ca_name, ca_key_der) = stored_authority(&lead);
    let ca_key = rcgen::KeyPair::try_from(&PrivatePkcs8KeyDer::from(ca_key_der)).unwrap();
    let mut group_ca_params = rcgen::CertificateParams::default();
    group_ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, ca_name);
    group_ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    group_ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    let group_issuer = rcgen::Issuer::new(group_ca_params, ca_key);
    let now = SystemTime::now();
    let (expired_cert, expired_key) = sign_client_cert(
        &group_issuer,
        "expired-member",
        now - Duration::from_hours(72),
        now - Duration::from_hours(24),
    );

    // Certificate signed by another group's authority.
    let mut other_params = rcgen::CertificateParams::default();
    other_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let other_ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let other_issuer = rcgen::Issuer::new(other_params, other_ca_key);
    let (unknown_cert, unknown_key) = sign_client_cert(
        &other_issuer,
        "stranger",
        now - Duration::from_hours(1),
        now + Duration::from_hours(24),
    );

    let tls = ListenerTls::new(lead_name, ca_cert).with_client_certificate(valid_cert, valid_key);
    let listener = Listener::new(
        ListenerKind::PeerLink,
        Endpoint::PeerLink { address, hello },
        "",
    )
    .over_tls(tls)
    .with_unknown_authority_certificate(unknown_cert, unknown_key)
    .with_revoked_certificate(revoked_cert, revoked_key)
    .with_expired_certificate(expired_cert, expired_key);

    let ran = EndpointRunner::new(audit_verifier(&lead, "peer_link")).run(&listener);
    assert_eq!(ran, Ok(()));
}

/// Every generated peer-protocol refusal case for Collie (ADR 0066) gets its
/// expected reply over mutual TLS against Collie's live Lead Daemon executable,
/// and a refused `hello` closes the peer link.
///
/// Covers: `story:3-95`, `story:3-108`, `format:peer-protocol`
#[test]
fn refused_peer_versions_are_refused_in_reply_to_hello_by_collie() {
    let (lead, member) = (home(), home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let address: SocketAddr = formed["peer_address"].as_str().unwrap().parse().unwrap();
    let _ = joined(&lead, &formed, &member, LOCAL_PEER);

    let (key_der, cert_der, ca_der, lead_name) = stored_peer_identity(&member);
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der)).unwrap();
    let config = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(goodfetch_test_support::ring_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .unwrap(),
    );

    let cases_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../goodfetch-protocol/generated/refusals/peer-protocol");
    let mut checked = 0usize;
    for entry in std::fs::read_dir(&cases_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let case: RefusalCase = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let fabricated = case.hello.clone().unwrap();
        if fabricated.engine != Product::Collie {
            continue;
        }
        #[expect(
            clippy::disallowed_types,
            reason = "test opens a raw TCP link directly to the live peer listener to send fabricated refusal cases"
        )]
        let tcp = std::net::TcpStream::connect(address).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let server_name = ServerName::try_from(lead_name.clone()).unwrap();
        let mut tls = StreamOwned::new(
            ClientConnection::new(Arc::clone(&config), server_name).unwrap(),
            tcp,
        );
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": case.found,
                "product": fabricated.needs.unwrap(),
                "product_version": VERSION,
                "lead_epoch": 1,
            },
        });
        writeln!(tls, "{request}").unwrap();
        tls.flush().unwrap();

        let mut reader = BufReader::new(tls);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        match fabricated.reply {
            Reply::Accepted { protocol_version } => {
                assert_eq!(
                    reply["result"]["protocol_version"],
                    json!(protocol_version),
                    "{path:?}: {reply:#}"
                );
            }
            Reply::Refused { error_code } => {
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!(error_code),
                    "{path:?}: {reply:#}"
                );
                let mut trailing = String::new();
                let eof = reader.read_line(&mut trailing).unwrap_or(0);
                assert_eq!(eof, 0, "refused hello must close the peer link: {trailing}");
            }
        }
        checked += 1;
    }
    assert!(checked > 0, "expected Collie peer-protocol refusal cases");
}

/// Toxiproxy partitions one Group member from its Lead Daemon in multi-process
/// tests (ADR 0060): while partitioned, `group leave` fails with
/// `group_lead_unreachable` and the member stays in the group; once healed,
/// `group leave` succeeds.
///
/// Covers: `story:3-106`
#[test]
fn toxiproxy_partition_blocks_a_group_member_until_healed() {
    let (lead, member) = (home(), home());
    let _stops = [&lead, &member].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let lead_addr: SocketAddr = formed["peer_address"].as_str().unwrap().parse().unwrap();

    let toxiproxy = Toxiproxy::start(&lead).unwrap();
    let proxied = toxiproxy
        .proxy("peer-to-lead", lead_addr, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .unwrap();
    let minted = answered(&lead, &["group", "token"], "JoinTokenMinted");
    let _joined = answered(
        &member,
        &join(
            &proxied.to_string(),
            minted["token"].as_str().unwrap(),
            minted["authority_key"].as_str().unwrap(),
            "partitioned",
        ),
        "GroupJoined",
    );

    toxiproxy.partition("peer-to-lead").unwrap();
    let while_partitioned = refused(&member, &["group", "leave"]);
    assert_eq!(while_partitioned.as_str(), Some("group_lead_unreachable"));

    toxiproxy.heal("peer-to-lead").unwrap();
    let after_heal = answered(&member, &["group", "leave"], "GroupLeft");
    assert_eq!(after_heal["name"].as_str(), Some("partitioned"));
}

fn setting_of(doc: &Value, key: &str) -> Option<(Value, String)> {
    doc["settings"].as_array()?.iter().find_map(|entry| {
        (entry["key"].as_str() == Some(key)).then(|| {
            (
                entry["value"].clone(),
                entry["layer"].as_str().unwrap_or_default().to_owned(),
            )
        })
    })
}

fn wait_for_explained_setting(env: &TestEnv, key: &str, expected: &Value, layer: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let doc = answered(env, &["config", "explain"], "SettingsExplanation");
        if setting_of(&doc, key) == Some((expected.clone(), layer.to_owned())) {
            return doc;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("setting {key} did not reach {expected} ({layer})");
}

/// Lead Daemon replicates Operator policy and user configuration to every
/// Group member; `[group_member.<name>]` machine-specific settings apply only
/// on that Group member, and live `config.user_write` updates on the Lead
/// Daemon propagate to joined Group members (ADR 0055, issue 243).
///
/// Covers: `story:3-93`, `story:3-107`, `setting:browser.executable_path`
#[test]
fn lead_replicates_policy_and_user_configuration_with_group_member_scope() {
    let lead = bare_home();
    let worker = bare_home();
    let _stops = [&lead, &worker].map(|env| StopsTheDaemon::of(env, COLLIE));

    let lead_layout = HomeLayout::of(lead.home());
    std::fs::create_dir_all(lead_layout.per_major()).unwrap();
    std::fs::write(
        lead_layout.operator_policy(),
        r#"version = "0.1"

[settings.politeness]
sharing = "per_daemon"

[settings.timeout]
navigation = 45000

[group_member.worker-a.browser]
executable_path = "/opt/browsers/worker-a"

[group_member.worker-b.browser]
executable_path = "/opt/browsers/worker-b"
"#,
    )
    .unwrap();
    lead.append_user_configuration("timeout.action = 12000\n");

    let formed = formed(&lead, LOCAL_PEER);
    let minted = answered(&lead, &["group", "token"], "JoinTokenMinted");
    let _joined = answered(
        &worker,
        &join(
            formed["peer_address"].as_str().unwrap(),
            minted["token"].as_str().unwrap(),
            minted["authority_key"].as_str().unwrap(),
            "worker-a",
        ),
        "GroupJoined",
    );

    let explained = wait_for_explained_setting(
        &worker,
        "browser.executable_path",
        &json!("/opt/browsers/worker-a"),
        "group_member",
    );
    assert_eq!(
        setting_of(&explained, "timeout.navigation"),
        Some((json!(45_000), "operator_policy".to_owned()))
    );
    assert_eq!(
        setting_of(&explained, "timeout.action"),
        Some((json!(12_000), "user_configuration".to_owned()))
    );

    let lead_runtime = RuntimeFile::read(&runtime_file(&lead)).unwrap();
    let mut client = DaemonClient::connect(&lead_runtime.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(goodfetch_protocol::connection::Surface::Cli)
            .token(&lead_runtime.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    let written = client.call(
        1,
        "config.user_write",
        &json!({ "changes": [{ "key": "timeout.action", "value": 18_000 }] }),
    );
    assert!(written.get("result").is_some(), "{written}");
    drop(client);

    wait_for_explained_setting(
        &worker,
        "timeout.action",
        &json!(18_000),
        "user_configuration",
    );
}

fn start_and_checkpoint_runs(env: &TestEnv, member: &str, run_ids: &[&str]) {
    let rt = RuntimeFile::read(&runtime_file(env)).unwrap();
    let mut client = DaemonClient::connect(&rt.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(goodfetch_protocol::connection::Surface::Cli)
            .token(&rt.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    let mut next_id = 1_i64;
    for run_id in run_ids {
        let started = client.call(
            next_id,
            "run.start",
            &json!({ "run_id": run_id, "group_member": member }),
        );
        next_id += 1;
        assert!(started.get("result").is_some(), "{run_id}: {started}");
        let saved = client.call(
            next_id,
            "key_value_store.set",
            &json!({ "run_id": run_id, "key": "state", "value": run_id }),
        );
        next_id += 1;
        assert!(saved.get("result").is_some(), "{run_id} kv.set: {saved}");
        let cp = client.call(next_id, "run.checkpoint", &json!({ "run_id": run_id }));
        next_id += 1;
        assert!(cp.get("result").is_some(), "{run_id} checkpoint: {cp}");
    }
}

fn wait_for_member_owners(lead: &TestEnv, member: &str, run_ids: &[&str]) {
    let expected = Some(Some(json!({ "group_member": member })));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if run_ids
            .iter()
            .all(|id| run_index_owner(lead, id).map(|(o, _)| o) == expected)
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("Lead Run index did not assign {run_ids:?} to {member} in time");
}

fn form_three_member_group(lead: &TestEnv, worker_a: &TestEnv, worker_b: &TestEnv) {
    let bind = restartable_peer_bind();
    let formed = formed(lead, &bind);
    let lead_peer = formed["peer_address"].as_str().unwrap();
    let auth_key = formed["authority_key"].as_str().unwrap();

    for (env, name) in [(worker_a, "worker-a"), (worker_b, "worker-b")] {
        let minted = answered(lead, &["group", "token"], "JoinTokenMinted");
        let token = minted["token"].as_str().unwrap();
        answered(
            env,
            &join_at(lead_peer, token, auth_key, name, &bind),
            "GroupJoined",
        );
    }
}

/// A removed Group member's checkpointed Run left on its kept volume can be
/// brought into a remaining Group member with `runs adopt`, while restarting a
/// Group member resumes only the Runs the group Run index still assigns to it
/// (ADR 0055, issue 245).
///
/// Covers: `story:3-111`, `command:runs.adopt`
#[test]
fn runs_adopt_brings_leftover_run_into_group_and_restarted_member_resumes_only_assigned() {
    let (lead, worker_a, worker_b) = (home(), bare_home(), bare_home());
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&worker_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&worker_b, COLLIE);

    form_three_member_group(&lead, &worker_a, &worker_b);

    start_and_checkpoint_runs(&worker_a, "worker-a", &["adopt-me-1", "stay-on-a-1"]);
    wait_for_member_owners(&lead, "worker-a", &["adopt-me-1", "stay-on-a-1"]);

    // Stop worker-a as a restart/outage (without `group leave`): both Runs stay
    // checkpointed on worker-a's kept volume and assigned to worker-a.
    let stopped = answered(&worker_a, &["daemon", "stop"], "DaemonStatus");
    assert!(stopped["pid"].is_null(), "{stopped}");

    // Adopt ONLY `adopt-me-1` from worker-a's kept volume into another Group member!
    let version = ProductVersion::parse(VERSION).unwrap();
    let adopt_folder = Home::new(worker_a.home().to_path_buf())
        .runs(&version)
        .join("adopt-me-1");
    let adopted = answered(
        &worker_b,
        &[
            "runs",
            "adopt",
            "--from-member",
            "worker-a",
            adopt_folder.to_str().unwrap(),
        ],
        "RunsAdoptOutput",
    );
    let adopted_list = adopted["adopted"].as_array().unwrap();
    assert_eq!(adopted_list.len(), 1, "{adopted}");
    assert_eq!(adopted_list[0]["run_id"], json!("adopt-me-1"));
    let new_owner = adopted_list[0]["owner"].as_str().unwrap().to_owned();
    assert!(
        new_owner == "lead" || new_owner == "worker-b",
        "adopted run must move to a remaining member: {adopted}"
    );
    assert!(
        adopted_list[0]["run_epoch"].as_u64().unwrap() >= 2,
        "adopted run must take the next run epoch: {adopted}"
    );

    // Re-running `runs adopt` on the same folder skips the already-adopted Run.
    let adopted_again = answered(
        &worker_b,
        &[
            "runs",
            "adopt",
            "--from-member",
            "worker-a",
            adopt_folder.to_str().unwrap(),
        ],
        "RunsAdoptOutput",
    );
    assert_eq!(adopted_again["adopted"].as_array().unwrap().len(), 0);
    assert_eq!(
        adopted_again["skipped"],
        json!(["adopt-me-1"]),
        "{adopted_again}"
    );

    // Restart worker-a: it resumes ONLY `stay-on-a-1` (still assigned to it),
    // NOT `adopt-me-1` (now owned by `new_owner`), so `adopt-me-1` never runs twice!
    let restarted = answered(&worker_a, &["daemon", "start"], "DaemonStatus");
    assert!(restarted["pid"].is_number(), "{restarted}");

    assert_eq!(
        run_index_owner(&lead, "adopt-me-1").map(|(o, _)| o),
        Some(Some(json!({ "group_member": new_owner }))),
        "restarted worker-a must not hijack adopt-me-1 back"
    );
    assert_eq!(
        run_index_owner(&lead, "stay-on-a-1").map(|(o, _)| o),
        Some(Some(json!({ "group_member": "worker-a" }))),
        "restarted worker-a keeps stay-on-a-1 assigned to it"
    );
}

/// Forwarding a unary Client RPC from the Lead Daemon to a stopped non-Lead
/// Group member emits `group_member_unreachable` (`Unavailable`,
/// `retryable: true`) with Group-member-scoped prose rather than
/// `group_lead_unreachable` (issue 4427).
///
/// Covers: `error:group_member_unreachable`
#[test]
fn unreachable_group_member_rpc_forward_emits_group_member_unreachable() {
    let (lead, worker_a) = (home(), home());
    let _stops = [&lead, &worker_a].map(|env| StopsTheDaemon::of(env, COLLIE));
    let formed = formed(&lead, LOCAL_PEER);
    let joined_a = joined_as(
        &lead,
        &formed,
        &worker_a,
        "worker-a",
        &restartable_peer_bind(),
    );
    let worker_peer_address = joined_a["peer_address"].as_str().unwrap().to_owned();

    let worker_rt = RuntimeFile::read(&runtime_file(&worker_a)).unwrap();
    let mut worker_client = DaemonClient::connect(&worker_rt.endpoint);
    let hello = worker_client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .token(&worker_rt.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    let started = worker_client.call(
        1,
        "run.start",
        &json!({ "run_id": "unreachable-member-run-1", "group_member": "worker-a" }),
    );
    assert!(started.get("result").is_some(), "{started}");
    drop(worker_client);

    wait_for_member_owners(&lead, "worker-a", &["unreachable-member-run-1"]);

    stop_daemon(&worker_a);

    let lead_rt = RuntimeFile::read(&runtime_file(&lead)).unwrap();
    let mut lead_client = DaemonClient::connect(&lead_rt.endpoint);
    let lead_hello = lead_client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .token(&lead_rt.token),
    );
    assert!(lead_hello.get("result").is_some(), "{lead_hello}");
    let reply = lead_client.call(
        1,
        "key_value_store.get",
        &json!({ "run_id": "unreachable-member-run-1", "key": "state" }),
    );
    let error = reply.get("error").unwrap_or_else(|| {
        panic!("expected JSON-RPC error forwarding to stopped worker-a, got {reply}")
    });
    assert_eq!(
        error["data"]["code"],
        json!("group_member_unreachable"),
        "{reply}"
    );
    assert_eq!(
        error["code"],
        json!(ErrorGroup::Unavailable.json_rpc_class()),
        "{reply}"
    );
    assert_eq!(error["data"]["retryable"], json!(true), "{reply}");
    let message = error["message"].as_str().unwrap_or_default();
    let expected_prose = format!("No Group member answered at `{worker_peer_address}`:");
    assert!(
        message.contains(&expected_prose),
        "expected message containing `{expected_prose}`, got `{message}` ({reply})"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test picks a free loopback port and opens WebSocket channels"
)]
fn free_loopback_address() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test opens a WebSocket channel to the Daemon's Live view listener"
)]
fn open_live_view_ws(
    address: SocketAddr,
    token: &str,
    session: &str,
) -> tungstenite::WebSocket<std::net::TcpStream> {
    let request = tungstenite::http::Request::builder()
        .uri(format!(
            "ws://{address}{}",
            goodfetch_protocol::live_view::CHANNEL_PATH
        ))
        .header("Host", address.to_string())
        .header("Origin", format!("http://{address}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .unwrap();
    let stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let (mut socket, _) = tungstenite::client(request, stream).unwrap();
    let open = json!({
        "kind": "open",
        "token": token,
        "session": session,
        "screen": { "width": 640, "height": 480, "device_pixel_ratio": 1.0 },
    });
    socket
        .send(tungstenite::Message::Text(open.to_string().into()))
        .unwrap();
    socket
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test reads JSON frames from a Live view WebSocket channel"
)]
fn read_ws_json(socket: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Option<Value> {
    loop {
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                return Some(serde_json::from_str(&text).unwrap());
            }
            Ok(tungstenite::Message::Ping(bytes)) => {
                let _ = socket.send(tungstenite::Message::Pong(bytes));
            }
            Ok(tungstenite::Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

fn start_group_page(env: &TestEnv, member: &str, run_id: &str) -> String {
    let rt = RuntimeFile::read(&runtime_file(env)).unwrap();
    let mut client = DaemonClient::connect_within(&rt.endpoint, Duration::from_secs(30));
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(goodfetch_protocol::connection::Surface::Cli)
            .token(&rt.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "group_member": member }),
    );
    assert!(started.get("result").is_some(), "{run_id}: {started}");
    let page = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    page["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected session_id for {run_id}: {page}"))
        .to_owned()
}

fn assert_group_events_redirect_and_forward(
    lead: &TestEnv,
    adv_url: &str,
    run_adv: &str,
    run_plain: &str,
) {
    let lead_rt = RuntimeFile::read(&runtime_file(lead)).unwrap();
    let mut client = DaemonClient::connect_within(&lead_rt.endpoint, Duration::from_secs(20));
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(goodfetch_protocol::connection::Surface::Cli)
            .token(&lead_rt.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");

    // Event stream for advertised member redirects to its `daemon.advertise_url`.
    let sub_adv = client.call(1, "events.subscribe", &json!({ "run_id": run_adv }));
    assert_eq!(
        sub_adv["result"]["redirect"]["url"].as_str(),
        Some(adv_url),
        "events.subscribe must redirect to worker-adv's advertise_url: {sub_adv}"
    );
    assert_eq!(
        sub_adv["result"]["redirect"]["owner"].as_str(),
        Some("worker-adv")
    );

    // Event stream for unadvertised member forwards live events over the peer link.
    // Pass a foreign `after` so `events.resync` arrives once the forwarded
    // subscription is active on worker-plain before triggering `run.finish`.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "events.subscribe",
        "params": {
            "run_id": run_plain,
            "after": { "engine_instance": "foreign-instance", "position": 1 },
        },
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": 2, "credits": 8 },
    }));
    let resync_msg = client.next().expect("expected forwarded events.resync");
    assert_eq!(
        resync_msg["method"],
        json!("$/events"),
        "expected $/events resync: {resync_msg}"
    );

    let mut trigger = DaemonClient::connect_within(&lead_rt.endpoint, Duration::from_secs(20));
    let _ = trigger.open(
        &Hello::needing(Product::Collie)
            .id("trigger")
            .surface(goodfetch_protocol::connection::Surface::Cli)
            .token(&lead_rt.token),
    );
    let finished = trigger.call(1, "run.finish", &json!({ "run_id": run_plain }));
    assert!(finished.get("result").is_some(), "{finished}");
    drop(trigger);

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_axes_changed = false;
    while Instant::now() < deadline {
        let Some(msg) = client.next() else {
            break;
        };
        if msg.get("method").and_then(Value::as_str) == Some("$/events") {
            let events = msg["params"]["events"].as_array().unwrap();
            if events.iter().any(|ev| {
                ev["event"] == json!("run.axes_changed") && ev["data"]["run_id"] == json!(run_plain)
            }) {
                saw_axes_changed = true;
                break;
            }
        }
    }
    assert!(
        saw_axes_changed,
        "expected forwarded run.axes_changed event from worker-plain"
    );
}

/// Live view and event streams follow a Group member's redirect (with a
/// single-use, session-scoped Live view channel token) when `advertise_url` is
/// set, and forward/relay over the peer link when unset (ADRs 0055 and 0149).
///
/// Covers: story:12-117
#[test]
fn live_view_and_event_streams_redirect_when_advertised_and_forward_otherwise() {
    let lead = TestEnv::new();
    let worker_adv = TestEnv::new();
    let worker_plain = TestEnv::new();
    let cache = goodfetch_test_support::browser_cache(&lead).unwrap();
    let browsers = cache.to_str().unwrap();

    let lead_lv = free_loopback_address();
    let adv_lv = free_loopback_address();
    let plain_lv = free_loopback_address();
    let adv_url = format!("http://{adv_lv}");

    for (env, lv_addr) in [
        (&lead, lead_lv),
        (&worker_adv, adv_lv),
        (&worker_plain, plain_lv),
    ] {
        let layout = HomeLayout::of(env.home());
        std::fs::create_dir_all(layout.per_major()).unwrap();
        env.user_configuration(&format!(
            "daemon.idle_timeout = 60000\ndaemon.address = \"{lv_addr}\"\n"
        ));
    }
    let lead_layout = HomeLayout::of(lead.home());
    std::fs::write(
        lead_layout.operator_policy(),
        format!(
            "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n\n[group_member.worker-adv.daemon]\nadvertise_url = \"{adv_url}\"\n"
        ),
    )
    .unwrap();

    let _proc_lead = spawn_launched_daemon(&lead, browsers);
    let _proc_adv = spawn_launched_daemon(&worker_adv, browsers);
    let _proc_plain = spawn_launched_daemon(&worker_plain, browsers);
    let _stops = [&lead, &worker_adv, &worker_plain].map(|env| StopsTheDaemon::of(env, COLLIE));

    let formed = answered_with_browsers(
        &lead,
        browsers,
        &[
            "group",
            "init",
            "--name",
            "lead",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let lead_peer = formed["peer_address"].as_str().unwrap();
    let auth_key = formed["authority_key"].as_str().unwrap();
    for (env, name) in [(&worker_adv, "worker-adv"), (&worker_plain, "worker-plain")] {
        let minted =
            answered_with_browsers(&lead, browsers, &["group", "token"], "JoinTokenMinted");
        let _ = answered_with_browsers(
            env,
            browsers,
            &join(lead_peer, minted["token"].as_str().unwrap(), auth_key, name),
            "GroupJoined",
        );
    }

    // Wait for Lead's replicated Operator policy (`advertise_url`) to reach worker-adv
    // and for worker-adv's headroom/capability report to populate Lead's directory.
    wait_for_explained_setting(
        &worker_adv,
        "daemon.advertise_url",
        &json!(adv_url),
        "group_member",
    );

    let session_adv = start_group_page(&lead, "worker-adv", "run-stream-adv");
    let session_plain = start_group_page(&lead, "worker-plain", "run-stream-plain");
    wait_for_member_owners(&lead, "worker-adv", &["run-stream-adv"]);
    wait_for_member_owners(&lead, "worker-plain", &["run-stream-plain"]);

    // Live view redirect: connect to lead for worker-adv's Session -> Redirect with single-use token.
    let lead_rt = RuntimeFile::read(&runtime_file(&lead)).unwrap();
    let mut redirect_ws = open_live_view_ws(lead_lv, &lead_rt.token, &session_adv);
    let redirected = read_ws_json(&mut redirect_ws).expect("expected Redirect message");
    assert_eq!(redirected["kind"], json!("redirect"), "{redirected}");
    assert_eq!(redirected["url"], json!(adv_url));
    assert_eq!(redirected["owner"], json!("worker-adv"));
    let one_time_token = redirected["token"].as_str().unwrap().to_owned();
    let _ = redirect_ws.close(None);

    // Wrong session with the minted token is refused without consuming it.
    let mut wrong_session_ws = open_live_view_ws(adv_lv, &one_time_token, &session_plain);
    assert!(
        read_ws_json(&mut wrong_session_ws).is_none(),
        "wrong session must be refused unanswered"
    );

    // Following the redirect to worker-adv with the single-use token opens the channel.
    let mut direct_ws = open_live_view_ws(adv_lv, &one_time_token, &session_adv);
    let opened = read_ws_json(&mut direct_ws).expect("expected Opened on redirected member");
    assert_eq!(opened["kind"], json!("opened"), "{opened}");
    assert_eq!(opened["session"], json!(session_adv));
    let _ = direct_ws.close(None);

    // Reusing the same single-use token is refused unanswered.
    let mut replay_ws = open_live_view_ws(adv_lv, &one_time_token, &session_adv);
    assert!(
        read_ws_json(&mut replay_ws).is_none(),
        "reused single-use redirect token must be refused unanswered"
    );

    // Live view peer relay: connect to lead for worker-plain's Session (no advertise_url).
    let mut peer_ws = open_live_view_ws(lead_lv, &lead_rt.token, &session_plain);
    let relayed_open = read_ws_json(&mut peer_ws).expect("expected relayed Opened message");
    assert_eq!(relayed_open["kind"], json!("opened"), "{relayed_open}");
    assert_eq!(relayed_open["session"], json!(session_plain));
    let _ = peer_ws.close(None);

    // Event stream redirect (worker-adv) and forwarding (worker-plain, triggering `run.finish`).
    assert_group_events_redirect_and_forward(&lead, &adv_url, "run-stream-adv", "run-stream-plain");
}

/// Group backup refuses a local-only Secret provider with
/// `secret_provider_not_shared`, writes a verified backup with a shared
/// provider, `group demote` turns a reachable Lead Daemon into an ordinary
/// Group member, and `group promote --from-backup` records `group_lead_promoted`
/// in the Audit log and blocks membership changes until a majority of the
/// previous membership has recorded its lead epoch (ADR 0055, issue 246).
///
/// Covers: `story:3-113`, `command:group.backup`, `operation:group.backup`,
/// `command:group.demote`, `operation:group.demote`, `command:group.promote`,
/// `operation:group.promote`, `error:former_lead_running`,
/// `error:membership_change_blocked`, `format:group-backup`,
/// `setting:group.backup.destination`, `setting:group.backup.interval`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end 3-daemon CLI test covering local-KEK refusal, backup, demote, promote, membership guard, and audit verify"
)]
fn group_backup_demote_promote_and_membership_change_guard_over_cli() {
    const KEK_ENV: &str = "CLI_GROUP_KEK";
    const KEK_VALUE: &str = "cli-group-backup-kek-for-test-only-not-a-secret";

    let lead = TestEnv::new();
    let worker_a = TestEnv::new();
    let worker_b = TestEnv::new();
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&worker_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&worker_b, COLLIE);

    // First verify local-only `keychain:` is refused for `group backup`.
    let layout = HomeLayout::of(lead.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    lead.user_configuration(
        "daemon.idle_timeout = 60000\nrun_state.key_reference = \"keychain:goodfetch/local-group-kek\"\n",
    );
    allow_per_daemon_politeness(&lead);

    let init = answered(
        &lead,
        &[
            "group",
            "init",
            "--name",
            "lead",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let lead_peer = init["peer_address"].as_str().unwrap().to_owned();
    let auth_key = init["authority_key"].as_str().unwrap().to_owned();

    let backup_path = lead.folder().join("backup.json");
    assert_eq!(
        refused(
            &lead,
            &[
                "group",
                "backup",
                "--destination",
                backup_path.to_str().unwrap()
            ]
        ),
        json!("secret_provider_not_shared")
    );

    // Switch every member to a shared `env:` Secret provider KEK.
    for (env, is_lead) in [(&lead, true), (&worker_a, false), (&worker_b, false)] {
        let home_layout = HomeLayout::of(env.home());
        std::fs::create_dir_all(home_layout.per_major()).unwrap();
        env.user_configuration(&format!(
            "daemon.idle_timeout = 60000\nrun_state.key_reference = \"env:{KEK_ENV}\"\n"
        ));
        if is_lead {
            std::fs::write(
                home_layout.operator_policy(),
                format!(
                    "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n\n[settings.run_state]\nkey_reference = \"env:{KEK_ENV}\"\n"
                ),
            )
            .unwrap();
        }
    }
    // Restart lead so it picks up the `env:` KEK in its environment.
    let _ = answered(&lead, &["daemon", "stop"], "DaemonStatus");
    let run_kek = |env: &TestEnv, args: &[&str], def: &str| -> Value {
        let checked = cli(env, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .args(args)
            .arg("--json")
            .json(def)
            .unwrap();
        assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
        checked.documents[0].clone()
    };
    let refuse_kek = |env: &TestEnv, args: &[&str]| -> Value {
        let checked = cli(env, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .args(args)
            .arg("--json")
            .json("CommandFailed")
            .unwrap();
        assert_ne!(checked.output.exit, Some(0), "{}", checked.output);
        checked.documents[0]["error"]["code"].clone()
    };

    let _ = run_kek(&lead, &["daemon", "start"], "DaemonStatus");
    let _ = run_kek(&lead, &["group", "lead", "--confirm"], "GroupLeadStatus");
    let _ = run_kek(&lead, &["daemon", "status"], "DaemonStatus");

    for (member, name) in [(&worker_a, "worker-a"), (&worker_b, "worker-b")] {
        let minted = run_kek(&lead, &["group", "token"], "JoinTokenMinted");
        let _ = run_kek(
            member,
            &[
                "group",
                "join",
                "--lead",
                &lead_peer,
                "--token",
                minted["token"].as_str().unwrap(),
                "--authority-key",
                &auth_key,
                "--name",
                name,
                "--peer-address",
                "127.0.0.1:0",
            ],
            "GroupJoined",
        );
    }

    let backed = run_kek(
        &lead,
        &[
            "group",
            "backup",
            "--destination",
            backup_path.to_str().unwrap(),
        ],
        "GroupBackupTaken",
    );
    let backup_loc = backed["location"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&backup_loc).is_file(), "{backed}");

    // Promotion without `--former-lead-stopped` is refused.
    assert_eq!(
        refuse_kek(
            &worker_a,
            &["group", "promote", "--from-backup", &backup_loc]
        ),
        json!("former_lead_running")
    );

    // Demote reachable Lead Daemon via `group demote`.
    let demoted = run_kek(&lead, &["group", "demote"], "GroupDemoted");
    assert_eq!(demoted["was_lead"], json!(true), "{demoted}");
    assert_eq!(
        refuse_kek(&lead, &["group", "lead"]),
        json!("not_lead_daemon")
    );

    // Stop worker-b too so promoted worker-a cannot reach a majority of previous
    // members `{lead, worker-a, worker-b}` yet, and hand-confirm with `--confirm`.
    let _ = run_kek(&lead, &["daemon", "stop"], "DaemonStatus");
    let _ = run_kek(&worker_b, &["daemon", "stop"], "DaemonStatus");

    let promoted = run_kek(
        &worker_a,
        &[
            "group",
            "promote",
            "--from-backup",
            &backup_loc,
            "--former-lead-stopped",
            "--confirm",
        ],
        "GroupPromoted",
    );
    assert_eq!(promoted["name"], json!("worker-a"), "{promoted}");
    assert_eq!(promoted["lead_epoch"], json!(2), "{promoted}");
    assert_eq!(promoted["confirmed_by_operator"], json!(true), "{promoted}");

    // Membership change (`group revoke`) is blocked until a majority of previous
    // membership `{lead, worker-a, worker-b}` has recorded lead epoch 2!
    assert_eq!(
        refuse_kek(&worker_a, &["group", "revoke", "--name", "worker-b"]),
        json!("membership_change_blocked")
    );

    // Audit log carries `group_lead_promoted` and verifies cleanly.
    let exported = cli(&worker_a, COLLIE)
        .env(KEK_ENV, KEK_VALUE)
        .args(["audit", "export"])
        .run()
        .unwrap();
    assert_eq!(exported.exit, Some(0), "{exported}");
    assert!(
        exported.stdout.contains("\"kind\":\"group_lead_promoted\""),
        "expected group_lead_promoted in audit export: {}",
        exported.stdout
    );
    let verified_out = cli(&worker_a, COLLIE)
        .env(KEK_ENV, KEK_VALUE)
        .args(["audit", "verify", "--json"])
        .run()
        .unwrap();
    assert_eq!(verified_out.exit, Some(0), "{verified_out}");
    let verified: Value = serde_json::from_str(&verified_out.stdout).unwrap();
    assert_eq!(verified["intact"], json!(true), "{verified}");
}

/// Live end-to-end Kubernetes Daemon group test over Collie's CLI against a
/// local loopback Kubernetes API stand-in (ADR 0055, issue 247):
/// - Pod `goodfetch-1` joins via projected `ServiceAccount` token (`TokenReview`,
///   audience `goodfetch-group`), with zero rows stored in `join_tokens`;
/// - Lead Daemon `goodfetch-0` confirms from `StatefulSet.spec.template`,
///   stops acting within `lease_period` when cut off from the API server,
///   re-confirms when restored, and stops acting when `spec.template` changes
///   `lead` to `goodfetch-1`;
/// - Promoted pod `goodfetch-1` is refused while `goodfetch-0` still runs with
///   the old template and succeeds once `goodfetch-0`'s pod is gone.
///
/// Covers: story:3-114
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Kubernetes group lifecycle test covering TokenReview join, self-fencing, and promotion across two live Collie Daemons"
)]
#[expect(
    clippy::disallowed_types,
    reason = "local loopback stand-in Kubernetes API server runs on a test thread (ADR 0062)"
)]
fn kubernetes_statefulset_join_self_fence_and_promotion_over_cli() {
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    const KEK_ENV: &str = "K8S_CLI_GROUP_KEK";
    const KEK_VALUE: &str = "k8s-cli-group-kek-for-test-only-not-a-secret";

    #[derive(Clone)]
    struct MockState {
        template_lead: String,
        former_lead_pod: Option<Value>,
        cut_off: bool,
    }

    let state = Arc::new(StdMutex::new(MockState {
        template_lead: "goodfetch-0".to_owned(),
        former_lead_pod: Some(json!({
            "metadata": {
                "name": "goodfetch-0",
                "uid": "uid-pod-0",
                "annotations": { "goodfetch.io/lead": "goodfetch-0" },
                "ownerReferences": [{ "kind": "StatefulSet", "name": "goodfetch" }]
            },
            "spec": { "containers": [] },
            "status": { "phase": "Running" }
        })),
        cut_off: false,
    }));
    let stop_server = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let api_addr = listener.local_addr().unwrap();
    let api_url = format!("http://{api_addr}");

    let server_state = Arc::clone(&state);
    let server_stop = Arc::clone(&stop_server);
    let server_thread = std::thread::spawn(move || {
        while !server_stop.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let first_line = req_text.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");
            let snap = server_state.lock().unwrap().clone();
            let (status_line, body) = if snap.cut_off {
                ("HTTP/1.1 503 Service Unavailable", "{}".to_owned())
            } else if path == "/apis/authentication.k8s.io/v1/tokenreviews" {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "status": {
                            "authenticated": true,
                            "audiences": ["goodfetch-group"],
                            "user": {
                                "extra": {
                                    "authentication.kubernetes.io/pod-name": ["goodfetch-1"],
                                    "authentication.kubernetes.io/pod-uid": ["uid-pod-1"]
                                }
                            }
                        }
                    })
                    .to_string(),
                )
            } else if path == "/api/v1/namespaces/goodfetch-ns/pods/goodfetch-1" {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "metadata": {
                            "name": "goodfetch-1",
                            "uid": "uid-pod-1",
                            "ownerReferences": [{ "kind": "StatefulSet", "name": "goodfetch" }]
                        },
                        "spec": { "containers": [] },
                        "status": { "phase": "Running" }
                    })
                    .to_string(),
                )
            } else if path == "/api/v1/namespaces/goodfetch-ns/pods/goodfetch-0" {
                if let Some(pod) = snap.former_lead_pod {
                    ("HTTP/1.1 200 OK", pod.to_string())
                } else {
                    ("HTTP/1.1 404 Not Found", "{\"code\":404}".to_owned())
                }
            } else if path == "/apis/apps/v1/namespaces/goodfetch-ns/statefulsets/goodfetch" {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "spec": {
                            "replicas": 2,
                            "template": {
                                "metadata": {
                                    "annotations": { "goodfetch.io/lead": snap.template_lead }
                                },
                                "spec": { "containers": [] }
                            }
                        }
                    })
                    .to_string(),
                )
            } else {
                ("HTTP/1.1 404 Not Found", "{}".to_owned())
            };
            let reply = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let pod0 = TestEnv::new();
    let pod1 = TestEnv::new();
    let _stop0 = StopsTheDaemon::of(&pod0, COLLIE);
    let _stop1 = StopsTheDaemon::of(&pod1, COLLIE);

    let projected_token_file = pod1.folder().join("projected-sa-token");
    std::fs::write(&projected_token_file, "synthetic-k8s-projected-sa-jwt").unwrap();
    let api_token_file = pod0.folder().join("sa-api-token");
    std::fs::write(&api_token_file, "synthetic-k8s-api-bearer-token").unwrap();

    for (env, is_lead) in [(&pod0, true), (&pod1, false)] {
        let layout = HomeLayout::of(env.home());
        std::fs::create_dir_all(layout.per_major()).unwrap();
        env.user_configuration(&format!(
            concat!(
                "daemon.idle_timeout = 60000\n",
                "run_state.key_reference = \"env:{kek}\"\n",
                "group.kubernetes.api_url = \"{api}\"\n",
                "group.kubernetes.namespace = \"goodfetch-ns\"\n",
                "group.kubernetes.statefulset = \"goodfetch\"\n",
                "group.kubernetes.token_path = \"{token_path}\"\n",
                "group.kubernetes.lease_period = 600\n",
            ),
            kek = KEK_ENV,
            api = api_url,
            token_path = api_token_file.display(),
        ));
        if is_lead {
            std::fs::write(
                layout.operator_policy(),
                format!(
                    "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n\n[settings.run_state]\nkey_reference = \"env:{KEK_ENV}\"\n"
                ),
            )
            .unwrap();
        }
    }

    let run_k8s = |env: &TestEnv, pod_name: &str, args: &[&str], def: &str| -> Value {
        let checked = cli(env, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .env("POD_NAME", pod_name)
            .args(args)
            .arg("--json")
            .json(def)
            .unwrap();
        assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
        checked.documents[0].clone()
    };
    let refuse_k8s = |env: &TestEnv, pod_name: &str, args: &[&str]| -> Value {
        let checked = cli(env, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .env("POD_NAME", pod_name)
            .args(args)
            .arg("--json")
            .json("CommandFailed")
            .unwrap();
        assert_ne!(checked.output.exit, Some(0), "{}", checked.output);
        checked.documents[0]["error"]["code"].clone()
    };

    // 1. Pod 0 forms the group and confirms immediately from StatefulSet spec.template.
    let formed = run_k8s(
        &pod0,
        "goodfetch-0",
        &[
            "group",
            "init",
            "--name",
            "goodfetch-0",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let lead_peer = formed["peer_address"].as_str().unwrap().to_owned();
    let auth_key = formed["authority_key"].as_str().unwrap().to_owned();

    // 2. Pod 1 joins with projected SA token (`TokenReview`), NO join token!
    let joined = run_k8s(
        &pod1,
        "goodfetch-1",
        &[
            "group",
            "join",
            "--lead",
            &lead_peer,
            "--authority-key",
            &auth_key,
            "--name",
            "goodfetch-1",
            "--peer-address",
            "127.0.0.1:0",
            "--kubernetes-token-file",
            projected_token_file.to_str().unwrap(),
        ],
        "GroupJoined",
    );
    assert_eq!(joined["lead_epoch"], json!(1), "{joined}");

    // Verify ZERO join tokens were stored in the Lead Daemon's group store!
    let version = ProductVersion::parse(VERSION).unwrap();
    let group_db = Home::new(pod0.home().to_path_buf())
        .per_major(&version)
        .join(GROUP_STORE);
    let conn = rusqlite::Connection::open(group_db).unwrap();
    let token_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM join_tokens", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        token_count, 0,
        "Kubernetes TokenReview join must store no join token"
    );

    // Take a backup while pod 0 is confirmed.
    let backup_path = pod0.folder().join("k8s-backup.json");
    let backed = run_k8s(
        &pod0,
        "goodfetch-0",
        &[
            "group",
            "backup",
            "--destination",
            backup_path.to_str().unwrap(),
        ],
        "GroupBackupTaken",
    );
    let backup_loc = backed["location"].as_str().unwrap().to_owned();

    // 3. Cut pod 0 off from the Kubernetes API server: it must self-fence within lease_period (600 ms).
    state.lock().unwrap().cut_off = true;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = cli(&pod0, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .env("POD_NAME", "goodfetch-0")
            .args(["group", "token", "--json"])
            .run()
            .unwrap();
        if out.exit != Some(0) && out.stdout.contains("lead_unconfirmed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cut-off Kubernetes Lead Daemon did not self-fence with lead_unconfirmed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Restore API server: pod 0 re-confirms and acts again.
    state.lock().unwrap().cut_off = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = cli(&pod0, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .env("POD_NAME", "goodfetch-0")
            .args(["group", "lead", "--json"])
            .run()
            .unwrap();
        if out.exit == Some(0)
            && let Ok(doc) = serde_json::from_str::<Value>(&out.stdout)
            && doc["confirmed"] == json!(true)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pod 0 did not re-confirm after API server healed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // 4. Update StatefulSet spec.template lead -> `goodfetch-1`:
    //    - pod 0 stops acting once it re-reads the StatefulSet;
    //    - pod 1 cannot promote while pod 0 still exists with old template;
    //    - once pod 0 is gone (404), pod 1 promotes cleanly at epoch 2!
    state.lock().unwrap().template_lead = "goodfetch-1".to_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = cli(&pod0, COLLIE)
            .env(KEK_ENV, KEK_VALUE)
            .env("POD_NAME", "goodfetch-0")
            .args(["group", "token", "--json"])
            .run()
            .unwrap();
        if out.exit != Some(0) && out.stdout.contains("lead_unconfirmed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pod 0 did not self-fence after template lead changed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(
        refuse_k8s(
            &pod1,
            "goodfetch-1",
            &["group", "promote", "--from-backup", &backup_loc]
        ),
        json!("former_lead_running"),
        "promoted pod must wait while former lead pod still runs with old template"
    );

    // Stop pod 0 and mark it gone (404) in the API server, then promote pod 1.
    let _ = run_k8s(&pod0, "goodfetch-0", &["daemon", "stop"], "DaemonStatus");
    state.lock().unwrap().former_lead_pod = None;
    let promoted = run_k8s(
        &pod1,
        "goodfetch-1",
        &["group", "promote", "--from-backup", &backup_loc],
        "GroupPromoted",
    );
    assert_eq!(promoted["name"], json!("goodfetch-1"), "{promoted}");
    assert_eq!(promoted["lead_epoch"], json!(2), "{promoted}");
    assert_eq!(promoted["confirmed"], json!(true), "{promoted}");

    stop_server.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}
