//! Session pool cases (spec #582's pure rules, in process): each case drives
//! the pool through its interface, as a crawl's delivery does, on a
//! `Clock` reading and a seeded `Entropy`, and reads which Session serves
//! each request.
#![expect(
    clippy::disallowed_methods,
    reason = "tests draw from a seeded Entropy (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::local_addresses::{BlockSizes, Host, Ipv6Prefix, LocalAddresses, Rotation};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::proxy::ProxyKind;
use rstest::rstest;
use rusqlite::Connection;

use super::{Effect, LocalAddressing, Rotated, SendsFrom, SessionPool, SettleOutcome, Wanted};
use crate::escalation::{Ladder, State};
use crate::labels::PoolKey;
use crate::settings::{Affinity, Growth, PoolSettings};
use crate::store::TABLES;

/// One Session at a time, so the next request goes to the same Session
/// while it serves, and to a new one once it is retired.
const ONE: PoolSettings = PoolSettings {
    max_size: 1,
    max_uses: 50,
    max_age: Duration::from_mins(50),
    max_error_score: 3,
    growth: Growth::OnDemand,
    session_concurrency: Some(1),
    affinity: Affinity::Host,
    trial_interval: Some(Duration::from_mins(10)),
};

/// The pool's draws as the cases before on-demand growth make them: on the
/// domain's own host, a browser-page place always to be had.
trait Draws {
    fn drawn(
        &mut self,
        pool: &PoolKey,
        domain_key: &str,
        sends_from: SendsFrom,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> ServingSession;
}

impl Draws for SessionPool {
    fn drawn(
        &mut self,
        pool: &PoolKey,
        domain_key: &str,
        sends_from: SendsFrom,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> ServingSession {
        let wanted = Wanted {
            domain_key,
            host: domain_key,
            sends_from,
        };
        self.draw(pool, &wanted, settings, now, || true)
            .expect("a place is always to be had")
    }
}

/// 2026-01-05T09:00:00Z.
fn start() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(491_001)
}

/// An empty run file of a crawl, holding the pool's tables.
fn run_file() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
}

fn pool(seed: u64) -> SessionPool {
    SessionPool::open(&run_file(), Entropy::seeded(seed)).unwrap()
}

#[test]
fn lending_reserves_immediately_waits_for_peers_and_can_be_cancelled() {
    let mut pool = pool(1);
    let key = PoolKey::Run;
    let first = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    let peer = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert_eq!(peer.id, first.id);
    assert!(pool.reserve_for_lend(&first.id));
    assert!(!pool.reserve_for_lend(&peer.id));
    assert!(!pool.ready_to_lend(&first.id));
    assert!(
        pool.draw_reusing(&key, "loan.test", SendsFrom::Browser, &ONE, start())
            .is_none()
    );
    pool.settle(&peer, "loan.test", Effect::Neutral, &ONE, start());
    assert!(pool.ready_to_lend(&first.id));
    pool.finish_reservation(&first.id, false);
    let next = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert_eq!(next.id, first.id);
}

#[test]
fn lending_withdraws_only_the_browser_session_across_resume() {
    let file = run_file();
    let mut pool = pool(1);
    let key = PoolKey::Run;
    let first = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert!(pool.reserve_for_lend(&first.id));
    assert!(pool.ready_to_lend(&first.id));
    pool.lend_changes(&first.id).unwrap().write(&file).unwrap();
    pool.finish_reservation(&first.id, true);
    assert_eq!(pool.drain_notices().closable, Vec::<SessionId>::new());
    pool.settle(&first, "loan.test", Effect::Neutral, &ONE, start());
    assert_eq!(
        pool.drain_notices().closable,
        std::slice::from_ref(&first.id)
    );
    pool.changes().write(&file).unwrap();
    let mut resumed = SessionPool::open(&file, Entropy::seeded(2)).unwrap();
    let next = resumed.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert_ne!(next.id, first.id);
}

#[test]
fn a_delayed_score_cannot_restore_an_already_lent_session() {
    let file = run_file();
    let mut pool = pool(1);
    let key = PoolKey::Run;
    let first = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    let peer = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert!(pool.reserve_for_lend(&first.id));
    pool.settle(&peer, "loan.test", Effect::Success, &ONE, start());
    let delayed = pool.changes();
    pool.lend_changes(&first.id).unwrap().write(&file).unwrap();
    pool.finish_reservation(&first.id, true);
    pool.changes().write(&file).unwrap();
    delayed.write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(2)).unwrap();
    let next = resumed.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert_ne!(next.id, first.id);
}

#[rstest]
#[case::live(false)]
#[case::resumed(true)]
fn lending_a_pinned_session_prevents_draws_without_retiring_it_even_after_resume(
    #[case] resume: bool,
) {
    let file = run_file();
    let key = PoolKey::Run;
    let mut pool = pool(1).with_exempt_pools([key.clone()].into());
    let first = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert!(pool.reserve_for_lend(&first.id));
    let refused = pool.hold_refusal(&key).unwrap();
    pool.settle(&refused, "loan.test", Effect::Neutral, &ONE, start());
    assert!(pool.ready_to_lend(&first.id));
    pool.lend_changes(&first.id).unwrap().write(&file).unwrap();
    pool.finish_reservation(&first.id, true);
    pool.settle(&first, "loan.test", Effect::Neutral, &ONE, start());
    assert_eq!(pool.drain_notices().closable, Vec::<SessionId>::new());
    pool.changes().write(&file).unwrap();
    let mut sessions = if resume {
        SessionPool::open(&file, Entropy::seeded(2))
            .unwrap()
            .with_exempt_pools([key.clone()].into())
    } else {
        pool
    };
    let wanted = Wanted {
        domain_key: "loan.test",
        host: "loan.test",
        sends_from: SendsFrom::Browser,
    };
    assert!(
        sessions
            .draw(&key, &wanted, &ONE, start(), || true)
            .is_none()
    );
    assert!(
        sessions
            .draw_reusing(&key, "loan.test", SendsFrom::Browser, &ONE, start())
            .is_none()
    );
    assert_eq!(sessions.reserved_session(&key).unwrap().id, first.id);
    let transport = sessions.drawn(&key, "loan.test", SendsFrom::Transport, &ONE, start());
    assert!(!sessions.reserve_for_lend(&transport.id));
    assert_ne!(transport.id, first.id);
    assert_eq!(sessions.drain_notices().closable, Vec::<SessionId>::new());
}

#[test]
fn already_lent_by_sole_holder_requires_lent_unreserved_sole_browser_hold() {
    let file = run_file();
    let key = PoolKey::Run;
    let mut pool = pool(1);
    let first = pool.drawn(&key, "loan.test", SendsFrom::Browser, &ONE, start());
    assert!(
        !pool.already_lent_by_sole_holder(&first.id),
        "fresh unlent browser Session is not already lent"
    );

    assert!(pool.reserve_for_lend(&first.id));
    assert!(
        !pool.already_lent_by_sole_holder(&first.id),
        "reserved Session must not be treated as already_lent_by_sole_holder"
    );
    pool.lend_changes(&first.id).unwrap().write(&file).unwrap();
    pool.finish_reservation(&first.id, true);
    assert!(
        pool.already_lent_by_sole_holder(&first.id),
        "once lent, unreserved, and still held by one active attempt, sole holder may lend sequentially"
    );

    pool.settle(&first, "loan.test", Effect::Neutral, &ONE, start());
    assert!(
        !pool.already_lent_by_sole_holder(&first.id),
        "after sole holder settles, serving count drops to 0"
    );
}

