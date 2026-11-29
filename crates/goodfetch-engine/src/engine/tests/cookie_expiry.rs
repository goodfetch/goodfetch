//! Saved identity cookie-expiry warnings on a Daemon, with settable
//! `saved_identity.cookie_expiry_window`, one-time delivery across restarts,
//! reset on fresh cookies, and Lead Daemon scoping in a Daemon group
//! (ADR 0056; issue 1396).

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::group::{MemberRoute, PlacementRequest};
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::page::identity::DomainCookieExpiry;
use goodfetch_test_support::TestEnv;
use secrecy::SecretString;
use secrecy::zeroize::Zeroizing;
use serde_json::{Value, json};

use super::daemon::{cli_hello, connect, daemon_within, the_pick};
use super::run::call;
use super::{engine_with, version};
use crate::call_error::CallError;
use crate::composition::Contribution;
use crate::engine_context::GroupPeer;
use crate::home::Home;
use crate::notification::{EngineNotification, NotificationDispatcher};
use crate::saved_identities::{NewSavedIdentity, SavedIdentityStore};
use crate::tasks::{BlockingPolicy, TaskOwner};

const DAY: Duration = Duration::from_hours(24);
const MINUTE: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
struct RecordingNotifier {
    sent: Arc<crate::sync::Mutex<Vec<EngineNotification>>>,
}

impl RecordingNotifier {
    fn sent(&self) -> Vec<EngineNotification> {
        self.sent.lock().clone()
    }
}

impl NotificationDispatcher for RecordingNotifier {
    fn dispatch(
        &self,
        _context: crate::EngineContext,
        notification: EngineNotification,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        self.sent.lock().push(notification);
        Box::pin(async { true })
    }
}

struct NonLeadPeer;

impl GroupPeer for NonLeadPeer {
    fn member_name(&self) -> &'static str {
        "worker-b"
    }

    fn is_lead(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>> {
        Box::pin(async { Ok(false) })
    }

    fn eligible_members(
        &self,
        _request: PlacementRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemberRoute>, CallError>> + Send>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn member_route(
        &self,
        _member: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<MemberRoute>, CallError>> + Send>> {
        Box::pin(async { Ok(None) })
    }

    fn call_member_extension(
        &self,
        _member: String,
        _peer_address: String,
        _extension_method: String,
        _payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }

    fn call_lead_extension(
        &self,
        _extension_method: String,
        _payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }

    fn call_member_rpc(
        &self,
        _member: String,
        _peer_address: String,
        _method: String,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

fn daemon_engine(notifier: RecordingNotifier) -> crate::Engine {
    engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-cookie-expiry-notifier")
                .with_notification_dispatcher(Arc::new(notifier)),
        ),
    )
}

fn save_identity_with_expiry(
    env: &TestEnv,
    name: &str,
    domain: &str,
    now: SystemTime,
    earliest_expiry: SystemTime,
) {
    let home = Home::new(env.home().to_owned());
    let ver = version();
    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let store = SavedIdentityStore::of(
            home.saved_identities(&ver),
            home.saved_identities_lock(&ver),
            &ver,
            None,
            owner,
        );
        store
            .save(
                NewSavedIdentity {
                    name: name.to_owned(),
                    access_mode: "standard".to_owned(),
                    identity_seed: 7,
                    browser_family: "chromium".to_owned(),
                    user_agent: None,
                    locale: None,
                    timezone_id: None,
                    proxy_binding: None,
                    machine_binding: None,
                    preserve_existing_machine_binding: true,
                    was_lent: false,
                    source_kind: None,
                    domains: BTreeSet::from([domain.to_owned()]),
                    domain_expiries: vec![DomainCookieExpiry {
                        domain: domain.to_owned(),
                        earliest_expiry,
                    }],
                    cookie_count: 1,
                    origin_count: 0,
                    payload_plaintext: Zeroizing::new(br#"{"cookies":[]}"#.to_vec()),
                },
                "secretfile:run-state-key".to_owned(),
                SecretString::from("test-cookie-expiry-kek".to_owned()),
                now,
                Some(30 * DAY),
            )
            .await
            .unwrap();
    });
}

fn write_user_configuration(env: &TestEnv, body: &str) {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\n{body}"),
    )
    .unwrap();
}

