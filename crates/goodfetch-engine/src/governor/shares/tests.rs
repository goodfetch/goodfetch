//! Fair shares through their interface (spec #213's Seam 4): Runs take and
//! give back admissions of each kind under the governor's targets.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::governor::WorkKind::{BrowserPage, Http, ModelCall};
use goodfetch_protocol::governor::{GovernorLevel, PressureSource};

use super::Shares;
use crate::governor::controller::{Bounds, Controller, Limits, Reading};

#[test]
fn a_run_takes_admissions_up_to_its_kinds_target() {
    let shares = Shares::new([2, 1, 1]);
    let run = shares.join(100);

    let taken: Vec<bool> = (0..3)
        .map(|_| run.try_admit(Http).map(std::mem::forget).is_some())
        .collect();

    assert_eq!(taken, [true, true, false]);
}

#[test]
fn each_kind_is_admitted_on_its_own() {
    let shares = Shares::new([1, 1, 1]);
    let run = shares.join(100);
    let _http = run.try_admit(Http).unwrap();

    let others = (
        run.try_admit(Http).is_some(),
        run.try_admit(BrowserPage).is_some(),
        run.try_admit(ModelCall).is_some(),
    );

    assert_eq!(others, (false, true, true));
}

#[test]
fn an_admission_given_back_goes_to_the_run_that_waited_not_the_one_that_held_it() {
    let shares = Shares::new([2, 1, 1]);
    let (first, second) = (shares.join(100), shares.join(100));
    let held = [
        first.try_admit(Http).unwrap(),
        first.try_admit(Http).unwrap(),
    ];
    assert!(second.try_admit(Http).is_none());
    assert!(first.try_admit(Http).is_none());

    drop(held);
    let after = (
        second.try_admit(Http).is_some(),
        first.try_admit(Http).is_some(),
        second.try_admit(Http).is_some(),
    );

    // The two given back went, in turn, to the run that waited first, then
    // to the other one; the third is past the target.
    assert_eq!(after, (true, true, false));
}

#[test]
fn runs_that_keep_asking_take_turns() {
    let shares = Shares::new([1, 1, 1]);
    let runs = [shares.join(100), shares.join(100), shares.join(100)];
    let mut held = runs[0].try_admit(Http);
    let mut order = vec![0];

    for _ in 0..6 {
        for run in &runs {
            let _ = run.try_admit(Http).map(std::mem::forget);
        }
        drop(held.take());
        let next = runs
            .iter()
            .position(|run| {
                run.try_admit(Http)
                    .map(|permit| held = Some(permit))
                    .is_some()
            })
            .unwrap();
        order.push(next);
    }

    assert_eq!(order, [0, 1, 2, 0, 1, 2, 0]);
}

#[test]
fn a_runs_share_caps_what_it_holds_though_the_target_has_room() {
    let shares = Shares::new([4, 1, 1]);
    let (capped, other) = (shares.join(50), shares.join(100));

    let capped_took = (0..3)
        .filter_map(|_| capped.try_admit(Http).map(std::mem::forget))
        .count();
    let other_took = (0..3)
        .filter_map(|_| other.try_admit(Http).map(std::mem::forget))
        .count();

    assert_eq!((capped_took, other_took), (2, 2));
}

#[test]
fn a_run_always_holds_at_least_one_whatever_its_share() {
    let shares = Shares::new([3, 1, 1]);
    let run = shares.join(0);

    let took = (0..3)
        .filter_map(|_| run.try_admit(Http).map(std::mem::forget))
        .count();

    assert_eq!(took, 1);
}

#[test]
fn a_lowered_target_admits_nothing_until_enough_were_given_back() {
    let shares = Shares::new([3, 1, 1]);
    let run = shares.join(100);
    let mut held: Vec<_> = (0..3).map(|_| run.try_admit(Http).unwrap()).collect();
    shares.set_targets([1, 1, 1]);

    let mut admitted = Vec::new();
    for _ in 0..3 {
        drop(held.pop());
        admitted.push(
            run.try_admit(Http)
                .map(|permit| held.push(permit))
                .is_some(),
        );
    }

    assert_eq!(admitted, [false, false, true]);
}