fn serving(id: &str, proxy_tier: ProxyTier, revalidate: bool) -> ServingSession {
    ServingSession {
        id: SessionId(id.to_owned()),
        proxy_tier,
        revalidate,
    }
}

fn ids(served: &[ServingSession]) -> Vec<&str> {
    served.iter().map(|session| session.id.0.as_str()).collect()
}

/// Covers: `story:6-250`
#[rstest]
#[case::three_failed_page_checks(
    vec![Effect::PageCheckFailed, Effect::PageCheckFailed, Effect::PageCheckFailed],
    "session-2"
)]
#[case::two_failed_page_checks(vec![Effect::PageCheckFailed, Effect::PageCheckFailed], "session-1")]
#[case::a_success_takes_a_half_off(
    vec![Effect::PageCheckFailed, Effect::PageCheckFailed, Effect::Success, Effect::PageCheckFailed],
    "session-1"
)]
#[case::a_half_left_after_the_success(
    vec![
        Effect::PageCheckFailed,
        Effect::PageCheckFailed,
        Effect::Success,
        Effect::PageCheckFailed,
        Effect::PageCheckFailed,
    ],
    "session-2"
)]
#[case::successes_never_go_below_zero(
    vec![
        Effect::Success,
        Effect::Success,
        Effect::PageCheckFailed,
        Effect::PageCheckFailed,
        Effect::PageCheckFailed,
    ],
    "session-2"
)]
fn a_session_is_retired_once_its_error_score_reaches_the_maximum(
    #[case] effects: Vec<Effect>,
    #[case] next: &str,
) {
    let mut pool = pool(1);
    for effect in effects {
        let session = pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        );
        pool.settle(&session, "shop.test", effect, &ONE, start());
    }

    let session = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );

    assert_eq!(session.id.0, next);
}

/// Covers: `story:6-250`
#[test]
fn a_session_is_retired_after_its_uses() {
    let settings = PoolSettings { max_uses: 3, ..ONE };
    let mut pool = pool(1);

    let served: Vec<ServingSession> = (0..4)
        .map(|_| {
            pool.drawn(
                &PoolKey::Run,
                "shop.test",
                SendsFrom::Browser,
                &settings,
                start(),
            )
        })
        .collect();

    assert_eq!(
        ids(&served),
        ["session-1", "session-1", "session-1", "session-2"]
    );
}

/// Covers: `story:6-250`
#[rstest]
#[case::just_before(Duration::from_millis(2_999_999), "session-1")]
#[case::at_its_age(Duration::from_mins(50), "session-2")]
fn a_session_is_retired_at_its_age(#[case] later: Duration, #[case] next: &str) {
    let mut pool = pool(1);
    pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );

    let session = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start() + later,
    );

    assert_eq!(session.id.0, next);
}

/// Covers: `story:6-250`
#[test]
fn requests_rotate_across_the_sessions_open_once_the_pool_is_full() {
    let settings = PoolSettings {
        max_size: 3,
        max_uses: 1_000,
        ..ONE
    };
    let mut pool = pool(5);

    let served: Vec<ServingSession> = (0..300)
        .map(|_| {
            pool.drawn(
                &PoolKey::Run,
                "shop.test",
                SendsFrom::Browser,
                &settings,
                start(),
            )
        })
        .collect();

    let count = |id: &str| {
        ids(&served)
            .into_iter()
            .filter(|served| *served == id)
            .count()
    };
    assert_eq!(
        (
            ids(&served[..3]),
            count("session-1") >= 60,
            count("session-2") >= 60,
            count("session-3") >= 60,
            count("session-4"),
        ),
        (
            vec!["session-1", "session-2", "session-3"],
            true,
            true,
            true,
            0
        )
    );
}

/// A Session drawn only to read a site's files is one already open for
/// its client while there is one, though the pool has room; a Session of
/// the other client never serves it, and a plain draw still opens a new
/// one while there is room (#2422).
#[test]
fn a_draw_reusing_takes_an_open_session_of_its_client_while_one_is_open() {
    let settings = PoolSettings { max_size: 3, ..ONE };
    let mut pool = pool(5);
    let mut draw = |reusing: bool, sends_from: SendsFrom| {
        let drawn = if reusing {
            pool.draw_reusing(&PoolKey::Run, "shop.test", sends_from, &settings, start())
        } else {
            Some(pool.drawn(&PoolKey::Run, "shop.test", sends_from, &settings, start()))
        };
        drawn.map(|drawn| drawn.id.0)
    };

    let served = [
        draw(false, SendsFrom::Browser),
        draw(true, SendsFrom::Transport),
        draw(true, SendsFrom::Transport),
        draw(false, SendsFrom::Transport),
    ];

    assert_eq!(
        served,
        ["session-1", "session-2", "session-2", "session-3"].map(|id| Some(id.to_owned()))
    );
}

/// A pool with no room and no Session of the reading client open draws
/// none to read a site's files, rather than retire the Session an attempt
/// was just given, which keeps serving the next (#2422).
#[test]
fn a_draw_reusing_retires_no_session_to_make_room() {
    let settings = PoolSettings { max_size: 1, ..ONE };
    let mut pool = pool(5);
    let browser = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );

    let reader = pool.draw_reusing(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Transport,
        &settings,
        start(),
    );
    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );

    assert_eq!((reader, next.id), (None, browser.id));
}

/// Covers: `story:6-250`
#[rstest]
#[case::the_same_seed(7, true)]
#[case::another_seed(8, false)]
fn which_session_serves_a_request_is_drawn_from_the_entropy_seed(
    #[case] seed: u64,
    #[case] same: bool,
) {
    let settings = PoolSettings {
        max_size: 4,
        max_uses: 1_000,
        ..ONE
    };
    let draws = |seed: u64| {
        let mut pool = pool(seed);
        (0..40)
            .map(|_| {
                pool.drawn(
                    &PoolKey::Run,
                    "shop.test",
                    SendsFrom::Browser,
                    &settings,
                    start(),
                )
                .id
                .0
            })
            .collect::<Vec<String>>()
    };

    let (first, second) = (draws(7), draws(seed));

    assert_eq!(first == second, same);
}

