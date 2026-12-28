//! A lease's rules as pure functions of a monotonic reading, with no clock;
//! the waiting loop of an attempt's lease and its handler's end in process
//! on the paused `Clock` (ADR 0059); and the model-based test of
//! leases and commits on real SQLite (`model`).
#![expect(
    clippy::disallowed_methods,
    reason = "tests read the test Clock (ADR 0059)"
)]

mod model;

use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::lease::{LeaseCheck as _, LeaseEnded};
use goodfetch_engine::staging::AttemptWrites as _;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::foxhound::crawl::{ATTEMPT_ENDED, CrawlRequest, TIMEOUT_HANDLER};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::run::CrawlRequestRef;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_ACTION};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{Lease, Leases, WorkItemLease, request_ref};
use crate::staging::Staging;

impl Leases {
    /// Grants the lease of epoch `lease_epoch` on `request` without a
    /// pre-parsed URL, for tests that do not exercise the parsed-URL fast path.
    pub(crate) fn grant(
        &self,
        request: CrawlRequestRef,
        lease_epoch: u64,
        length: Duration,
    ) -> WorkItemLease {
        self.grant_with_url(request, None, lease_epoch, length)
    }
}

fn request(id: &str) -> CrawlRequestRef {
    CrawlRequestRef {
        id: id.to_owned(),
        url: format!("https://shop.test/{id}"),
        label: "item".to_owned(),
    }
}

/// The lease of the settings' default 60 s handler: 60 s plus 10 s.
const DEFAULT_LEASE: Duration = Duration::from_secs(70);

/// Some monotonic moment, from the test `Clock`; the rules take every
/// reading as an argument.
fn origin() -> Instant {
    goodfetch_test_support::runtime().block_on(async { Clock::paused(std::time::UNIX_EPOCH).now() })
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Covers: story:3-40
    #[test]
    fn a_lease_holds_until_its_length_has_passed(length in 1_u64..1_000_000, after in 0_u64..2_000_000) {
        let start = origin();
        let lease = Lease::granted(1, start, Duration::from_millis(length));

        prop_assert_eq!(lease.holds_at(start + Duration::from_millis(after)), after < length);
    }

    /// Covers: story:3-40
    #[test]
    fn a_renewal_never_shortens_a_lease(length in 1_u64..1_000_000, at in 0_u64..1_000_000, renewal in 0_u64..1_000_000) {
        let start = origin();
        let lease = Lease::granted(1, start, Duration::from_millis(length));

        let renewed = lease.renewed(start + Duration::from_millis(at), Duration::from_millis(renewal));

        prop_assert!(renewed.expires_at() >= lease.expires_at());
        prop_assert_eq!(renewed.epoch(), lease.epoch());
    }

    /// Covers: story:3-40
    #[test]
    fn a_renewal_never_revives_a_lease_that_ended(length in 1_u64..1_000_000, late in 0_u64..1_000_000, renewal in 1_u64..1_000_000) {
        let start = origin();
        let lease = Lease::granted(1, start, Duration::from_millis(length));
        let at = start + Duration::from_millis(length + late);

        let renewed = lease.renewed(at, Duration::from_millis(renewal));

        prop_assert!(!renewed.holds_at(at));
    }
}

/// Runs `test` on the paused clock with the leases of a Run `waiting`.
fn on_paused_clock(test: impl AsyncFnOnce(Leases, Clock)) {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(std::time::UNIX_EPOCH);
        test(Leases::new(clock, "waiting", 1), clock).await;
    });
}

/// The lease check a handler's page passes before each command (#720,
/// #761) refuses once the lease ran out.
///
/// Covers: story:3-40, story:3-42
#[test]
fn a_default_lease_ends_seventy_seconds_after_its_grant() {
    on_paused_clock(async |leases, clock| {
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);

        let ended = lease.ended().await;

        assert_eq!(
            (ended, clock.now().duration_since(start), lease.check()),
            (LeaseEnded::Lost, DEFAULT_LEASE, Err(LeaseEnded::Lost))
        );
    });
}

#[test]
fn request_ref_maps_id_url_and_label_and_restage_preserves_it_for_begin_effect() {
    let crawl_request = CrawlRequest {
        id: "req-42".to_owned(),
        url: "https://shop.test/items/42".to_owned(),
        label: "product".to_owned(),
        payload: None,
        depth: 0,
        method: HttpMethod::get(),
        headers: std::collections::BTreeMap::new(),
        body: None,
    };
    let expected = CrawlRequestRef {
        id: "req-42".to_owned(),
        url: "https://shop.test/items/42".to_owned(),
        label: "product".to_owned(),
    };
    assert_eq!(request_ref(&crawl_request), expected);

    on_paused_clock(async |leases, _clock| {
        let staging = Staging::default();
        let leases = leases.staging_in(staging.clone());
        let lease = leases.grant(request_ref(&crawl_request), 3, DEFAULT_LEASE);
        let _ = lease.restage();
        assert_eq!(
            staging.begin_effect("req-42", 3).unwrap(),
            expected,
            "restage keeps the attempt's CrawlRequestRef for begin_effect"
        );
        staging.end_effect("req-42", 3);
    });
}

