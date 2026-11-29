//! The one message of a Daemon that joins, judged on what the Lead Daemon
//! makes of it: a `group.join` of the group's Product, at a version it
//! speaks, goes on to be admitted; one of another Product or major is
//! refused as a `hello` would be; anything else is refused or closes the
//! link unanswered. The network exchange runs in Collie's tests, two
//! Daemons over loopback.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the committed refusal cases on the test thread, not on an async worker"
)]

use std::path::PathBuf;

use goodfetch_protocol::catalog::{Product, ProtocolVersion};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::group::PEER_PROTOCOL_VERSION;
use goodfetch_protocol::refusals::{RefusalCase, Reply};
use rstest::rstest;
use serde_json::{Value, json};

use super::join_request;
use crate::product::{Channel, Identity};

fn identity(product: Product) -> Identity {
    Identity {
        product,
        product_version: ProductVersion::parse("0.4.0").unwrap(),
        channel: Channel::Homebrew,
    }
}

fn join(method: &str, product: Product, version: ProtocolVersion) -> Vec<u8> {
    line(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": method,
        "params": {
            "protocol_version": version,
            "product": product,
            "product_version": "0.4.0",
            "token": "a-join-token",
            "name": "worker-1",
            "public_key": "BAAA",
            "peer_address": "127.0.0.1:7000",
        },
    }))
}

fn line(message: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).unwrap();
    line.push(b'\n');
    line
}

/// The refusal line `join_request` answers.
fn refusal(line: Vec<u8>, product: Product) -> Value {
    let refused = join_request(&identity(product), line).expect_err("a refusal");
    serde_json::from_slice(&refused.expect("a refusal line")).unwrap()
}

/// A `group.join` of the group's Product is read, at the lower of the two
/// peer protocol versions.
///
/// Covers: story:3-95
#[test]
fn a_join_of_the_groups_product_is_read_at_the_settled_version() {
    let request = join_request(
        &identity(Product::Foxhound),
        join("group.join", Product::Foxhound, PEER_PROTOCOL_VERSION),
    )
    .unwrap();

    assert_eq!(
        (request.settled, request.params.name.as_str()),
        (PEER_PROTOCOL_VERSION, "worker-1")
    );
}

/// The fabricated Group members of the peer protocol's refusal cases
/// (ADR 0066) are refused, or let through, when they join just as when
/// they say `hello`: one check of the opening message serves both.
///
/// Covers: story:3-95, format:peer-protocol
#[rstest]
fn each_fabricated_join_is_judged_as_its_hello(
    #[files("../goodfetch-protocol/generated/refusals/peer-protocol/*.json")] path: PathBuf,
) {
    let case: RefusalCase = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let fabricated = case.hello.unwrap();

    let judged = join_request(
        &identity(fabricated.engine),
        join("group.join", fabricated.needs.unwrap(), case.found),
    );

    match (fabricated.reply, judged) {
        (Reply::Accepted { protocol_version }, Ok(request)) => {
            assert_eq!(request.settled, protocol_version);
        }
        (Reply::Refused { error_code }, Err(Some(sent))) => {
            let sent: Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(
                (&sent["id"], &sent["error"]["data"]["code"]),
                (&json!(7), &json!(error_code)),
                "{sent:#}"
            );
        }
        (expected, judged) => panic!("expected {expected:?}, judged {judged:?}"),
    }
}

/// A Daemon without a certificate may send `group.join` alone: a `hello`
/// is refused as an invalid request.
#[test]
fn a_daemon_without_a_certificate_cannot_say_hello() {
    let sent = refusal(
        join("hello", Product::Foxhound, PEER_PROTOCOL_VERSION),
        Product::Foxhound,
    );

    assert_eq!(
        (&sent["id"], &sent["error"]["data"]["code"]),
        (&json!(7), &json!("invalid_request"))
    );
}

/// A `group.join` whose params are not the peer protocol's is refused
/// with `invalid_params`.
#[test]
fn a_join_without_its_params_is_refused() {
    let sent = refusal(
        line(&json!({"jsonrpc": "2.0", "id": 7, "method": "group.join", "params": {}})),
        Product::Foxhound,
    );

    assert_eq!(&sent["error"]["data"]["code"], &json!("invalid_params"));
}

/// A notification asks nothing: the link closes unanswered.
#[test]
fn a_notification_is_left_unanswered() {
    let judged = join_request(
        &identity(Product::Foxhound),
        line(&json!({"jsonrpc": "2.0", "method": "group.join", "params": {}})),
    );

    assert!(matches!(judged, Err(None)), "{judged:?}");
}