/// Covers: `story:6-251`
#[rstest]
#[case::ip_block(BlockCause::IpBlock, ProxyTier::Isp)]
#[case::rate_limit(BlockCause::RateLimit, ProxyTier::Isp)]
#[case::challenge(BlockCause::Challenge, ProxyTier::Datacenter)]
#[case::captcha(BlockCause::Captcha, ProxyTier::Datacenter)]
fn a_block_that_escalates_retires_its_session_and_the_replacement_opens_at_its_tier(
    #[case] cause: BlockCause,
    #[case] tier: ProxyTier,
) {
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.settle(&blocked, "shop.test", Effect::Blocked(cause), &ONE, start());

    let replacement = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let elsewhere = pool.drawn(
        &PoolKey::Run,
        "books.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );

    assert_eq!(
        (replacement, elsewhere.proxy_tier),
        (serving("session-2", tier, false), ProxyTier::Datacenter)
    );
}

/// Covers: `story:6-251`
#[test]
fn each_escalation_moves_its_domain_one_proxy_tier_up_to_the_top() {
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let mut tiers = Vec::new();
    for _ in 0..4 {
        let session = pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        );
        tiers.push(session.proxy_tier);
        pool.settle(
            &session,
            "shop.test",
            Effect::Blocked(BlockCause::IpBlock),
            &ONE,
            start(),
        );
    }

    tiers.push(
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        )
        .proxy_tier,
    );

    assert_eq!(
        tiers,
        [
            ProxyTier::Datacenter,
            ProxyTier::Isp,
            ProxyTier::Residential,
            ProxyTier::Mobile,
            ProxyTier::Mobile,
        ]
    );
}

/// With no paid proxy pool configured (empty ladder), a 403 retires the
/// Session and keeps the domain at `ProxyTier::None`, spending nothing.
///
/// Covers: `story:8-221`
#[test]
fn without_a_configured_proxy_ladder_a_block_retires_the_session_and_spends_nothing() {
    let mut pool = pool(1);
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let outcome = pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &ONE,
        start(),
    );
    let replacement = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    assert_eq!(
        (outcome, replacement),
        (
            SettleOutcome::Unchanged,
            serving("session-2", ProxyTier::None, false)
        )
    );
}

/// A second in-flight block on a Session already retired by a block is a
/// late row (`block_on_retired_session`): it does not double-escalate the
/// domain.
///
/// Covers: `story:8-240`
#[test]
fn a_late_block_on_a_block_retired_session_does_not_double_escalate() {
    let settings = PoolSettings {
        max_size: 2,
        session_concurrency: None,
        ..ONE
    };
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let first = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    let second = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    assert_eq!(first.id, second.id);

    let first_outcome = pool.settle(
        &first,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        start(),
    );
    let second_outcome = pool.settle(
        &second,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        start(),
    );
    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    assert_eq!(
        (
            first_outcome,
            second_outcome,
            next.proxy_tier,
            pool.escalation_state("shop.test")
        ),
        (
            SettleOutcome::Escalated { budget: 4 },
            SettleOutcome::LateBlock { budget: 4 },
            ProxyTier::Isp,
            State::Escalated,
        )
    );
}

/// A refusal of a Session's transport, answered by its Label's comparison
/// (#2419), retires that Session and leaves its domain's proxy tier where
/// it was; a browser Session refused after it moves the domain up.
///
/// Covers: `story:6-251`
#[test]
fn a_refused_transport_retires_its_session_without_moving_the_proxy_tier() {
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let refused = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Transport,
        &ONE,
        start(),
    );
    pool.settle(
        &refused,
        "shop.test",
        Effect::TransportRefused,
        &ONE,
        start(),
    );
    let browser = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.settle(
        &browser,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &ONE,
        start(),
    );

    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );

    assert_eq!(
        (browser, next),
        (
            serving("session-2", ProxyTier::Datacenter, false),
            serving("session-3", ProxyTier::Isp, false)
        )
    );
}

/// Covers: `story:6-251`
#[rstest]
#[case::payment_required(BlockCause::PaymentRequired)]
#[case::consent_required(BlockCause::ConsentRequired)]
#[case::decoy(BlockCause::Decoy)]
fn a_block_that_never_rotates_leaves_its_session_serving(#[case] cause: BlockCause) {
    let settings = PoolSettings {
        max_error_score: 1,
        ..ONE
    };
    let mut pool = pool(1);
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(cause),
        &settings,
        start(),
    );

    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );

    assert_eq!(next, serving("session-1", ProxyTier::None, false));
}

/// Covers: `story:6-251`
#[test]
fn a_block_on_a_session_already_retired_still_moves_its_domain_up() {
    let settings = PoolSettings { max_uses: 1, ..ONE };
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.drawn(
        &PoolKey::Run,
        "books.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        start(),
    );

    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );

    assert_eq!(next, serving("session-3", ProxyTier::Isp, false));
}

/// Covers: `story:6-255`
#[test]
fn a_pool_read_again_from_run_state_keeps_its_sessions_and_revalidates_each_on_its_first_page() {
    let settings = PoolSettings { max_size: 2, ..ONE };
    let ladder = Ladder::from_kinds(ProxyKind::ALL.to_vec());
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(1))
        .unwrap()
        .with_ladder(ladder.clone());
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        start(),
    );
    pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.drawn(
        &PoolKey::Run,
        "books.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.changes().write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(2))
        .unwrap()
        .with_ladder(ladder);
    let served = [
        resumed.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &settings,
            start(),
        ),
        resumed.drawn(
            &PoolKey::Run,
            "books.test",
            SendsFrom::Browser,
            &settings,
            start(),
        ),
        resumed.drawn(
            &PoolKey::Run,
            "books.test",
            SendsFrom::Browser,
            &settings,
            start(),
        ),
    ];

    assert_eq!(
        served,
        [
            serving("session-2", ProxyTier::Isp, true),
            serving("session-3", ProxyTier::Datacenter, true),
            serving("session-3", ProxyTier::Datacenter, false),
        ]
    );
}

fn label(name: &str) -> PoolKey {
    PoolKey::Label(name.to_owned())
}