/// Covers: story:3-40
#[test]
fn a_renewal_while_the_attempt_waits_lengthens_its_wait() {
    on_paused_clock(async |leases, clock| {
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);
        let renewing = async {
            clock.sleep(Duration::from_secs(60)).await;
            lease.renew(DEFAULT_LEASE);
        };

        let (ended, ()) = tokio::join!(lease.ended(), renewing);

        assert_eq!(
            (ended, clock.now().duration_since(start)),
            (LeaseEnded::Lost, Duration::from_secs(130))
        );
    });
}

/// The lease check refuses once the attempt released its lease.
///
/// Covers: story:3-40, story:3-42
#[test]
fn a_released_lease_ends_its_wait_and_lets_nothing_more_leave() {
    on_paused_clock(async |leases, clock| {
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);
        let releasing = async {
            clock.sleep(Duration::from_secs(5)).await;
            lease.release();
        };

        let (ended, ()) = tokio::join!(lease.ended(), releasing);

        assert_eq!(
            (ended, clock.now().duration_since(start), lease.check()),
            (
                LeaseEnded::Released,
                Duration::from_secs(5),
                Err(LeaseEnded::Released)
            )
        );
    });
}

/// A call whose page withheld a command once the lease ended raises
/// Foxhound's `attempt_ended`, which the page, Collie's, never names.
///
/// Covers: story:3-42
#[test]
fn a_command_withheld_after_the_lease_ended_raises_attempt_ended() {
    on_paused_clock(async |leases, _clock| {
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);
        lease.release();

        let error = lease.withheld(LeaseEnded::Released, "Page.navigate");

        assert_eq!(
            (error.code(), error.retryable()),
            (ATTEMPT_ENDED.name, ATTEMPT_ENDED.retryable)
        );
    });
}

/// A page call made inside a crawl handler ends at the handler's own end,
/// its `timeout.handler` (ADR 0080), not at its own 30 s `timeout.action`,
/// and its `deadline_exceeded` names the handler call as `ended_by`.
///
/// Covers: story:11-41, story:11-43
#[test]
fn a_handler_page_call_ends_at_the_handlers_timeout_and_names_it() {
    on_paused_clock(async |leases, clock| {
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);
        lease.handler_sent(RequestId::Number(4));
        let handler = lease.enclosing().expect("a handler call was sent");
        clock.sleep(Duration::from_secs(55)).await;

        let ended = handler
            .bound(
                &clock,
                Deadline::declared(&TIMEOUT_ACTION).within(
                    &clock,
                    WaitedFor::BROWSER_ANSWER,
                    std::future::pending::<()>(),
                ),
                || Some("a navigation under way on page `p-1`".to_owned()),
            )
            .await;

        let error = ended.expect_err("the handler's end came first");
        assert_eq!(
            (
                clock.now().duration_since(start),
                error.code(),
                error.details().cloned().map(Value::Object)
            ),
            (
                Duration::from_secs(60),
                "deadline_exceeded",
                Some(json!({
                    "limit": { "key": "timeout.handler", "value": 60_000, "layer": "default" },
                    "elapsed": 5_000,
                    "waited_for": "answer",
                    "ended_by": { "operation": "crawl_request.handle", "call_id": 4 },
                    "observed": "a navigation under way on page `p-1`",
                }))
            )
        );
    });
}

/// Before the handler call is sent, and in a code-free crawl, which sends
/// none, nothing encloses the attempt's page calls.
#[test]
fn no_handler_call_sent_encloses_nothing() {
    on_paused_clock(async |leases, _clock| {
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);

        assert!(lease.enclosing().is_none());
    });
}

/// A renewal of its lease moves the handler's end later by as much, so a
/// call still waiting at the end the handler had keeps its answer.
///
/// Covers: story:11-41
#[test]
fn a_renewal_moves_the_handlers_end_later() {
    on_paused_clock(async |leases, clock| {
        let lease = leases.grant(request("1"), 1, DEFAULT_LEASE);
        lease.handler_sent(RequestId::Number(4));
        let handler = lease.enclosing().expect("a handler call was sent");
        let renewed = async {
            clock.sleep(Duration::from_secs(50)).await;
            lease.renew(DEFAULT_LEASE);
        };
        let answered = async {
            clock.sleep(Duration::from_secs(100)).await;
            Ok("clicked")
        };

        let ((), answer) = tokio::join!(renewed, handler.bound(&clock, answered, || None));

        assert_eq!(answer.ok(), Some("clicked"));
    });
}

