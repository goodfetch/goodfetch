//! Continuous admission when a domain has more work than the gate can hold.

use std::time::Duration;

use goodfetch_engine::admission::{Gate, Held, Placement, Refill, Waiting};
use goodfetch_engine::entropy::Entropy;
use goodfetch_protocol::foxhound::continuous::RevisitOrderKind::{FirstVisits, Revisits, Sources};
use goodfetch_protocol::foxhound::continuous::{RevisitOrder, RevisitOrderKind};
use proptest::prelude::*;
use proptest::sample::Index;
use rstest::rstest;
use tokio::time::Instant;

use super::{BOUND, DomainKeys, DomainQueues, LANE_FIRST_VISIT, LANE_REVISIT, LANE_SOURCE};

const KEY: &str = "news.test";

fn request(id: &str, lane: u8, order: i64) -> Waiting {
    Waiting {
        id: id.to_owned(),
        key: KEY.to_owned(),
        priority: 0,
        order,
        forefront: false,
        lane,
    }
}

#[test]
fn a_full_domain_keeps_a_source_and_the_first_visit_that_caps_revisits() {
    let order = RevisitOrder::new([Revisits, Sources, FirstVisits]).unwrap();
    let mut gate = DomainQueues::new(DomainKeys::default(), BOUND, Entropy::seeded(1))
        .with_revisit_turn(order, 0.0);
    for position in 1..=64 {
        let revisit = request(&format!("page-{position}"), LANE_REVISIT, position);
        assert_eq!(gate.enqueue(revisit), Placement::Queued);
    }

    let source = gate.enqueue(request("source", LANE_SOURCE, 65));
    let first = gate.enqueue(request("first", LANE_FIRST_VISIT, 66));

    assert_eq!(gate.waiting_under(KEY), 64);
    let now = Instant::now();
    assert_eq!(gate.admit(now).unwrap().id, "source");
    assert_eq!(gate.admit(now).unwrap().id, "first");
    assert_eq!(gate.admit(now).unwrap().id, "page-1");
    assert_eq!(source, Placement::Displaced("page-64".to_owned()));
    assert_eq!(first, Placement::Displaced("page-63".to_owned()));
}

/// One slot per occupied kind forces repeated refills while other kinds
/// still wait. The traces follow ADR 0139 over all nine eligible requests.
#[rstest]
#[case::sources_first_revisits([Sources, FirstVisits, Revisits], 0.5, "s1s2s3f1f2f3r1r2r3")]
#[case::sources_revisits_first([Sources, Revisits, FirstVisits], 0.5, "s1s2s3r1r2r3f1f2f3")]
#[case::first_sources_revisits([FirstVisits, Sources, Revisits], 0.5, "f1f2f3s1s2s3r1r2r3")]
#[case::first_revisits_sources([FirstVisits, Revisits, Sources], 0.5, "f1f2f3r1r2r3s1s2s3")]
#[case::revisits_first_sources([Revisits, FirstVisits, Sources], 0.5, "f1r1f2r2f3r3s1s2s3")]
#[case::revisits_sources_first([Revisits, Sources, FirstVisits], 0.5, "s1r1s2r2s3r3f1f2f3")]
#[case::revisits_capped([Revisits, Sources, FirstVisits], 0.0, "s1s2s3f1f2f3r1r2r3")]
#[case::revisits_uncapped([Revisits, Sources, FirstVisits], 1.0, "r1r2r3s1s2s3f1f2f3")]
fn a_domain_refills_each_kind_before_its_next_turn(
    #[case] order: [RevisitOrderKind; 3],
    #[case] share: f64,
    #[case] expected: &str,
) {
    let mut gate = DomainQueues::new(DomainKeys::default(), 3, Entropy::seeded(1))
        .with_revisit_turn(RevisitOrder::new(order).unwrap(), share);
    let mut pending = vec![
        request("f3", LANE_FIRST_VISIT, 3),
        request("r2", LANE_REVISIT, 2),
        request("s1", LANE_SOURCE, 1),
        request("r1", LANE_REVISIT, 1),
        request("f1", LANE_FIRST_VISIT, 1),
        request("s3", LANE_SOURCE, 3),
        request("s2", LANE_SOURCE, 2),
        request("r3", LANE_REVISIT, 3),
        request("f2", LANE_FIRST_VISIT, 2),
    ];
    let mut admitted = String::new();
    let mut refill = true;
    let now = Instant::now();
    while !pending.is_empty() {
        if refill {
            for waiting in &pending {
                gate.enqueue(waiting.clone());
                assert!(gate.waiting() <= 3);
            }
        }
        let next = gate.admit(now).expect("pending request");
        let index = pending
            .iter()
            .position(|entry| entry.id == next.id)
            .unwrap();
        pending.swap_remove(index);
        admitted.push_str(&next.id);
        refill = next.refill.needed();
    }

    assert_eq!(admitted, expected);
    assert_eq!(gate.waiting(), 0);
}