/// Covers: `story:5-136`
#[test]
fn a_labels_own_pool_keeps_its_sessions_apart_from_the_runs() {
    let mut pool = pool(1);

    let served = [
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        pool.drawn(
            &label("account"),
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        pool.drawn(
            &label("account"),
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        pool.drawn(
            &label("orders"),
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
    ];

    assert_eq!(
        ids(&served),
        [
            "session-1",
            "account.session-1",
            "session-1",
            "account.session-1",
            "orders.session-1",
        ]
    );
}

/// Covers: `story:5-138`
#[rstest]
#[case::the_runs_pool(PoolKey::Run, "session-2")]
#[case::a_labels_pool(label("account"), "account.session-2")]
fn a_block_on_a_pools_session_retires_it_and_the_replacement_is_a_new_session(
    #[case] key: PoolKey,
    #[case] replacement: &str,
) {
    let mut pool = pool(1).with_ladder(Ladder::from_kinds(ProxyKind::ALL.to_vec()));
    let blocked = pool.drawn(&key, "shop.test", SendsFrom::Browser, &ONE, start());
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &ONE,
        start(),
    );

    let next = pool.drawn(&key, "shop.test", SendsFrom::Browser, &ONE, start());

    assert_eq!(next, serving(replacement, ProxyTier::Isp, false));
}

/// Covers: `story:5-138`
#[rstest]
#[case::challenge(BlockCause::Challenge, true)]
#[case::captcha(BlockCause::Captcha, true)]
#[case::ip_block(BlockCause::IpBlock, false)]
#[case::rate_limit(BlockCause::RateLimit, false)]
#[case::decoy(BlockCause::Decoy, false)]
fn a_challenge_moves_its_domain_to_the_browser_tier(
    #[case] cause: BlockCause,
    #[case] browser: bool,
) {
    let mut pool = pool(1);
    let blocked = pool.drawn(
        &label("account"),
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.settle(&blocked, "shop.test", Effect::Blocked(cause), &ONE, start());

    let moved = (pool.browser("shop.test"), pool.browser("books.test"));

    assert_eq!(moved, (browser, false));
}

/// Covers: `story:5-138`
#[test]
fn a_retired_session_closes_once_no_attempt_holds_it() {
    let mut pool = pool(1);
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let also = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::Challenge),
        &ONE,
        start(),
    );
    let while_held = pool.drain_notices().closable;

    pool.settle(&also, "shop.test", Effect::Success, &ONE, start());

    assert_eq!(
        (
            while_held,
            pool.drain_notices().closable,
            pool.drain_notices().closable,
        ),
        (
            Vec::new(),
            vec![SessionId("session-1".to_owned())],
            Vec::new()
        )
    );
}

/// Covers: `story:5-136`, `story:5-138`
#[test]
fn the_pools_read_again_from_run_state_keep_each_labels_sessions_and_the_browser_tier() {
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(1)).unwrap();
    pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let blocked = pool.drawn(
        &label("account"),
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::Challenge),
        &ONE,
        start(),
    );
    pool.drawn(
        &label("account"),
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    pool.changes().write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(2)).unwrap();
    let served = [
        resumed.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        resumed.drawn(
            &label("account"),
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
    ];

    assert_eq!(
        (served, resumed.browser("shop.test")),
        (
            [
                serving("session-1", ProxyTier::None, true),
                serving("account.session-2", ProxyTier::None, true),
            ],
            true
        )
    );
}

/// A host that holds every address, as Linux holds all of `127.0.0.0/8`.
struct EveryAddress;

impl Host for EveryAddress {
    fn holds(&self, _address: IpAddr) -> bool {
        true
    }

    fn interface(&self, _name: &str) -> Option<Vec<IpAddr>> {
        None
    }

    fn addresses(&self) -> Vec<IpAddr> {
        Vec::new()
    }

    fn binds_any_of(&self, _prefix: Ipv6Prefix) -> bool {
        false
    }
}

/// Room for ten Sessions, each request opening a new one (`eager`).
const ROOMY: PoolSettings = PoolSettings {
    max_size: 10,
    growth: Growth::Eager,
    ..ONE
};

/// Sessions spread over `addresses` in /30 blocks, sending through a proxy
/// when `proxied`.
fn local(addresses: &[[u8; 4]], proxied: bool) -> LocalAddressing {
    LocalAddressing::new(
        Rotation::new(
            LocalAddresses::Addresses(
                addresses
                    .iter()
                    .map(|octets| IpAddr::from(*octets))
                    .collect(),
            ),
            BlockSizes { ipv4: 30, ipv6: 64 },
        ),
        BlockSizes { ipv4: 30, ipv6: 64 },
        Arc::new(EveryAddress),
        proxied,
    )
}

/// The IPv4 address the Session `served` holds.
fn address_of(pool: &SessionPool, served: &ServingSession) -> [u8; 4] {
    pool.local_addresses(&served.id)
        .unwrap()
        .unwrap()
        .ipv4
        .unwrap()
        .octets()
}

/// Draws a Session for `domain` and settles it with `effect`, answering
/// its address.
fn served(pool: &mut SessionPool, domain: &str, effect: Effect) -> [u8; 4] {
    let served = pool.drawn(&PoolKey::Run, domain, SendsFrom::Browser, &ROOMY, start());
    let address = address_of(pool, &served);
    pool.settle(&served, domain, effect, &ROOMY, start());
    address
}

/// Without a proxy, a Session a block retired is replaced by one outside
/// every /30 blocked on its domain during the run, where round robin
/// would have gone back into one; another domain keeps round robin.
///
/// Covers: `story:4-109`
#[rstest]
#[case::ip_block(BlockCause::IpBlock)]
#[case::rate_limit(BlockCause::RateLimit)]
#[case::challenge(BlockCause::Challenge)]
fn a_replacement_after_a_block_takes_an_address_outside_every_block_blocked_on_its_domain(
    #[case] cause: BlockCause,
) {
    let mut pool = pool(1).with_local_addresses(local(
        &[[127, 0, 0, 2], [127, 0, 0, 3], [127, 0, 0, 4]],
        false,
    ));

    let addresses = [
        served(&mut pool, "shop.test", Effect::Blocked(cause)),
        served(&mut pool, "shop.test", Effect::Success),
        served(&mut pool, "shop.test", Effect::Success),
        served(&mut pool, "books.test", Effect::Success),
    ];

    assert_eq!(
        (addresses, pool.drain_notices().rotated),
        (
            [
                [127, 0, 0, 2],
                [127, 0, 0, 4],
                [127, 0, 0, 4],
                [127, 0, 0, 2]
            ],
            Vec::new()
        )
    );
}

/// With every block blocked on the domain, the replacement rotates within
/// a block, and the pool says which Session did, for the Run report.
///
/// Covers: `story:4-109`
#[test]
fn with_every_block_blocked_a_replacement_rotates_within_a_block_and_says_so() {
    let mut pool = pool(1).with_local_addresses(local(&[[127, 0, 0, 2], [127, 0, 0, 4]], false));
    let ip_block = Effect::Blocked(BlockCause::IpBlock);

    let addresses = [
        served(&mut pool, "shop.test", ip_block.clone()),
        served(&mut pool, "shop.test", ip_block),
        served(&mut pool, "shop.test", Effect::Success),
    ];

    assert_eq!(
        (addresses, pool.drain_notices().rotated),
        (
            [[127, 0, 0, 2], [127, 0, 0, 4], [127, 0, 0, 2]],
            vec![Rotated {
                session: SessionId("session-3".to_owned()),
                domain_key: "shop.test".to_owned(),
            }]
        )
    );
}

/// With a proxy, whose exit rotates instead (ADR 0021), the replacement
/// keeps the local address of the Session the block retired.
///
/// Covers: `story:4-109`
#[test]
fn with_a_proxy_the_replacement_keeps_the_retired_sessions_address() {
    let mut pool = pool(1).with_local_addresses(local(&[[127, 0, 0, 2], [127, 0, 0, 4]], true));

    let addresses = [
        served(&mut pool, "shop.test", Effect::Blocked(BlockCause::IpBlock)),
        served(&mut pool, "shop.test", Effect::Success),
        served(&mut pool, "shop.test", Effect::Success),
    ];

    assert_eq!(
        (addresses, pool.drain_notices().rotated),
        ([[127, 0, 0, 2], [127, 0, 0, 2], [127, 0, 0, 4]], Vec::new())
    );
}