/// A handler's wait for a navigation-gate permit does not count toward its
/// `timeout.handler` (ADR 0093), however much longer than that timeout it
/// lasts: a call answered after the wait keeps its answer, and the
/// handler's time runs again from the wait's end, where a call never
/// answered ends one timeout later.
///
/// The timeout is 1 s and the lease 11 s, so the wait's renewals, a
/// quarter of the lease apart, are further apart than the timeout.
///
/// Covers: story:11-41
#[test]
fn a_permit_wait_longer_than_the_handlers_timeout_ends_none_of_its_calls() {
    on_paused_clock(async |leases, clock| {
        let leases =
            leases.handled_under(Deadline::given(&TIMEOUT_HANDLER, 1_000, SettingsLayer::Run));
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, Duration::from_secs(11));
        lease.handler_sent(RequestId::Number(4));
        let handler = lease.enclosing().expect("a handler call was sent");
        let (permitted, wait_ended) = oneshot::channel::<()>();
        let waiting = async {
            clock.sleep(Duration::from_secs(12)).await;
            drop(permitted);
        };
        let answered = async {
            clock.sleep(Duration::from_millis(12_500)).await;
            Ok("answered")
        };
        let never_answered = async {
            let ended = handler
                .bound(&clock, std::future::pending::<Result<(), _>>(), || None)
                .await;
            (
                ended.map_err(|error| error.code()),
                clock.now().duration_since(start),
            )
        };

        let ((), (), answer, never) = tokio::join!(
            lease.held_through_permit_wait(wait_ended),
            waiting,
            handler.bound(&clock, answered, || None),
            never_answered,
        );

        assert_eq!(
            (answer.ok(), never),
            (
                Some("answered"),
                (Err("deadline_exceeded"), Duration::from_secs(13))
            )
        );
    });
}

/// Time spent on the engine's own work before the handler call is sent
/// (fetching its document, hooks, page checks) does not count against the
/// handler's `timeout.handler` (ADR 0080): `handler_sent` renews the lease
/// so the handler gets its full timeout from when it starts, and a call
/// never answered ends one timeout after `handler_sent`.
///
/// Covers: story:11-41
#[test]
fn a_handlers_timeout_starts_when_the_handler_call_is_sent() {
    on_paused_clock(async |leases, clock| {
        let leases =
            leases.handled_under(Deadline::given(&TIMEOUT_HANDLER, 1_000, SettingsLayer::Run));
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, Duration::from_secs(11));
        clock.sleep(Duration::from_secs(2)).await;
        lease.handler_sent(RequestId::Number(4));
        let handler = lease.enclosing().expect("a handler call was sent");
        let answered = async {
            clock.sleep(Duration::from_millis(500)).await;
            Ok("navigated")
        };
        let never_answered = async {
            let ended = handler
                .bound(&clock, std::future::pending::<Result<(), _>>(), || None)
                .await;
            (
                ended.map_err(|error| error.code()),
                clock.now().duration_since(start),
            )
        };

        let (answer, never) =
            tokio::join!(handler.bound(&clock, answered, || None), never_answered);

        assert_eq!(
            (answer.ok(), never),
            (
                Some("navigated"),
                (Err("deadline_exceeded"), Duration::from_secs(3))
            )
        );
    });
}

#[test]
fn pre_handler_work_longer_than_the_lease_renews_the_lease_and_respects_release() {
    on_paused_clock(async |leases, clock| {
        let leases =
            leases.handled_under(Deadline::given(&TIMEOUT_HANDLER, 1_000, SettingsLayer::Run));
        let lease = leases.grant(request("1"), 1, Duration::from_secs(11));

        // 15 s of pre-handler work (e.g. cold Chrome launch under a 30 s
        // `timeout.launch`) outlasts the 11 s lease (1 s `timeout.handler` +
        // 10 s margin) and completes with the lease still held.
        let outcome = lease
            .held_while(async {
                clock.sleep(Duration::from_secs(15)).await;
                "served"
            })
            .await;
        assert_eq!(outcome, Ok("served"));
        assert_eq!(lease.check(), Ok(()));

        // Explicit release (run stop/abort/drain) still cancels `held_while`
        // immediately rather than waiting for the work to finish.
        let lease_to_release = leases.grant(request("2"), 1, Duration::from_secs(11));
        let releaser = lease_to_release.clone();
        let (cancelled, ()) = tokio::join!(
            lease_to_release.held_while(std::future::pending::<()>()),
            async move {
                clock.sleep(Duration::from_secs(2)).await;
                releaser.release();
            }
        );
        assert_eq!(cancelled, Err(LeaseEnded::Released));

        // An already-ended lease returns immediately without polling `work`.
        let mut polled = false;
        let already_ended = lease_to_release
            .held_while(async {
                polled = true;
            })
            .await;
        assert_eq!(already_ended, Err(LeaseEnded::Released));
        assert!(!polled);
    });
}