/// Revoking a Group member closes its existing open peer link immediately,
/// leaves other Group members' existing links open, and refuses new
/// connections from the revoked member (ADR 0055, issue 670).
#[test]
fn revoking_a_member_closes_its_existing_peer_link_and_refuses_new_ones() {
    use std::time::Duration;

    use goodfetch_protocol::group::LEAD_EPOCH;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{connect_peer_tls, loopback, store};

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let now = loopback::now();
        let clock = loopback::clock_at(now);
        let lead = loopback::lead(clock, now + Duration::from_hours(24)).await;
        let member_a = lead
            .admitted("member-a", now + Duration::from_hours(24))
            .await;
        let member_b = lead
            .admitted("member-b", now + Duration::from_hours(24))
            .await;

        let mut link_a = BufReader::new(
            connect_peer_tls(&member_a, "lead", &lead.kept.peer_address, clock)
                .await
                .unwrap(),
        );
        let mut link_b = BufReader::new(
            connect_peer_tls(&member_b, "lead", &lead.kept.peer_address, clock)
                .await
                .unwrap(),
        );

        let hello_line = line(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": PEER_PROTOCOL_VERSION,
                "product": Product::Collie,
                "product_version": "0.4.0",
                "lead_epoch": 1,
            }
        }));
        for link in [&mut link_a, &mut link_b] {
            link.get_mut().write_all(&hello_line).await.unwrap();
            link.get_mut().flush().await.unwrap();
            let mut reply = String::new();
            link.read_line(&mut reply).await.unwrap();
            let parsed: Value = serde_json::from_str(&reply).unwrap();
            assert!(parsed.get("result").is_some(), "hello failed: {parsed}");
        }

        // Revoke member-a on the Lead Daemon.
        let revocation = store::revoke(&lead.store, "member-a".to_owned(), now)
            .await
            .unwrap();
        assert!(matches!(revocation, store::Revocation::Revoked(_)));
        lead.peering.on_member_removed("member-a");

        // member-a's existing open peer link must close immediately.
        let mut buf = String::new();
        let closed = tokio::time::timeout(Duration::from_secs(2), link_a.read_line(&mut buf)).await;
        assert!(
            matches!(closed, Ok(Ok(0) | Err(_))),
            "revoked member's existing link must close immediately, got {closed:?} (buf={buf:?})"
        );

        // member-b's existing open peer link must stay open and answer requests.
        let epoch_line = line(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": LEAD_EPOCH,
            "params": { "lead_epoch": 1 }
        }));
        link_b.get_mut().write_all(&epoch_line).await.unwrap();
        link_b.get_mut().flush().await.unwrap();
        let mut reply_b = String::new();
        link_b.read_line(&mut reply_b).await.unwrap();
        let parsed_b: Value = serde_json::from_str(&reply_b).unwrap();
        assert!(
            parsed_b.get("result").is_some(),
            "non-revoked member's link must stay open: {parsed_b}"
        );

        // A new connection from member-a must be refused by mTLS CRL verification
        // (in TLS 1.3, the server's fatal CertificateRevoked alert arrives on the
        // client's first read after the client's Finished flight).
        if let Ok(stream) =
            connect_peer_tls(&member_a, "lead", &lead.kept.peer_address, clock).await
        {
            let mut stream = BufReader::new(stream);
            let _ = stream.get_mut().write_all(&hello_line).await;
            let _ = stream.get_mut().flush().await;
            let mut reply = String::new();
            let read = stream.read_line(&mut reply).await;
            assert!(
                matches!(read, Ok(0) | Err(_)),
                "revoked member must be refused on a new peer link, got {read:?} (reply={reply:?})"
            );
        }
    });
}

/// Re-verifying a peer's certificate chain against a refreshed `Presenting`
/// snapshot catches a revocation committed between TLS accept and
/// `register_active_link` (closing the TOCTOU revocation race, issue 670).
#[test]
fn presenting_reverification_rejects_certificate_revoked_after_snapshot() {
    use std::time::Duration;

    use goodfetch_protocol::audit::RefusalReason;

    use super::{loopback, peer_tls_refusal, store};

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let now = loopback::now();
        let clock = loopback::clock_at(now);
        let lead = loopback::lead(clock, now + Duration::from_hours(24)).await;
        let member_a = lead
            .admitted("member-a", now + Duration::from_hours(24))
            .await;
        let member_b = lead
            .admitted("member-b", now + Duration::from_hours(24))
            .await;

        let before = lead.peering.presenting().await.unwrap();
        assert!(
            before
                .verify_peer_chain(std::slice::from_ref(&member_a.certificate), clock)
                .is_ok()
        );

        // Revoke member-a in the store without cancelling active_links (simulating
        // a revocation completing before `register_active_link` runs).
        let revocation = store::revoke(&lead.store, "member-a".to_owned(), now)
            .await
            .unwrap();
        assert!(matches!(revocation, store::Revocation::Revoked(_)));

        let refreshed = lead.peering.presenting().await.unwrap();
        let err = refreshed
            .verify_peer_chain(std::slice::from_ref(&member_a.certificate), clock)
            .expect_err("revoked member's certificate must fail post-registration verification");
        assert_eq!(
            peer_tls_refusal(&err),
            Some(RefusalReason::CertificateRevoked)
        );
        assert!(
            refreshed
                .verify_peer_chain(std::slice::from_ref(&member_b.certificate), clock)
                .is_ok(),
            "non-revoked member must still verify after sibling revocation"
        );
    });
}