/// A pool read again from run state keeps each Session's address and the
/// blocks blocked on each domain.
///
/// Covers: `story:4-109`
#[test]
fn a_pool_read_again_from_run_state_keeps_its_addresses_and_blocked_blocks() {
    let addresses = [[127, 0, 0, 2], [127, 0, 0, 3], [127, 0, 0, 4]];
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(1))
        .unwrap()
        .with_local_addresses(local(&addresses, false));
    served(&mut pool, "shop.test", Effect::Blocked(BlockCause::IpBlock));
    let open = pool.drawn(
        &PoolKey::Run,
        "books.test",
        SendsFrom::Browser,
        &ROOMY,
        start(),
    );
    let before = address_of(&pool, &open);
    pool.changes().write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(2))
        .unwrap()
        .with_local_addresses(local(&addresses, false));
    let kept = address_of(&resumed, &open);
    let replacement = served(&mut resumed, "shop.test", Effect::Success);

    assert_eq!(
        (before, kept, replacement),
        ([127, 0, 0, 4], [127, 0, 0, 4], [127, 0, 0, 4])
    );
}

/// A block met by an attempt whose Session the pool retired while it was
/// in flight, here for its uses, still blocks that Session's block on the
/// domain: the replacement for the domain skips the address round robin
/// would give it there.
///
/// Covers: `story:4-109`
#[test]
fn a_block_met_after_its_session_was_retired_still_blocks_its_block() {
    let settings = PoolSettings {
        max_uses: 1,
        ..ROOMY
    };
    let mut pool = pool(1).with_local_addresses(local(&[[127, 0, 0, 2], [127, 0, 0, 4]], false));
    let blocked = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    let other = pool.drawn(
        &PoolKey::Run,
        "books.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.settle(
        &blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        start(),
    );
    let other_address = address_of(&pool, &other);
    pool.settle(&other, "books.test", Effect::Success, &settings, start());

    let replacement = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );

    assert_eq!(
        (other_address, address_of(&pool, &replacement)),
        ([127, 0, 0, 4], [127, 0, 0, 4])
    );
}

/// Where each request of `clients` was sent from, by the ID of the Session
/// that served it.
fn clients_by_session(
    pool: &mut SessionPool,
    settings: &PoolSettings,
    clients: impl IntoIterator<Item = SendsFrom>,
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<SendsFrom>> {
    let mut by_session: std::collections::BTreeMap<_, std::collections::BTreeSet<_>> =
        std::collections::BTreeMap::new();
    for client in clients {
        let served = pool.drawn(&PoolKey::Run, "shop.test", client, settings, start());
        by_session.entry(served.id.0).or_default().insert(client);
    }
    by_session
}

/// A Session sends from one client for its life: a Session that served a
/// request from its own HTTP transport never serves one its browser sends,
/// and the reverse, whichever client the pool met first.
///
/// Covers: `story:6-250`
#[rstest]
#[case::the_transport_first(SendsFrom::Transport, SendsFrom::Browser)]
#[case::the_browser_first(SendsFrom::Browser, SendsFrom::Transport)]
fn a_session_never_serves_a_request_of_the_other_client(
    #[case] first: SendsFrom,
    #[case] other: SendsFrom,
) {
    let settings = PoolSettings {
        max_size: 3,
        max_uses: 1_000,
        ..ONE
    };
    let mut pool = pool(5);
    let clients = (0..300).map(|turn| if turn % 3 == 0 { first } else { other });

    let by_session = clients_by_session(&mut pool, &settings, clients);

    let mixed: Vec<&String> = by_session
        .iter()
        .filter(|(_, clients)| clients.len() > 1)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(mixed, Vec::<&String>::new());
}

/// The pool's Sessions, each with where it sends from and why it was
/// retired, as the run file keeps them.
fn stored_sessions(file: &Connection) -> Vec<(i64, String, Option<String>)> {
    file.prepare(
        "SELECT position, sends_from, retired_because FROM pool_sessions ORDER BY position",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// `session.pool.max_size` counts every Session of a pool whatever its
/// client: a pool full of one kind retires one of its Sessions to open
/// one of the other, recorded as `pool_full`.
///
/// Covers: `story:6-250`
#[test]
fn the_pools_size_bounds_both_clients_together_and_a_full_pool_makes_room_for_the_other() {
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(1)).unwrap();

    let served = [
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Transport,
            &ONE,
            start(),
        ),
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &ONE,
            start(),
        ),
        pool.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Transport,
            &ONE,
            start(),
        ),
    ];
    pool.changes().write(&file).unwrap();

    let named = |name: &str| name.to_owned();
    assert_eq!(
        (ids(&served), stored_sessions(&file)),
        (
            vec!["session-1", "session-2", "session-3"],
            vec![
                (1, named("transport"), Some(named("pool_full"))),
                (2, named("browser"), Some(named("pool_full"))),
                (3, named("transport"), None),
            ]
        )
    );
}

/// With room for both, a pool keeps a Session of each client open, and
/// each request goes to the one of its own client.
///
/// Covers: `story:6-250`
#[test]
fn a_pool_with_room_for_both_keeps_one_session_of_each_client() {
    let settings = PoolSettings { max_size: 2, ..ONE };
    let mut pool = pool(1);

    let served = [
        SendsFrom::Transport,
        SendsFrom::Browser,
        SendsFrom::Transport,
        SendsFrom::Browser,
    ]
    .map(|client| pool.drawn(&PoolKey::Run, "shop.test", client, &settings, start()));

    assert_eq!(
        ids(&served),
        ["session-1", "session-2", "session-1", "session-2"]
    );
}

/// A resumed crawl's Sessions come back with the client they had.
///
/// Covers: `story:6-255`
#[test]
fn a_sessions_client_reads_back_from_the_run_file_after_a_resume() {
    let settings = PoolSettings { max_size: 2, ..ONE };
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(1)).unwrap();
    pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Transport,
        &settings,
        start(),
    );
    pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        start(),
    );
    pool.changes().write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(2)).unwrap();
    let served = [
        resumed.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Browser,
            &settings,
            start(),
        ),
        resumed.drawn(
            &PoolKey::Run,
            "shop.test",
            SendsFrom::Transport,
            &settings,
            start(),
        ),
    ];

    assert_eq!(
        served,
        [
            serving("session-2", ProxyTier::None, true),
            serving("session-1", ProxyTier::None, true),
        ]
    );
}

/// A run file whose pool table predates the Sessions' client is not
/// resumed: opening its pool says why and what to do.
///
/// Covers: `story:6-255`
#[test]
fn a_run_file_whose_pool_table_predates_the_sessions_client_is_not_resumed() {
    let file = Connection::open_in_memory().unwrap();
    file.execute_batch(
        "CREATE TABLE pool_sessions (
            pool TEXT NOT NULL,
            position INTEGER NOT NULL,
            proxy_tier TEXT NOT NULL,
            opened_at INTEGER NOT NULL,
            uses INTEGER NOT NULL,
            error_score REAL NOT NULL,
            retired_because TEXT,
            address_ordinal INTEGER,
            PRIMARY KEY (pool, position)
        ) STRICT;
        INSERT INTO pool_sessions VALUES ('', 1, 'none', 0, 1, 0.0, NULL, NULL);",
    )
    .unwrap();
    for statement in TABLES.statements {
        file.execute(statement, []).unwrap();
    }

    let refused = SessionPool::open(&file, Entropy::seeded(1)).unwrap_err();

    assert_eq!(refused.to_string(), crate::store::PREDATES_CLIENTS);
}