/// A Daemon schedules a timer at `earliest_expiry - 3 days`, sends one
/// `identity_cookie_expiry` Notification with "cookies expire on…" wording
/// when the window opens, never duplicates it across time or a Daemon restart,
/// and sends a fresh one after the Saved identity is replaced with newer
/// cookies (ADR 0056).
///
/// Covers: story:11-273, setting:saved_identity.cookie_expiry_window
#[test]
fn daemon_sends_one_identity_cookie_expiry_notification_at_expiry_minus_window_and_deduplicates() {
    let env = TestEnv::new();
    let start = env.start_time();
    save_identity_with_expiry(&env, "portal", "portal.example", start, start + 5 * DAY);

    let first_notifier = RecordingNotifier::default();
    let first_engine = daemon_engine(first_notifier.clone());
    let mut opts = the_pick();
    opts.keep_alive = true;

    let (_, before_window) = daemon_within(
        &first_engine,
        &env,
        BlockingPolicy::Inline,
        opts,
        10 * DAY,
        |dialer| {
            let notifier = first_notifier.clone();
            async move {
                let mut client = connect(&dialer).await;
                client.send(&[cli_hello()]).await;
                let _ = client.next().await;

                // After 1 day (4 days left > 3-day default window): nothing sent yet.
                tokio::time::sleep(DAY).await;
                let early = notifier.sent().len();

                // Cross `expiry - 3 days` (2 days + 1 minute elapsed): sends once.
                tokio::time::sleep(DAY + MINUTE).await;
                // Wait another full day: must not duplicate.
                tokio::time::sleep(DAY).await;

                let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
                early
            }
        },
    );
    assert_eq!(before_window, 0);

    let sent = first_notifier.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].event, NotificationEvent::IDENTITY_COOKIE_EXPIRY);
    assert_eq!(sent[0].run_id, None);
    assert!(
        sent[0].title.contains("cookies expire on"),
        "ADR 0056 wording required in title: {:?}",
        sent[0].title
    );
    assert!(
        sent[0].text.contains("cookies expire on") && sent[0].text.contains("portal.example"),
        "ADR 0056 wording and domain required in text: {:?}",
        sent[0].text
    );

    // Restart a second Daemon on the same store: must not re-send for the same expiry.
    let second_notifier = RecordingNotifier::default();
    let second_engine = daemon_engine(second_notifier.clone());
    let mut second_opts = the_pick();
    second_opts.keep_alive = true;
    let _ = daemon_within(
        &second_engine,
        &env,
        BlockingPolicy::Inline,
        second_opts,
        10 * DAY,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client.send(&[cli_hello()]).await;
            let _ = client.next().await;
            tokio::time::sleep(4 * DAY).await;
            let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
        },
    );
    assert_eq!(second_notifier.sent().len(), 0);

    // Replace the Saved identity with fresh cookies expiring in 10 days: sends
    // one new Notification when entering the new 3-day window.
    save_identity_with_expiry(&env, "portal", "portal.example", start, start + 10 * DAY);
    let third_notifier = RecordingNotifier::default();
    let third_engine = daemon_engine(third_notifier.clone());
    let mut third_opts = the_pick();
    third_opts.keep_alive = true;
    let _ = daemon_within(
        &third_engine,
        &env,
        BlockingPolicy::Inline,
        third_opts,
        15 * DAY,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client.send(&[cli_hello()]).await;
            let _ = client.next().await;
            tokio::time::sleep(7 * DAY + MINUTE).await;
            let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
        },
    );
    let renewed = third_notifier.sent();
    assert_eq!(renewed.len(), 1, "{renewed:?}");
    assert_eq!(renewed[0].event, NotificationEvent::IDENTITY_COOKIE_EXPIRY);
    assert_ne!(renewed[0].event_id, sent[0].event_id);
}