#[test]
fn withdrawing_a_truncated_lanes_last_request_allows_refill_without_losing_a_hold() {
    let mut gate = DomainQueues::new(DomainKeys::default(), 3, Entropy::seeded(1))
        .with_revisit_turn(RevisitOrder::DEFAULT, 0.5);
    let now = Instant::now();
    gate.enqueue(request("source", LANE_SOURCE, 1));
    gate.enqueue(request("page", LANE_FIRST_VISIT, 2));
    gate.enqueue(request("revisit", LANE_REVISIT, 3));
    let next = request("next-source", LANE_SOURCE, 4);
    assert_eq!(gate.enqueue(next.clone()), Placement::Declined);
    gate.hold(KEY, now + Duration::from_secs(1), Held::Delay);

    gate.withdraw(KEY, "source");
    let placement = gate.enqueue(next);

    assert_eq!(placement, Placement::Queued);
    assert_eq!(gate.waiting_under(KEY), 3);
    assert_eq!(gate.admit(now), None);
    gate.wake(KEY);
    assert_eq!(gate.admit(now).unwrap().id, "next-source");
}

#[rstest]
#[case::one_slot(1, "first", Refill::QueueEmpty)]
#[case::two_slots(2, "source", Refill::LaneDrained)]
fn a_small_domain_still_caps_revisits(
    #[case] bound: usize,
    #[case] expected: &str,
    #[case] expected_refill: Refill,
) {
    let order = RevisitOrder::new([Revisits, Sources, FirstVisits]).unwrap();
    let mut gate = DomainQueues::new(DomainKeys::default(), bound, Entropy::seeded(1))
        .with_revisit_turn(order, 0.0);
    gate.enqueue(request("revisit", LANE_REVISIT, 1));
    if bound == 2 {
        gate.enqueue(request("source", LANE_SOURCE, 2));
    }
    gate.enqueue(request("first", LANE_FIRST_VISIT, 3));

    let first = gate.admit(Instant::now()).unwrap();

    assert_eq!(first.id, expected);
    assert_eq!(first.refill, expected_refill);
}

#[test]
fn a_later_arrival_cannot_skip_a_source_outside_the_domain() {
    let mut gate = DomainQueues::new(DomainKeys::default(), 3, Entropy::seeded(1))
        .with_revisit_turn(RevisitOrder::DEFAULT, 0.5);
    let now = Instant::now();
    gate.enqueue(request("source-1", LANE_SOURCE, 1));
    gate.enqueue(request("source-2", LANE_SOURCE, 2));
    gate.enqueue(request("page", LANE_FIRST_VISIT, 3));
    let outside = request("source-3", LANE_SOURCE, 4);
    assert_eq!(gate.enqueue(outside.clone()), Placement::Declined);
    let first = gate.admit(now).unwrap();
    assert_eq!(first.id, "source-1");
    assert_eq!(first.refill, Refill::None);

    let later = gate.enqueue(request("source-4", LANE_SOURCE, 5));

    assert_eq!(later, Placement::Declined);
    let last = gate.admit(now).unwrap();
    assert_eq!(last.id, "source-2");
    assert_eq!(last.refill, Refill::LaneDrained);
    assert_eq!(gate.enqueue(outside), Placement::Queued);
    let refilled = gate.admit(now).unwrap();
    assert_eq!(refilled.id, "source-3");
    assert_eq!(refilled.refill, Refill::None);
    let final_page = gate.admit(now).unwrap();
    assert_eq!(final_page.id, "page");
    assert_eq!(final_page.refill, Refill::QueueEmpty);
}