/// With `escalation.trial_interval` set short, a periodic trial on the
/// cheaper kind brings the domain down when it succeeds (`TrialPassed`) and
/// leaves it up when it is blocked again (`TrialBlocked`), rescheduling the
/// next trial; `escalation.trial_interval: null` (`None`) runs no trial
/// (#1141).
///
/// Covers: `story:8-220`, `setting:escalation.trial_interval`
#[test]
fn periodic_trial_steps_down_on_success_stays_up_on_block_and_none_runs_no_trial() {
    let ladder = Ladder::from_kinds(vec![
        ProxyKind::Datacenter,
        ProxyKind::Isp,
        ProxyKind::Residential,
    ]);
    let settings = PoolSettings {
        trial_interval: Some(Duration::from_secs(10)),
        ..ONE
    };
    let mut pool = pool(1).with_ladder(ladder.clone());
    let draw = |p: &mut SessionPool, s: &PoolSettings, at| {
        p.drawn(&PoolKey::Run, "shop.test", SendsFrom::Browser, s, at)
    };
    let t0 = start();

    // Climb datacenter -> isp -> residential.
    let s1 = draw(&mut pool, &settings, t0);
    assert_eq!(s1.proxy_tier, ProxyTier::Datacenter);
    pool.settle(
        &s1,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t0,
    );
    let s2 = draw(&mut pool, &settings, t0);
    assert_eq!(s2.proxy_tier, ProxyTier::Isp);
    pool.settle(
        &s2,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t0,
    );
    assert_eq!(pool.escalation_state("shop.test"), State::Escalated);

    // Before the interval elapses, requests stay at residential.
    let before = draw(&mut pool, &settings, t0 + Duration::from_secs(9));
    assert_eq!(before.proxy_tier, ProxyTier::Residential);
    pool.settle(
        &before,
        "shop.test",
        Effect::Success,
        &settings,
        t0 + Duration::from_secs(9),
    );

    // At t0 + 10s, a trial runs at isp; if blocked, domain stays at residential
    // and reschedules for t0 + 20s.
    let t1 = t0 + Duration::from_secs(10);
    let trial_blocked = draw(&mut pool, &settings, t1);
    assert_eq!(trial_blocked.proxy_tier, ProxyTier::Isp);
    assert_eq!(pool.escalation_state("shop.test"), State::Trialing);
    let blocked_outcome = pool.settle(
        &trial_blocked,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t1,
    );
    assert_eq!(blocked_outcome, SettleOutcome::Escalated { budget: 3 });
    assert_eq!(pool.escalation_state("shop.test"), State::Escalated);

    // Immediately after the blocked trial, the replacement runs at residential.
    let after_block = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t1,
    );
    assert_eq!(after_block.proxy_tier, ProxyTier::Residential);
    pool.settle(&after_block, "shop.test", Effect::Success, &settings, t1);

    // At t0 + 20s, another trial runs at isp; when it succeeds, domain steps
    // down to isp (still Escalated, since datacenter is below).
    let t2 = t1 + Duration::from_secs(10);
    let trial_ok_1 = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t2,
    );
    assert_eq!(trial_ok_1.proxy_tier, ProxyTier::Isp);
    pool.settle(&trial_ok_1, "shop.test", Effect::Success, &settings, t2);
    assert_eq!(pool.escalation_state("shop.test"), State::Escalated);
    let at_isp = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t2,
    );
    assert_eq!(at_isp.proxy_tier, ProxyTier::Isp);
    pool.settle(&at_isp, "shop.test", Effect::Success, &settings, t2);

    // At t0 + 30s, trial runs at datacenter; when it succeeds, domain returns
    // to Base at datacenter.
    let t3 = t2 + Duration::from_secs(10);
    let trial_ok_2 = draw(&mut pool, &settings, t3);
    assert_eq!(trial_ok_2.proxy_tier, ProxyTier::Datacenter);
    pool.settle(&trial_ok_2, "shop.test", Effect::Success, &settings, t3);
    assert_eq!(pool.escalation_state("shop.test"), State::Base);
}

/// With `escalation.trial_interval: null` (`None`), no periodic trial ever
/// runs (#1141).
///
/// Covers: `story:8-220`
#[test]
fn trial_interval_none_runs_no_trial() {
    let ladder = Ladder::from_kinds(vec![
        ProxyKind::Datacenter,
        ProxyKind::Isp,
        ProxyKind::Residential,
    ]);
    let no_trial = PoolSettings {
        trial_interval: None,
        ..ONE
    };
    let mut off_pool = self::pool(2).with_ladder(ladder);
    let t0 = start();
    let first = off_pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &no_trial,
        t0,
    );
    off_pool.settle(
        &first,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &no_trial,
        t0,
    );
    let later = off_pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &no_trial,
        t0 + Duration::from_hours(24),
    );
    assert_eq!(
        (later.proxy_tier, off_pool.escalation_state("shop.test")),
        (ProxyTier::Isp, State::Escalated)
    );
}

/// With no costlier kind left and a rotatable provider rung, a block retires
/// the Session and returns `SettleOutcome::Rotated { budget }`, opening a
/// fresh Session on the next draw; once the budget is spent, `should_re_admit`
/// returns `false` (#1141).
///
/// Covers: `story:8-222`
#[test]
fn rotation_within_a_provider_retires_and_opens_a_fresh_session_until_budget_is_spent() {
    let ladder = Ladder::build(
        &[crate::escalation::LadderRung {
            kind: ProxyKind::Datacenter,
            rotatable: true,
        }],
        None,
        None,
    );
    let mut pool = pool(1).with_ladder(ladder);
    let first = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let outcome = pool.settle(
        &first,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &ONE,
        start(),
    );
    let second = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    assert_eq!(
        (
            first.id.0.as_str(),
            second.id.0.as_str(),
            second.proxy_tier,
            outcome,
            outcome.should_re_admit(0),
            outcome.should_re_admit(1),
        ),
        (
            "session-1",
            "session-2",
            ProxyTier::Datacenter,
            SettleOutcome::Rotated { budget: 1 },
            true,
            false,
        )
    );
}