#[test]
fn a_raised_target_admits_the_runs_that_waited() {
    let shares = Shares::new([1, 1, 1]);
    let (first, second) = (shares.join(100), shares.join(100));
    let _held = first.try_admit(Http).unwrap();
    assert!(second.try_admit(Http).is_none());

    shares.set_targets([2, 1, 1]);

    assert!(second.try_admit(Http).is_some());
}

#[test]
fn a_run_that_left_gives_back_what_it_held_and_what_waited_for_it() {
    let shares = Shares::new([1, 1, 1]);
    let (first, second, third) = (shares.join(100), shares.join(100), shares.join(100));
    let held = first.try_admit(Http).unwrap();
    assert!(second.try_admit(Http).is_none());
    assert!(third.try_admit(Http).is_none());
    drop(held);

    drop(second);

    assert!(third.try_admit(Http).is_some());
}

#[test]
fn in_use_counts_every_runs_admissions_of_each_kind() {
    let shares = Shares::new([4, 4, 4]);
    let (first, second) = (shares.join(100), shares.join(100));
    let _held = [
        first.try_admit(Http).unwrap(),
        second.try_admit(Http).unwrap(),
        second.try_admit(ModelCall).unwrap(),
    ];

    assert_eq!(shares.in_use(), [2, 0, 1]);
}

#[test]
fn admit_waits_for_the_runs_turn() {
    goodfetch_test_support::runtime().block_on(admit_waits());
}

async fn admit_waits() {
    let shares = Shares::new([1, 1, 1]);
    let (first, second) = (shares.join(100), shares.join(100));
    let held = first.try_admit(Http).unwrap();
    let admit = second.admit(Http);
    tokio::pin!(admit);

    let waited = tokio::select! {
        biased;
        _ = &mut admit => false,
        () = tokio::task::yield_now() => true,
    };
    drop(held);
    let admitted = admit.await;

    assert_eq!((waited, shares.in_use()), (true, [1, 0, 0]));
    drop(admitted);
}

#[test]
fn a_run_waits_from_a_refused_try_until_its_turn_comes() {
    let shares = Shares::new([1, 1, 1]);
    let (first, second) = (shares.join(100), shares.join(100));
    let held = first.try_admit(Http).unwrap();
    let before = second.waits(Http);
    assert!(second.try_admit(Http).is_none());
    let refused = second.waits(Http);

    drop(held);

    assert_eq!((before, refused, second.waits(Http)), (false, true, false));
}

#[test]
fn a_run_with_nothing_to_admit_passes_its_turn_to_the_runs_that_wait() {
    let shares = Shares::new([1, 1, 1]);
    let (first, second) = (shares.join(100), shares.join(100));
    let held = first.try_admit(Http).unwrap();
    assert!(first.try_admit(Http).is_none());
    // Given back while only the first waits, it is set aside for the first.
    drop(held);
    assert!(second.try_admit(Http).is_none());

    first.pass(Http);

    assert_eq!(
        (first.waits(Http), second.try_admit(Http).is_some()),
        (false, true)
    );
}

#[test]
fn a_run_holding_every_place_in_spare_pages_owes_one_to_a_run_that_waits() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let mut held_a: Vec<_> = (0..4)
        .map(|_| {
            let permit = a.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();

    assert!(b.try_admit(BrowserPage).is_none());
    let owes_at_four_and_zero = a.owes();

    drop(held_a.pop());
    let first_b = b.try_admit(BrowserPage);
    assert!(first_b.is_some());

    assert!(b.try_admit(BrowserPage).is_none());
    let owes_at_three_and_one = a.owes();

    drop(held_a.pop());
    let second_b = b.try_admit(BrowserPage);
    assert!(second_b.is_some());

    assert!(b.try_admit(BrowserPage).is_none());
    assert_eq!(
        (
            owes_at_four_and_zero,
            owes_at_three_and_one,
            a.owes(),
            b.waits(BrowserPage),
        ),
        (1, 1, 0, true)
    );
    drop((held_a, first_b, second_b));
}

#[test]
fn a_run_holding_fewer_places_than_a_waiting_run_owes_none() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let held_a = a.try_admit(BrowserPage).unwrap();
    held_a.set_spare(true);
    let _held_b: Vec<_> = (0..3).map(|_| b.try_admit(BrowserPage).unwrap()).collect();

    assert!(b.try_admit(BrowserPage).is_none());

    assert_eq!((b.waits(BrowserPage), a.owes()), (true, 0));
    drop(held_a);
}