#[test]
fn withdrawing_under_an_old_key_keeps_the_waiting_id_unique() {
    let mut gate = DomainQueues::new(DomainKeys::default(), BOUND, Entropy::seeded(1))
        .with_revisit_turn(RevisitOrder::DEFAULT, 0.5);
    gate.enqueue(request("source", LANE_SOURCE, 1));

    gate.withdraw("previous.test", "source");
    let duplicate = gate.enqueue(request("source", LANE_SOURCE, 2));

    assert_eq!(duplicate, Placement::Declined);
    assert_eq!(gate.waiting(), 1);
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// An unrestricted gate sees all eligible requests at once. The same
    /// offers, withdrawals and starts must give the same winners with a
    /// bounded gate, including new arrivals between refills.
    #[test]
    fn a_bounded_domain_matches_every_turn_with_all_requests_in_memory(
        bound in 2_usize..12,
        kinds in Just(RevisitOrder::DEFAULT.kinds()).prop_shuffle(),
        share in prop_oneof![Just(0.0), Just(1.0), 0.0..1.0],
        rounds in prop::collection::vec((
            prop::collection::vec((LANE_FIRST_VISIT..=LANE_REVISIT, -2_i64..=2, 0_i64..8, any::<bool>()), 1..=4),
            prop::option::of(any::<Index>()),
        ), 3..24),
    ) {
        let order = RevisitOrder::new(kinds).unwrap();
        let gate = |limit| DomainQueues::new(DomainKeys::default(), limit, Entropy::seeded(1))
            .with_revisit_turn(order, share);
        let mut bounded = gate(bound);
        let mut all = gate(usize::MAX);
        let mut pending = Vec::<Waiting>::new();
        let mut refill = false;
        let now = Instant::now();
        let mut rounds = rounds.into_iter().enumerate().peekable();
        while rounds.peek().is_some() || !pending.is_empty() {
            let (turn, (arrivals, withdrawn)) = rounds.next().unwrap_or_default();
            if !pending.is_empty() && let Some(index) = withdrawn {
                let gone = pending.swap_remove(index.index(pending.len()));
                all.withdraw(KEY, &gone.id);
                bounded.withdraw(KEY, &gone.id);
                refill = true;
            }
            if refill {
                for waiting in pending.iter().rev() {
                    bounded.enqueue(waiting.clone());
                }
            }
            for (slot, (lane, priority, position, forefront)) in arrivals.into_iter().enumerate() {
                let waiting = Waiting {
                    priority,
                    forefront,
                    ..request(&format!("{turn}-{slot}"), lane, position)
                };
                all.enqueue(waiting.clone());
                bounded.enqueue(waiting.clone());
                pending.push(waiting);
                prop_assert!(bounded.waiting() <= bound);
            }

            let next = bounded.admit(now).expect("a request waits");
            prop_assert_eq!(&next.id, &all.admit(now).unwrap().id);
            if bounded.waiting_under(KEY) == 0 {
                prop_assert_eq!(next.refill, Refill::QueueEmpty);
            } else {
                prop_assert_ne!(next.refill, Refill::QueueEmpty);
            }
            pending.retain(|waiting| waiting.id != next.id);
            refill = next.refill.needed();
        }
    }
}