/// `payment_required`, `consent_required`, `decoy` and a Wall allowance
/// refetch's refusal never escalate, rotate or retire the Session (#1145).
///
/// Covers: `story:8-223`
#[rstest]
#[case::payment_required(Effect::Blocked(BlockCause::PaymentRequired))]
#[case::consent_required(Effect::Blocked(BlockCause::ConsentRequired))]
#[case::decoy(Effect::Blocked(BlockCause::Decoy))]
#[case::wall_refetch_refused(Effect::WallRefetchRefused)]
fn the_four_stopping_causes_never_escalate_rotate_or_retire(#[case] effect: Effect) {
    let ladder = Ladder::build(
        &[
            crate::escalation::LadderRung {
                kind: ProxyKind::Datacenter,
                rotatable: true,
            },
            crate::escalation::LadderRung {
                kind: ProxyKind::Isp,
                rotatable: true,
            },
        ],
        None,
        None,
    );
    let mut pool = pool(1).with_ladder(ladder);
    let first = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    let outcome = pool.settle(&first, "shop.test", effect, &ONE, start());
    let next = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &ONE,
        start(),
    );
    assert_eq!(
        (
            outcome,
            first.id.0.as_str(),
            next.id.0.as_str(),
            next.proxy_tier,
            pool.escalation_state("shop.test"),
        ),
        (
            SettleOutcome::Unchanged,
            "session-1",
            "session-1",
            ProxyTier::Datacenter,
            State::Base,
        )
    );
}

/// Browser Sessions receive contiguous 0-based `source_ordinal`s for
/// `session.pool.sources` rotation, skipping transport-only Sessions and
/// preserving ordinals across run-state reopen (#1081).
///
/// Covers: `story:6-252`
#[test]
fn source_ordinal_counts_only_browser_sessions_and_survives_resume() {
    let file = run_file();
    let mut pool = SessionPool::open(&file, Entropy::seeded(42)).unwrap();
    let eager = PoolSettings {
        max_size: 4,
        growth: Growth::Eager,
        ..ONE
    };
    let b1 = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &eager,
        start(),
    );
    let t1 = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Transport,
        &eager,
        start(),
    );
    let b2 = pool.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &eager,
        start(),
    );
    assert_eq!(
        (
            pool.source_ordinal(&b1.id),
            pool.source_ordinal(&t1.id),
            pool.source_ordinal(&b2.id),
        ),
        (Some(0), None, Some(1))
    );
    pool.changes().write(&file).unwrap();

    let mut resumed = SessionPool::open(&file, Entropy::seeded(42)).unwrap();
    let b3 = resumed.drawn(
        &PoolKey::Run,
        "shop.test",
        SendsFrom::Browser,
        &eager,
        start(),
    );
    assert_eq!(
        (
            resumed.source_ordinal(&b1.id),
            resumed.source_ordinal(&t1.id),
            resumed.source_ordinal(&b2.id),
            resumed.source_ordinal(&b3.id),
        ),
        (Some(0), None, Some(1), Some(2))
    );
}