/// Setting `saved_identity.cookie_expiry_window` in user configuration widens
/// or narrows when the Daemon emits `identity_cookie_expiry` (ADR 0056).
///
/// Covers: story:11-273, setting:saved_identity.cookie_expiry_window
#[test]
fn saved_identity_cookie_expiry_window_setting_changes_when_daemon_notifies() {
    // 7-day window: identity expiring in 5 days notifies immediately on start.
    let wide_env = TestEnv::new();
    let start = wide_env.start_time();
    write_user_configuration(
        &wide_env,
        "saved_identity.cookie_expiry_window = 604800000\n",
    );
    save_identity_with_expiry(
        &wide_env,
        "portal",
        "portal.example",
        start,
        start + 5 * DAY,
    );
    let wide_notifier = RecordingNotifier::default();
    let wide_engine = daemon_engine(wide_notifier.clone());
    let mut wide_opts = the_pick();
    wide_opts.keep_alive = true;
    let _ = daemon_within(
        &wide_engine,
        &wide_env,
        BlockingPolicy::Inline,
        wide_opts,
        DAY,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client.send(&[cli_hello()]).await;
            let _ = client.next().await;
            tokio::time::sleep(MINUTE).await;
            let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
        },
    );
    assert_eq!(wide_notifier.sent().len(), 1);

    // 1-day window: identity expiring in 2 days stays quiet until 1 day elapses.
    let narrow_env = TestEnv::new();
    let start = narrow_env.start_time();
    write_user_configuration(
        &narrow_env,
        "saved_identity.cookie_expiry_window = 86400000\n",
    );
    save_identity_with_expiry(
        &narrow_env,
        "portal",
        "portal.example",
        start,
        start + 2 * DAY,
    );
    let narrow_notifier = RecordingNotifier::default();
    let narrow_engine = daemon_engine(narrow_notifier.clone());
    let mut narrow_opts = the_pick();
    narrow_opts.keep_alive = true;
    let (_, count_at_start) = daemon_within(
        &narrow_engine,
        &narrow_env,
        BlockingPolicy::Inline,
        narrow_opts,
        5 * DAY,
        |dialer| {
            let notifier = narrow_notifier.clone();
            async move {
                let mut client = connect(&dialer).await;
                client.send(&[cli_hello()]).await;
                let _ = client.next().await;
                tokio::time::sleep(MINUTE).await;
                let early = notifier.sent().len();
                tokio::time::sleep(DAY).await;
                let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
                early
            }
        },
    );
    assert_eq!(count_at_start, 0);
    assert_eq!(narrow_notifier.sent().len(), 1);
}

/// In a Daemon group, a non-lead Group member does not run cookie-expiry
/// timers or send `identity_cookie_expiry` Notifications (ADR 0056).
///
/// Covers: story:11-273, setting:saved_identity.cookie_expiry_window
#[test]
fn non_lead_daemon_group_member_does_not_send_cookie_expiry_notifications() {
    let env = TestEnv::new();
    let start = env.start_time();
    save_identity_with_expiry(&env, "portal", "portal.example", start, start + DAY);

    let notifier = RecordingNotifier::default();
    let engine = daemon_engine(notifier.clone()).with_group_peer(Arc::new(NonLeadPeer));
    let mut opts = the_pick();
    opts.keep_alive = true;

    let _ = daemon_within(
        &engine,
        &env,
        BlockingPolicy::Inline,
        opts,
        2 * DAY,
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client.send(&[cli_hello()]).await;
            let _ = client.next().await;
            tokio::time::sleep(2 * MINUTE).await;
            let _ = call(&mut client, 1, "daemon.stop", json!({})).await;
        },
    );

    assert_eq!(notifier.sent().len(), 0);
}