/// Synchronously starting and ending an excluded wait (for a Human pause,
/// ADR 0092) freezes the enclosing handler clock immediately before any await,
/// `renew_until` keeps the lease alive across multiple lengths, and ending the
/// wait renews once more so the handler gets a fresh `timeout.handler`.
#[test]
fn sync_excluded_wait_pauses_enclosing_clock_renews_and_resumes_on_end() {
    on_paused_clock(async |leases, clock| {
        let leases =
            leases.handled_under(Deadline::given(&TIMEOUT_HANDLER, 1_000, SettingsLayer::Run));
        let start = clock.now();
        let lease = leases.grant(request("1"), 1, Duration::from_secs(11));
        lease.handler_sent(RequestId::Number(7));
        let handler = lease.enclosing().expect("a handler call was sent");

        // Enter synchronously before any await.
        lease.begin_excluded_wait();
        let (stop, stopped) = oneshot::channel::<()>();

        let wait_driver = async {
            clock.sleep(Duration::from_secs(15)).await;
            lease.end_excluded_wait();
            drop(stop);
        };
        let answered = async {
            clock.sleep(Duration::from_millis(15_500)).await;
            Ok("resumed")
        };
        let never_answered = async {
            let ended = handler
                .bound(&clock, std::future::pending::<Result<(), _>>(), || None)
                .await;
            (
                ended.map_err(|error| error.code()),
                clock.now().duration_since(start),
            )
        };

        let ((), (), answer, never) = tokio::join!(
            lease.renew_until(stopped),
            wait_driver,
            handler.bound(&clock, answered, || None),
            never_answered,
        );

        assert_eq!(
            (answer.ok(), never),
            (
                Some("resumed"),
                (Err("deadline_exceeded"), Duration::from_secs(16))
            )
        );

        // `renew_until` exits promptly when the lease is released.
        let release_lease = leases.grant(request("2"), 1, Duration::from_secs(11));
        let releaser = release_lease.clone();
        let ((), ()) = tokio::join!(
            release_lease.renew_until(std::future::pending::<()>()),
            async move {
                clock.sleep(Duration::from_secs(2)).await;
                releaser.release();
            }
        );
        assert_eq!(release_lease.check(), Err(LeaseEnded::Released));
    });
}

/// Each grant and renewal delivers the remaining lease time to whoever serves
/// a raw CDP attach, and release/expiry deliver `lease_released` / `lease_lost`
/// immediately (ADR 0003; issue 254).
#[test]
fn subscribe_attach_delivers_remaining_time_on_grant_and_renewal_and_cuts_on_end() {
    on_paused_clock(async |leases, clock| {
        let owner = goodfetch_engine::tasks::TaskOwner::root(
            goodfetch_engine::tasks::BlockingPolicy::Inline,
        );
        let lease = leases.grant(request("item-1"), 1, Duration::from_secs(10));
        let mut rx = lease.subscribe_attach(&owner).unwrap();
        assert_eq!(
            *rx.borrow(),
            goodfetch_engine::lease::AttachLeaseSignal::Active {
                remaining: Duration::from_secs(10),
            }
        );

        // Advance 4s and renew -> signal delivers fresh 10s remaining time.
        clock.sleep(Duration::from_secs(4)).await;
        lease.renew(Duration::from_secs(10));
        rx.changed().await.unwrap();
        assert_eq!(
            *rx.borrow_and_update(),
            goodfetch_engine::lease::AttachLeaseSignal::Active {
                remaining: Duration::from_secs(10),
            }
        );

        // Let the renewed lease expire -> signal delivers `LeaseLost`.
        clock.sleep(Duration::from_secs(10)).await;
        rx.changed().await.unwrap();
        assert_eq!(
            *rx.borrow_and_update(),
            goodfetch_engine::lease::AttachLeaseSignal::Ended(
                goodfetch_protocol::page::lend::AttachEndReason::LeaseLost,
            )
        );

        // Separate lease released early -> signal delivers `LeaseReleased`.
        let lease2 = leases.grant(request("item-2"), 1, Duration::from_secs(10));
        let mut rx2 = lease2.subscribe_attach(&owner).unwrap();
        lease2.release();
        rx2.changed().await.unwrap();
        assert_eq!(
            *rx2.borrow_and_update(),
            goodfetch_engine::lease::AttachLeaseSignal::Ended(
                goodfetch_protocol::page::lend::AttachEndReason::LeaseReleased,
            )
        );
        owner.cancel();
        owner.wait().await;
    });
}