/// An exempt pool (Profile directory used in place or Borrowed browser, ADR
/// 0056) keeps one browser Session and never rotates, retires, or escalates it
/// on `max_uses`, `max_age`, `max_error_score`, blocks, `Growth::Eager`, or
/// `PoolFull` (even when a transport site-file reader opens under `max_size: 1`),
/// while non-exempt pools in the same crawl still rotate, retire, and escalate.
///
/// Covers: `story:6-254`
#[test]
fn exempt_pool_never_rotates_retires_or_escalates_while_other_pools_still_rotate() {
    use std::collections::BTreeSet;

    use crate::escalation::LadderRung;

    let exempt_pool = PoolKey::Run;
    let rotating_pool = PoolKey::Label("public".to_owned());
    let ladder = Ladder::build(
        &[
            LadderRung {
                kind: ProxyKind::Datacenter,
                rotatable: true,
            },
            LadderRung {
                kind: ProxyKind::Residential,
                rotatable: true,
            },
        ],
        Some(ProxyKind::Datacenter),
        None,
    );
    let mut pool = pool(7)
        .with_ladder(ladder)
        .with_exempt_pools(BTreeSet::from([exempt_pool.clone()]));
    assert!(pool.is_exempt(&exempt_pool));
    assert!(!pool.is_exempt(&rotating_pool));
    let settings = PoolSettings {
        max_size: 1,
        max_uses: 1,
        max_age: Duration::from_secs(60),
        max_error_score: 1,
        growth: Growth::Eager,
        session_concurrency: Some(1),
        affinity: Affinity::Host,
        trial_interval: Some(Duration::from_mins(10)),
    };

    let t0 = start();
    let first = pool.drawn(&exempt_pool, "shop.test", SendsFrom::Browser, &settings, t0);
    // Blocks that would normally retire/escalate never retire or escalate the exempt Session.
    for effect in [
        Effect::Blocked(BlockCause::IpBlock),
        Effect::Blocked(BlockCause::RateLimit),
        Effect::Blocked(BlockCause::Challenge),
        Effect::Blocked(BlockCause::Captcha),
        Effect::PageCheckFailed,
        Effect::PageCheckFailed,
    ] {
        let served = pool.drawn(
            &exempt_pool,
            "shop.test",
            SendsFrom::Browser,
            &settings,
            t0 + Duration::from_hours(5),
        );
        assert_eq!(served.id, first.id);
        assert_eq!(served.proxy_tier, ProxyTier::Datacenter);
        let outcome = pool.settle(
            &served,
            "shop.test",
            effect,
            &settings,
            t0 + Duration::from_hours(5),
        );
        assert_eq!(outcome, SettleOutcome::Unchanged);
        assert_eq!(pool.escalation_state("shop.test"), State::Base);
        assert_eq!(pool.drain_notices().closable, Vec::<SessionId>::new());
    }
    // A transport site-file reader on the same pool under max_size: 1 must not evict the exempt browser Session.
    let reader = pool.drawn(
        &exempt_pool,
        "shop.test",
        SendsFrom::Transport,
        &settings,
        t0,
    );
    assert_ne!(reader.id, first.id);
    assert_eq!(pool.drain_notices().closable, Vec::<SessionId>::new());
    pool.settle(&reader, "shop.test", Effect::Neutral, &settings, t0);
    let still_first = pool.drawn(
        &exempt_pool,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t0 + Duration::from_hours(10),
    );
    assert_eq!(still_first.id, first.id);

    // Non-exempt Label in the same crawl still rotates, retires, and escalates normally.
    let pub1 = pool.drawn(
        &rotating_pool,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    let outcome = pool.settle(
        &pub1,
        "shop.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t0,
    );
    assert!(matches!(outcome, SettleOutcome::Escalated { .. }));
    assert_eq!(pool.drain_notices().closable, vec![pub1.id.clone()]);
    let pub2 = pool.drawn(
        &rotating_pool,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_ne!(pub2.id, pub1.id);
    assert_eq!(pub2.proxy_tier, ProxyTier::Residential);

    // Even after the domain escalated for the non-exempt Label, the exempt pool keeps its 1 Session!
    let still_exempt = pool.drawn(
        &exempt_pool,
        "shop.test",
        SendsFrom::Browser,
        &settings,
        t0 + Duration::from_hours(12),
    );
    assert_eq!(still_exempt.id, first.id);
}

/// Settling `Effect::LoggedOut` retires a non-exempt Session with
/// `retired_because = "logged_out"` without escalating its domain's proxy tier
/// so the next draw opens a fresh replacement, while an exempt Session never
/// retires (ADR 0006, ADR 0056; #2393).
///
/// Covers: `story:6-255`
#[test]
fn logged_out_retires_non_exempt_session_and_opens_replacement_while_exempt_stays_open() {
    use std::collections::BTreeSet;

    use crate::escalation::LadderRung;

    let connection = run_file();
    let exempt_pool = PoolKey::Label("mine".to_owned());
    let ladder = Ladder::build(
        &[
            LadderRung {
                kind: ProxyKind::Datacenter,
                rotatable: true,
            },
            LadderRung {
                kind: ProxyKind::Residential,
                rotatable: true,
            },
        ],
        Some(ProxyKind::Datacenter),
        None,
    );
    let mut pool = SessionPool::open(&connection, Entropy::seeded(7))
        .unwrap()
        .with_ladder(ladder)
        .with_exempt_pools(BTreeSet::from([exempt_pool.clone()]));
    let settings = PoolSettings { max_size: 2, ..ONE };
    let t0 = start();

    let first = pool.drawn(
        &PoolKey::Run,
        "login.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(first.id.0, "session-1");
    let outcome = pool.settle(&first, "login.test", Effect::LoggedOut, &settings, t0);
    assert_eq!(outcome, SettleOutcome::Unchanged);
    assert_eq!(pool.escalation_state("login.test"), State::Base);
    assert_eq!(pool.drain_notices().closable, vec![first.id.clone()]);
    pool.changes().write(&connection).unwrap();
    let retired_because: Option<String> = connection
        .query_row(
            "SELECT retired_because FROM pool_sessions WHERE pool = '' AND position = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retired_because.as_deref(), Some("logged_out"));

    let replacement = pool.drawn(
        &PoolKey::Run,
        "login.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(replacement.id.0, "session-2");
    assert_eq!(replacement.proxy_tier, first.proxy_tier);

    // An exempt Session never retires on `Effect::LoggedOut`.
    let exempt_first = pool.drawn(
        &exempt_pool,
        "login.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    let exempt_outcome = pool.settle(
        &exempt_first,
        "login.test",
        Effect::LoggedOut,
        &settings,
        t0,
    );
    assert_eq!(exempt_outcome, SettleOutcome::Unchanged);
    assert_eq!(pool.drain_notices().closable, Vec::<SessionId>::new());
    let exempt_next = pool.drawn(
        &exempt_pool,
        "login.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(exempt_next.id, exempt_first.id);
}

/// A Saved-identity pool pinned via `with_pinned_proxy_tier_pools` never
/// climbs crawl-wide proxy-tier escalation on a same-pool 403 and never
/// absorbs another pool's proxy-tier escalation or `owed` rotation (B1).
///
/// Covers: `story:8-236`
#[test]
fn pinned_proxy_tier_pool_resists_same_pool_and_cross_label_escalation() {
    use std::collections::BTreeSet;

    use crate::escalation::LadderRung;

    let connection = run_file();
    let saved_pool = PoolKey::Label("account".to_owned());
    let ladder = Ladder::build(
        &[
            LadderRung {
                kind: ProxyKind::Datacenter,
                rotatable: true,
            },
            LadderRung {
                kind: ProxyKind::Isp,
                rotatable: true,
            },
        ],
        Some(ProxyKind::Datacenter),
        None,
    );
    let mut pool = SessionPool::open(&connection, Entropy::seeded(11))
        .unwrap()
        .with_ladder(ladder)
        .with_pinned_proxy_tier_pools(BTreeSet::from([saved_pool.clone()]));
    let settings = PoolSettings {
        max_size: 1,
        max_uses: 5,
        ..ONE
    };
    let t0 = start();

    // 1. Same-pool 403 on the pinned pool retires the Session (`blocked`)
    //    without climbing `access.test` from Datacenter to Isp.
    let saved_1 = pool.drawn(
        &saved_pool,
        "access.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(saved_1.proxy_tier, ProxyTier::Datacenter);
    let same_outcome = pool.settle(
        &saved_1,
        "access.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t0,
    );
    assert_eq!(same_outcome, SettleOutcome::Unchanged);
    assert_eq!(pool.escalation_state("access.test"), State::Base);
    let saved_2 = pool.drawn(
        &saved_pool,
        "access.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(saved_2.id.0, "account.session-2");
    assert_eq!(saved_2.proxy_tier, ProxyTier::Datacenter);
    assert_eq!(
        pool.settle(&saved_2, "access.test", Effect::Success, &settings, t0),
        SettleOutcome::Unchanged
    );

    // 2. Cross-Label 403 on `PoolKey::Run` climbs `access.test` to Isp and
    //    leaves `PoolKey::Run` owed a replacement, while `saved_pool` keeps
    //    reusing `saved_2` at Datacenter without eviction or escalation.
    let pub_1 = pool.drawn(
        &PoolKey::Run,
        "access.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(pub_1.proxy_tier, ProxyTier::Datacenter);
    let pub_outcome = pool.settle(
        &pub_1,
        "access.test",
        Effect::Blocked(BlockCause::IpBlock),
        &settings,
        t0,
    );
    assert!(matches!(pub_outcome, SettleOutcome::Escalated { .. }));
    assert_eq!(pool.escalation_state("access.test"), State::Escalated);

    let saved_again = pool.drawn(
        &saved_pool,
        "access.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(saved_again.id, saved_2.id);
    assert_eq!(saved_again.proxy_tier, ProxyTier::Datacenter);
    let pub_2 = pool.drawn(
        &PoolKey::Run,
        "access.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(pub_2.proxy_tier, ProxyTier::Isp);
}

/// Settling `Effect::SourceUnavailable` retires the broken Session with
/// `retired_because = "source_unavailable"` without escalating proxy tiers so
/// the next draw advances `source_ordinal` to the next source (B4).
///
/// Covers: `story:8-236`, `setting:session.pool.sources`
#[test]
fn source_unavailable_retires_broken_session_and_advances_source_ordinal() {
    let connection = run_file();
    let mut pool = SessionPool::open(&connection, Entropy::seeded(13)).unwrap();
    let settings = PoolSettings {
        max_size: 1,
        max_uses: 5,
        ..ONE
    };
    let t0 = start();

    let broken = pool.drawn(
        &PoolKey::Run,
        "scope.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(pool.source_ordinal(&broken.id), Some(0));
    let outcome = pool.settle(
        &broken,
        "scope.test",
        Effect::SourceUnavailable,
        &settings,
        t0,
    );
    assert_eq!(outcome, SettleOutcome::Unchanged);
    assert_eq!(pool.drain_notices().closable, vec![broken.id.clone()]);
    pool.changes().write(&connection).unwrap();
    let retired_because: Option<String> = connection
        .query_row(
            "SELECT retired_because FROM pool_sessions WHERE pool = '' AND position = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retired_because.as_deref(), Some("source_unavailable"));

    let next = pool.drawn(
        &PoolKey::Run,
        "scope.test",
        SendsFrom::Browser,
        &settings,
        t0,
    );
    assert_eq!(next.id.0, "session-2");
    assert_eq!(pool.source_ordinal(&next.id), Some(1));
}

mod on_demand;