#[test]
fn a_run_holding_no_spare_pages_still_owes_one_until_it_drops_a_place() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let mut held_a: Vec<_> = (0..4).map(|_| a.try_admit(BrowserPage).unwrap()).collect();

    assert!(b.try_admit(BrowserPage).is_none());
    let after_first_try = a.owes();
    assert!(b.try_admit(BrowserPage).is_none());
    let after_second_try = a.owes();

    drop(held_a.pop());
    let admitted_b = b.try_admit(BrowserPage);

    assert_eq!(
        (
            after_first_try,
            after_second_try,
            admitted_b.is_some(),
            a.owes(),
        ),
        (1, 1, true, 0)
    );
    drop((held_a, admitted_b));
}

#[test]
fn a_run_that_waits_while_holding_a_spare_page_is_owed_nothing_by_another_run() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let _held_a: Vec<_> = (0..3)
        .map(|_| {
            let permit = a.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    let held_b = Arc::new(b.try_admit(BrowserPage).unwrap());
    let held_b_clone = Arc::clone(&held_b);
    held_b.set_spare(true);

    assert!(b.try_admit(BrowserPage).is_none());
    let while_b_has_spare = a.owes();

    held_b_clone.set_spare(false);
    let after_b_uses_its_spare = a.owes();

    assert_eq!(
        (
            b.waits(BrowserPage),
            while_b_has_spare,
            after_b_uses_its_spare,
        ),
        (true, 0, 1)
    );
    drop((held_b, held_b_clone));
}

#[test]
fn a_run_at_its_share_that_waits_is_owed_nothing_by_another_run() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(25));
    let _held_a: Vec<_> = (0..3)
        .map(|_| {
            let permit = a.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    let _held_b = b.try_admit(BrowserPage).unwrap();

    assert!(b.try_admit(BrowserPage).is_none());

    assert_eq!((b.waits(BrowserPage), a.owes()), (true, 0));
}

#[test]
fn http_and_model_call_hold_nothing_spare_and_owe_nothing() {
    let shares = Shares::new([1, 1, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let http = a.try_admit(Http).unwrap();
    let model = a.try_admit(ModelCall).unwrap();
    http.set_spare(true);
    model.set_spare(true);

    assert!(b.try_admit(Http).is_none());
    assert!(b.try_admit(ModelCall).is_none());
    let owes_for_other_kinds = a.owes();

    drop((http, model));
    let b_http = b.try_admit(Http).unwrap();
    let b_model = b.try_admit(ModelCall).unwrap();
    b_http.set_spare(true);
    b_model.set_spare(true);
    let _a_page = a.try_admit(BrowserPage).unwrap();
    assert!(b.try_admit(BrowserPage).is_none());

    assert_eq!((owes_for_other_kinds, a.owes()), (0, 1));
}

#[test]
fn a_run_never_owes_more_places_than_its_margin_allows_when_several_runs_wait() {
    let single_owes = {
        let shares = Shares::new([1, 1, 1]);
        let (holder, first, second) = (shares.join(100), shares.join(100), shares.join(100));
        let _held = holder.try_admit(BrowserPage).unwrap();
        assert!(first.try_admit(BrowserPage).is_none());
        assert!(second.try_admit(BrowserPage).is_none());
        holder.owes()
    };

    let margin_owes = {
        let shares = Shares::new([1, 5, 1]);
        let (holder, first, second) = (shares.join(100), shares.join(100), shares.join(100));
        let _held: Vec<_> = (0..3)
            .map(|_| holder.try_admit(BrowserPage).unwrap())
            .collect();
        let _first_held = first.try_admit(BrowserPage).unwrap();
        let _second_held = second.try_admit(BrowserPage).unwrap();
        assert!(first.try_admit(BrowserPage).is_none());
        assert!(second.try_admit(BrowserPage).is_none());
        holder.owes()
    };

    let split_owes = {
        let shares = Shares::new([1, 2, 1]);
        let (first_holder, second_holder, first_waiter, second_waiter) = (
            shares.join(100),
            shares.join(100),
            shares.join(100),
            shares.join(100),
        );
        let _first = first_holder.try_admit(BrowserPage).unwrap();
        let _second = second_holder.try_admit(BrowserPage).unwrap();
        assert!(first_waiter.try_admit(BrowserPage).is_none());
        assert!(second_waiter.try_admit(BrowserPage).is_none());
        (first_holder.owes(), second_holder.owes())
    };

    assert_eq!((single_owes, margin_owes, split_owes), (1, 1, (1, 1)));
}

#[test]
fn of_two_runs_holding_one_each_one_owes_the_waiting_run_by_turn() {
    let first_by_turn = {
        let shares = Shares::new([1, 2, 1]);
        let (first, second, waiting) = (shares.join(100), shares.join(100), shares.join(100));
        let _first_held = first.try_admit(BrowserPage).unwrap();
        let _second_held = second.try_admit(BrowserPage).unwrap();
        assert!(waiting.try_admit(BrowserPage).is_none());
        (first.owes(), second.owes())
    };

    let second_by_turn = {
        let shares = Shares::new([1, 2, 1]);
        let (first, second, waiting) = (shares.join(100), shares.join(100), shares.join(100));
        let _second_held = second.try_admit(BrowserPage).unwrap();
        let _first_held = first.try_admit(BrowserPage).unwrap();
        assert!(waiting.try_admit(BrowserPage).is_none());
        (first.owes(), second.owes())
    };

    assert_eq!((first_by_turn, second_by_turn), ((1, 0), (0, 1)));
}

#[test]
fn a_run_with_a_spare_page_owes_before_one_holding_more_without_any() {
    let shares = Shares::new([1, 8, 1]);
    let (x, y, z) = (shares.join(100), shares.join(100), shares.join(100));
    let _held_x: Vec<_> = (0..5).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
    let mut held_y: Vec<_> = (0..3)
        .map(|_| {
            let permit = y.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();

    assert!(z.try_admit(BrowserPage).is_none());
    let before_drop = (x.owes(), y.owes());

    drop(held_y.pop());
    let held_z = z.try_admit(BrowserPage).unwrap();
    assert!(z.try_admit(BrowserPage).is_none());
    let after_z_holds_one = (x.owes(), y.owes());

    assert_eq!((before_drop, after_z_holds_one), ((0, 1), (1, 0)));
    drop((held_y, held_z));
}

#[test]
fn of_runs_holding_the_same_spare_state_the_one_holding_the_most_owes() {
    let with_spare = {
        let shares = Shares::new([1, 6, 1]);
        let (first, second, waiting) = (shares.join(100), shares.join(100), shares.join(100));
        let _held_first: Vec<_> = (0..2)
            .map(|_| {
                let permit = first.try_admit(BrowserPage).unwrap();
                permit.set_spare(true);
                permit
            })
            .collect();
        let _held_second: Vec<_> = (0..4)
            .map(|_| {
                let permit = second.try_admit(BrowserPage).unwrap();
                permit.set_spare(true);
                permit
            })
            .collect();
        assert!(waiting.try_admit(BrowserPage).is_none());
        (first.owes(), second.owes())
    };

    let without_spare = {
        let shares = Shares::new([1, 6, 1]);
        let (first, second, waiting) = (shares.join(100), shares.join(100), shares.join(100));
        let _held_first: Vec<_> = (0..2)
            .map(|_| first.try_admit(BrowserPage).unwrap())
            .collect();
        let _held_second: Vec<_> = (0..4)
            .map(|_| second.try_admit(BrowserPage).unwrap())
            .collect();
        assert!(waiting.try_admit(BrowserPage).is_none());
        (first.owes(), second.owes())
    };

    assert_eq!((with_spare, without_spare), ((0, 1), (0, 1)));
}

#[test]
fn when_several_runs_wait_the_one_whose_turn_it_is_is_served_first() {
    let y_first = {
        let shares = Shares::new([1, 4, 1]);
        let (x, y, z) = (shares.join(100), shares.join(100), shares.join(100));
        let _held_y = y.try_admit(BrowserPage).unwrap();
        let _held_x: Vec<_> = (0..3).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
        assert!(y.try_admit(BrowserPage).is_none());
        assert!(z.try_admit(BrowserPage).is_none());
        (x.owes(), y.owes())
    };

    let z_first = {
        let shares = Shares::new([1, 4, 1]);
        let (x, y, z) = (shares.join(100), shares.join(100), shares.join(100));
        let _held_x: Vec<_> = (0..3).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
        let _held_y = y.try_admit(BrowserPage).unwrap();
        assert!(y.try_admit(BrowserPage).is_none());
        assert!(z.try_admit(BrowserPage).is_none());
        (x.owes(), y.owes())
    };

    assert_eq!((y_first, z_first), ((2, 0), (1, 0)));
}

#[test]
fn a_run_holding_one_spare_page_has_spare_priority_for_only_one_waiter() {
    let shares = Shares::new([1, 8, 1]);
    let (a, b, c, d) = (
        shares.join(100),
        shares.join(100),
        shares.join(100),
        shares.join(100),
    );
    let held_a: Vec<_> = (0..3).map(|_| a.try_admit(BrowserPage).unwrap()).collect();
    held_a[0].set_spare(true);
    let _held_b: Vec<_> = (0..5).map(|_| b.try_admit(BrowserPage).unwrap()).collect();
    assert!(c.try_admit(BrowserPage).is_none());
    assert!(d.try_admit(BrowserPage).is_none());

    assert_eq!((a.owes(), b.owes()), (1, 1));
    drop(held_a);
}

#[test]
fn an_owed_place_goes_to_the_run_it_was_owed_to_not_the_next_run_in_turn() {
    let shares = Shares::new([1, 6, 1]);
    let (y, x, z) = (shares.join(100), shares.join(100), shares.join(100));
    let _held_x: Vec<_> = (0..3).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
    let mut held_y: Vec<_> = (0..3)
        .map(|_| {
            let permit = y.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    assert!(x.try_admit(BrowserPage).is_none());
    assert!(z.try_admit(BrowserPage).is_none());
    let owed_before = (y.owes(), x.owes());

    drop(held_y.pop());
    let x_try = x.try_admit(BrowserPage);
    let z_try = z.try_admit(BrowserPage);

    assert_eq!(
        (
            owed_before,
            x_try.is_some(),
            z_try.is_some(),
            y.owes(),
            x.owes(),
        ),
        ((1, 0), false, true, 0, 0)
    );
    drop((held_y, x_try, z_try));
}

#[test]
fn a_single_owed_place_given_back_goes_to_the_waiting_run_and_reverses_what_is_owed() {
    let shares = Shares::new([1, 1, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let held_a = a.try_admit(BrowserPage).unwrap();
    held_a.set_spare(true);
    assert!(b.try_admit(BrowserPage).is_none());
    let a_owed_before = a.owes();

    drop(held_a);
    let a_try = a.try_admit(BrowserPage);
    let b_try = b.try_admit(BrowserPage);

    assert_eq!(
        (
            a_owed_before,
            a_try.is_some(),
            b_try.is_some(),
            a.waits(BrowserPage),
            a.owes(),
            b.owes(),
        ),
        (1, false, true, true, 0, 1)
    );
    drop((a_try, b_try));
}

#[test]
fn an_admission_given_back_by_a_run_that_owes_nothing_goes_to_waiting_runs_in_turn() {
    let shares = Shares::new([1, 6, 1]);
    let (y, x, z) = (shares.join(100), shares.join(100), shares.join(100));
    let mut held_x: Vec<_> = (0..3).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
    let _held_y: Vec<_> = (0..3)
        .map(|_| {
            let permit = y.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    assert!(x.try_admit(BrowserPage).is_none());
    assert!(z.try_admit(BrowserPage).is_none());
    assert_eq!((y.owes(), x.owes()), (1, 0));

    drop(held_x.pop());
    let x_try = x.try_admit(BrowserPage);
    let z_try = z.try_admit(BrowserPage);

    assert_eq!(
        (x_try.is_some(), z_try.is_some(), y.owes(), x.owes()),
        (true, false, 1, 0)
    );
    drop((held_x, x_try, z_try));
}

#[test]
fn an_owed_place_given_back_above_a_lowered_target_is_not_reserved_until_room_opens() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let mut held_a: Vec<_> = (0..4)
        .map(|_| {
            let permit = a.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    assert!(b.try_admit(BrowserPage).is_none());
    shares.set_targets([1, 2, 1]);

    drop(held_a.pop());
    let at_three = b.try_admit(BrowserPage).is_some();
    drop(held_a.pop());
    let at_two = b.try_admit(BrowserPage).is_some();
    drop(held_a.pop());
    let at_one = b.try_admit(BrowserPage);

    assert_eq!(
        (at_three, at_two, at_one.is_some(), a.owes()),
        (false, false, true, 0)
    );
    drop((held_a, at_one));
}

#[test]
fn a_run_that_owes_several_runs_gives_each_owed_place_in_turn_order() {
    let shares = Shares::new([1, 4, 1]);
    let (holder, first, second) = (shares.join(100), shares.join(100), shares.join(100));
    let mut held: Vec<_> = (0..4)
        .map(|_| {
            let permit = holder.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();
    assert!(first.try_admit(BrowserPage).is_none());
    assert!(second.try_admit(BrowserPage).is_none());
    let owed_before = holder.owes();

    drop(held.pop());
    let second_try = second.try_admit(BrowserPage);
    let first_try = first.try_admit(BrowserPage);

    assert_eq!(
        (
            owed_before,
            second_try.is_some(),
            first_try.is_some(),
            holder.owes(),
        ),
        (2, false, true, 1)
    );
    drop((held, first_try, second_try));
}

#[test]
fn a_run_leaving_while_it_owes_leaves_nothing_owed_and_frees_its_places() {
    let shares = Shares::new([1, 1, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let held_a = a.try_admit(BrowserPage).unwrap();
    held_a.set_spare(true);
    assert!(b.try_admit(BrowserPage).is_none());
    assert_eq!(a.owes(), 1);

    drop(a);
    let b_owes_after_leave = b.owes();
    drop(held_a);
    let b_try = b.try_admit(BrowserPage);

    assert_eq!(
        (b_owes_after_leave, b_try.is_some(), b.owes()),
        (0, true, 0)
    );
    drop(b_try);
}

#[test]
fn a_run_leaving_while_a_place_is_owed_to_it_clears_what_was_owed_and_hands_on_what_was_set_aside()
{
    let cleared_before_drop = {
        let shares = Shares::new([1, 1, 1]);
        let (a, b) = (shares.join(100), shares.join(100));
        let held_a = a.try_admit(BrowserPage).unwrap();
        held_a.set_spare(true);
        assert!(b.try_admit(BrowserPage).is_none());
        let before = a.owes();

        drop(b);

        let after = a.owes();
        drop(held_a);
        (before, after)
    };

    let handed_on_after_set_aside = {
        let shares = Shares::new([1, 1, 1]);
        let (a, b, c) = (shares.join(100), shares.join(100), shares.join(100));
        let held_a = a.try_admit(BrowserPage).unwrap();
        held_a.set_spare(true);
        assert!(b.try_admit(BrowserPage).is_none());
        assert!(c.try_admit(BrowserPage).is_none());
        assert_eq!(a.owes(), 1);

        drop(held_a);
        drop(b);
        let c_try = c.try_admit(BrowserPage);

        let result = (c_try.is_some(), a.owes(), c.owes());
        drop(c_try);
        result
    };

    assert_eq!(
        (cleared_before_drop, handed_on_after_set_aside),
        ((1, 0), (true, 0, 0))
    );
}

#[test]
fn a_lowered_target_is_owed_back_until_the_run_drops_the_difference() {
    let shares = Shares::new([1, 4, 1]);
    let run = shares.join(100);
    let mut held: Vec<_> = (0..4)
        .map(|_| run.try_admit(BrowserPage).unwrap())
        .collect();

    shares.set_targets([1, 2, 1]);
    let after_lower = run.owes();

    drop(held.pop());
    let after_one_drop = run.owes();

    drop(held.pop());
    let after_two_drops = run.owes();

    assert_eq!((after_lower, after_one_drop, after_two_drops), (2, 1, 0));
    drop(held);
}

#[test]
fn a_target_halved_by_cpu_pressure_is_owed_back_until_the_difference_drops() {
    let shares = Shares::new([4, 4, 4]);
    let run = shares.join(100);
    let mut held: Vec<_> = (0..4)
        .map(|_| run.try_admit(BrowserPage).unwrap())
        .collect();
    let _http: Vec<_> = (0..4).map(|_| run.try_admit(Http).unwrap()).collect();
    let _model: Vec<_> = (0..4).map(|_| run.try_admit(ModelCall).unwrap()).collect();

    let limits = Limits {
        bounds: [
            Bounds {
                floor: 1,
                ceiling: 4,
            },
            Bounds {
                floor: 1,
                ceiling: 4,
            },
            Bounds {
                floor: 1,
                ceiling: 4,
            },
        ],
        pressure: 85,
        critical: 95,
        last_resort_after: Duration::from_secs(60),
    };
    let reading = Reading {
        at: Duration::from_secs(1),
        allowance: 1 << 30,
        used: 0,
        host: GovernorLevel::Normal,
        cpu_busy: 90,
        tokio_busy: 0,
        in_use: shares.in_use(),
    };
    let decision = Controller::new().step(&limits, &reading);
    assert_eq!(
        (decision.level, decision.source, decision.admits),
        (
            GovernorLevel::Pressure,
            Some(PressureSource::Cpu),
            [2, 2, 2]
        )
    );

    shares.set_targets(decision.admits);
    let after_lower = run.owes();

    drop(held.pop());
    drop(held.pop());

    assert_eq!((after_lower, run.owes()), (2, 0));
    drop(held);
}

#[test]
fn a_lowered_target_is_owed_by_spare_first_then_most_held_and_turn() {
    let spare_then_most = {
        let shares = Shares::new([1, 8, 1]);
        let (x, y) = (shares.join(100), shares.join(100));
        let _held_x: Vec<_> = (0..5).map(|_| x.try_admit(BrowserPage).unwrap()).collect();
        let held_y: Vec<_> = (0..3).map(|_| y.try_admit(BrowserPage).unwrap()).collect();
        held_y[0].set_spare(true);
        held_y[1].set_spare(true);

        shares.set_targets([1, 5, 1]);
        let result = (x.owes(), y.owes());
        drop(held_y);
        result
    };

    let tie_broken_by_turn = {
        let shares = Shares::new([1, 4, 1]);
        let (first, second) = (shares.join(100), shares.join(100));
        let _first_held: Vec<_> = (0..2)
            .map(|_| first.try_admit(BrowserPage).unwrap())
            .collect();
        let _second_held: Vec<_> = (0..2)
            .map(|_| second.try_admit(BrowserPage).unwrap())
            .collect();

        // Last admitted was `second`, so turn starts at `first`.
        shares.set_targets([1, 3, 1]);
        (first.owes(), second.owes())
    };

    let other_kinds_owe_nothing = {
        let shares = Shares::new([4, 4, 4]);
        let run = shares.join(100);
        let _http: Vec<_> = (0..4).map(|_| run.try_admit(Http).unwrap()).collect();
        let _model: Vec<_> = (0..4).map(|_| run.try_admit(ModelCall).unwrap()).collect();

        shares.set_targets([1, 4, 1]);
        run.owes()
    };

    assert_eq!(
        (spare_then_most, tie_broken_by_turn, other_kinds_owe_nothing),
        ((1, 2), (1, 0), 0)
    );
}

#[test]
fn owes_more_wakes_when_a_run_owes_more_from_a_waiter_or_a_lowered_target() {
    goodfetch_test_support::runtime().block_on(owes_more_wakes());
}

async fn owes_more_wakes() {
    let shares = Shares::new([1, 4, 1]);
    let (a, b) = (shares.join(100), shares.join(100));
    let mut held_a: Vec<_> = (0..4)
        .map(|_| {
            let permit = a.try_admit(BrowserPage).unwrap();
            permit.set_spare(true);
            permit
        })
        .collect();

    // Pending while nothing is owed.
    let wake = a.owes_more();
    tokio::pin!(wake);
    let stayed_pending_at_zero = tokio::select! {
        biased;
        () = &mut wake => false,
        () = tokio::task::yield_now() => true,
    };

    // Wakes when a waiting Run makes `a` owe 0 -> 1.
    assert!(b.try_admit(BrowserPage).is_none());
    wake.await;
    let after_waiter = a.owes();

    // Does not wake when a repeated try leaves what `a` owes unchanged.
    let wake_again = a.owes_more();
    tokio::pin!(wake_again);
    assert!(b.try_admit(BrowserPage).is_none());
    let stayed_pending_when_unchanged = tokio::select! {
        biased;
        () = &mut wake_again => false,
        () = tokio::task::yield_now() => true,
    };

    // Wakes when a lowered target raises what `a` owes from 1 -> 3.
    shares.set_targets([1, 2, 1]);
    wake_again.await;
    let after_lower = a.owes();

    // Dropping a permit lowers what `a` owes (3 -> 2) and does not wake it.
    drop(held_a.pop());
    let wake_after_drop = a.owes_more();
    tokio::pin!(wake_after_drop);
    let stayed_pending_after_drop = tokio::select! {
        biased;
        () = &mut wake_after_drop => false,
        () = tokio::task::yield_now() => true,
    };

    assert_eq!(
        (
            stayed_pending_at_zero,
            after_waiter,
            stayed_pending_when_unchanged,
            after_lower,
            stayed_pending_after_drop,
            a.owes(),
        ),
        (true, 1, true, 3, true, 2)
    );
    drop(held_a);
}

#[test]
fn owes_more_is_cancel_safe() {
    fn assert_send<T: Send>(_: &T) {}

    goodfetch_test_support::runtime().block_on(async {
        let shares = Shares::new([1, 4, 1]);
        let run = shares.join(100);
        let _held: Vec<_> = (0..4)
            .map(|_| run.try_admit(BrowserPage).unwrap())
            .collect();

        let pending_before_cancel = {
            let wake = run.owes_more();
            assert_send(&wake);
            tokio::pin!(wake);
            let waited = tokio::select! {
                biased;
                () = &mut wake => false,
                () = tokio::task::yield_now() => true,
            };
            // Lower the target while `wake` is registered, then drop `wake`
            // without polling it again.
            shares.set_targets([1, 2, 1]);
            waited
        };

        let woke_after_drop = tokio::select! {
            biased;
            () = run.owes_more() => true,
            () = tokio::task::yield_now() => false,
        };

        assert_eq!(
            (pending_before_cancel, woke_after_drop, run.owes()),
            (true, true, 2)
        );
    });
}

#[test]
fn admit_existing_adopts_popup_without_deadlocking_at_browser_page_floor_of_one() {
    let shares = Shares::new([1, 1, 1]);
    let run = shares.join(100);

    // Opener page holds the single admitted BrowserPage permit under pressure (floor = 1).
    let opener = run
        .try_admit(BrowserPage)
        .expect("opener takes the 1 available BrowserPage permit");
    assert_eq!(run.usage(BrowserPage), (1, 1));
    assert!(
        run.try_admit(BrowserPage).is_none(),
        "ordinary new_page must block when limit is 1"
    );

    // Adopting an already-open popup must succeed immediately without blocking,
    // while still accounting for the extra page so subsequent new_page calls wait.
    let popup = run.admit_existing(BrowserPage);
    assert_eq!(run.usage(BrowserPage), (2, 1));
    assert!(
        run.try_admit(BrowserPage).is_none(),
        "subsequent new_page must still obey governor pressure"
    );

    drop(popup);
    assert_eq!(run.usage(BrowserPage), (1, 1));
    assert!(run.try_admit(BrowserPage).is_none());

    drop(opener);
    assert_eq!(run.usage(BrowserPage), (0, 1));
    assert!(run.try_admit(BrowserPage).is_some());
}

#[test]
fn blocking_admissions_stops_new_work_for_that_run_without_starving_other_runs() {
    let shares = Shares::new([2, 2, 2]);
    let held_run = shares.join(100);
    let other_run = shares.join(100);

    let _existing = held_run.try_admit(BrowserPage).unwrap();
    held_run.set_admissions_blocked(true);

    // Held run admits nothing new of any kind while blocked.
    assert!(held_run.try_admit(Http).is_none());
    assert!(held_run.try_admit(BrowserPage).is_none());
    assert!(held_run.try_admit(ModelCall).is_none());

    // Other runs still receive admissions normally.
    let _other_http = other_run.try_admit(Http).unwrap();
    let _other_page = other_run.try_admit(BrowserPage).unwrap();

    // Unblocking restores admissions for the run.
    held_run.set_admissions_blocked(false);
    let _resumed_http = held_run.try_admit(Http).unwrap();
}
