#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::num::NonZeroU64;
use std::time::Duration;

use goodfetch_protocol::catalog::LabelValues;
use goodfetch_protocol::governor::{
    BROWSER_RECYCLE_AT_ONCE, BROWSER_RECYCLE_PAGES, BROWSER_WARM_UP_PAGES,
};
use goodfetch_protocol::ops::{BROWSER_RECYCLED, RECYCLE_REASON_LABEL};
use proptest::prelude::*;
use rstest::rstest;
use serde_json::json;

use super::{
    Limits, Opens, Placement, Recycle, Seats, Stage, Use, leaves, place, recycle, recycle_pages,
};
use crate::cdp::launch::Window;

const MIB: u64 = 1024 * 1024;

/// A page that a move could not race.
const ENGINE_PAGE: Opens = Opens::EnginePage { races: false };

/// A page that opens while a move could race a program's navigation.
const RACING_ENGINE_PAGE: Opens = Opens::EnginePage { races: true };

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("test count is at least 1")
}

#[rstest]
#[case::a_serving_browser_keeps_a_program_page(Opens::ProgramPage, Stage::Serving, false)]
#[case::a_serving_browser_keeps_an_engine_page(ENGINE_PAGE, Stage::Serving, false)]
#[case::a_recycled_browser_opens_no_program_page(Opens::ProgramPage, Stage::Retiring, true)]
#[case::a_recycled_browser_opens_no_engine_page(ENGINE_PAGE, Stage::Retiring, true)]
#[case::a_recycled_browser_opens_one_a_move_would_race(RACING_ENGINE_PAGE, Stage::Retiring, false)]
#[case::a_closing_browser_opens_no_program_page(Opens::ProgramPage, Stage::Closing, true)]
#[case::a_closing_browser_opens_no_engine_page(ENGINE_PAGE, Stage::Closing, true)]
#[case::a_closing_browser_opens_none_a_move_would_race(RACING_ENGINE_PAGE, Stage::Closing, true)]
fn a_session_leaves_a_browser_that_opens_it_no_page(
    #[case] opens: Opens,
    #[case] stage: Stage,
    #[case] left: bool,
) {
    assert_eq!(leaves(opens, stage), left);
}

/// ADR 0143's defaults: 8 contexts per process, no pages limit, 5 idle
/// minutes, no absolute cap, 32 warm-up requests, 200 % growth, 1 draining
/// browser at once.
fn defaults() -> Limits {
    Limits::of(None)
}

/// Covers: setting:governor.browser.warm_up_pages, setting:governor.browser.memory_growth, setting:governor.browser.recycle_at_once
#[test]
fn default_settings_give_no_pages_limit_and_match_adr_0143() {
    let limits = Limits::of(None);
    assert_eq!(
        limits,
        Limits {
            contexts_per_process: 8,
            pages: None,
            idle: Duration::from_secs(300),
            memory_cap: None,
            warm_up_pages: nz(32),
            memory_growth: Some(200),
            recycle_at_once: Some(nz(1)),
        }
    );

    let mut browser = Use::default();
    for _ in 0..500 {
        browser.record_request(1);
    }
    assert_eq!(recycle(&browser, false, 0, &limits), None);
}

/// Zero is refused at the setting boundary for settings whose value must be at least 1.
///
/// Covers: setting:governor.browser.warm_up_pages, setting:governor.browser.recycle_at_once, setting:governor.browser.recycle_pages
#[test]
fn zero_is_refused_for_count_from_one_recycle_settings() {
    for setting in [
        &BROWSER_WARM_UP_PAGES,
        &BROWSER_RECYCLE_AT_ONCE,
        &BROWSER_RECYCLE_PAGES,
    ] {
        assert!(
            setting.kind.check(&json!(0)).is_err(),
            "{} must refuse 0",
            setting.name
        );
        assert_eq!(
            setting.kind.check(&json!(1)),
            Ok(()),
            "{} must accept 1",
            setting.name
        );
    }
}

/// Covers: setting:governor.browser.warm_up_pages, setting:governor.browser.memory_growth
#[test]
fn a_browser_filling_to_its_share_is_not_recycled() {
    let limits = defaults();
    let mut browser = Use::default();

    // Eight concurrent contexts open one by one while memory climbs 5x.
    for open in 1..=8 {
        browser.record_request(open);
        browser.record_footprint(u64::try_from(open).unwrap() * 100 * MIB, &limits);
        assert_eq!(recycle(&browser, false, 0, &limits), None);
    }
    assert_eq!(browser.warm_up(), Some(800 * MIB));

    // Warm-up finishes after 32 more requests at the same share without recycling.
    for _ in 0..32 {
        browser.record_request(8);
        browser.record_footprint(800 * MIB, &limits);
        assert_eq!(recycle(&browser, false, 0, &limits), None);
    }
}

/// Covers: setting:governor.browser.warm_up_pages, setting:governor.browser.memory_growth
#[test]
fn a_new_high_of_open_pages_extends_the_warm_up() {
    let limits = defaults();
    let mut browser = Use::default();

    browser.record_request(2);
    browser.record_footprint(200 * MIB, &limits);
    for _ in 0..20 {
        browser.record_request(2);
    }
    assert_eq!(browser.since_high_water, 20);

    // Reaching a new high of open pages resets the warm-up window.
    browser.record_request(3);
    assert_eq!(browser.high_water, 3);
    assert_eq!(browser.since_high_water, 0);

    // 31 requests later it is still warming up, so > 200 % of the old 200 MiB
    // raises the warm-up size instead of recycling.
    for _ in 0..31 {
        browser.record_request(3);
    }
    browser.record_footprint(500 * MIB, &limits);
    assert_eq!(browser.warm_up(), Some(500 * MIB));
    assert_eq!(recycle(&browser, false, 0, &limits), None);

    // One more request ends warm-up; growth past 200 % of 500 MiB recycles.
    browser.record_request(3);
    browser.record_footprint(1000 * MIB + 1, &limits);
    assert_eq!(
        recycle(&browser, false, 0, &limits),
        Some(Recycle::MemoryGrowth)
    );

    // A later new high re-opens the warm-up window.
    browser.record_request(4);
    browser.record_footprint(1200 * MIB, &limits);
    assert_eq!(browser.warm_up(), Some(1200 * MIB));
    assert_eq!(recycle(&browser, false, 0, &limits), None);
}

/// Covers: setting:governor.browser.memory_growth
#[test]
fn growth_past_memory_growth_recycles_with_memory_growth() {
    let limits = defaults();
    let mut browser = Use::default();

    browser.record_request(1);
    browser.record_footprint(200 * MIB, &limits);
    for _ in 0..32 {
        browser.record_request(1);
    }

    // At exactly 200 % of warm-up: not recycled.
    browser.record_footprint(400 * MIB, &limits);
    assert_eq!(recycle(&browser, false, 0, &limits), None);

    // One byte past 200 %: recycled for MemoryGrowth.
    browser.record_footprint(400 * MIB + 1, &limits);
    assert_eq!(
        recycle(&browser, false, 0, &limits),
        Some(Recycle::MemoryGrowth)
    );
}

#[test]
fn memory_cap_recycles_during_the_warm_up() {
    let limits = Limits {
        memory_cap: Some(500 * MIB),
        ..defaults()
    };
    let mut browser = Use::default();

    browser.record_request(1);
    assert!(browser.since_high_water < limits.warm_up_pages.get());

    browser.record_footprint(500 * MIB, &limits);
    assert_eq!(recycle(&browser, false, 0, &limits), None);

    browser.record_footprint(500 * MIB + 1, &limits);
    assert_eq!(
        recycle(&browser, false, 0, &limits),
        Some(Recycle::MemoryCap)
    );
}

/// Covers: setting:governor.browser.memory_growth
#[test]
fn unset_memory_growth_never_recycles_for_growth() {
    let limits = Limits {
        memory_growth: None,
        ..defaults()
    };
    let mut browser = Use::default();

    browser.record_request(1);
    browser.record_footprint(100 * MIB, &limits);
    for _ in 0..64 {
        browser.record_request(1);
    }
    browser.record_footprint(10_000 * MIB, &limits);
    assert_eq!(recycle(&browser, false, 0, &limits), None);
}

/// Covers: setting:governor.browser.recycle_pages, setting:governor.browser.recycle_at_once
#[test]
fn recycle_pages_recycles_at_exactly_its_count_with_no_read() {
    let limits = Limits {
        pages: Some(nz(5)),
        ..defaults()
    };
    let mut browser = Use::default();

    for _ in 0..4 {
        browser.record_request(1);
        assert_eq!(recycle_pages(&browser, false, 0, &limits), None);
        assert_eq!(recycle(&browser, false, 0, &limits), None);
    }
    browser.record_request(1);
    assert_eq!(browser.footprint(), None);
    assert_eq!(
        recycle_pages(&browser, false, 0, &limits),
        Some(Recycle::Pages)
    );
    assert_eq!(recycle(&browser, false, 0, &limits), Some(Recycle::Pages));

    // Held or draining past `recycle_at_once` holds off `recycle_pages` too.
    assert_eq!(recycle_pages(&browser, true, 0, &limits), None);
    assert_eq!(recycle_pages(&browser, false, 1, &limits), None);

    let unlimited = Limits {
        recycle_at_once: None,
        ..limits
    };
    assert_eq!(
        recycle_pages(&browser, false, 3, &unlimited),
        Some(Recycle::Pages)
    );
}

/// Covers: setting:governor.browser.warm_up_pages
#[test]
fn with_page_reuse_the_warm_up_ends_after_warm_up_pages_requests() {
    let limits = defaults();
    let mut browser = Use::default();

    // One page target opens and serves 31 more reused requests.
    browser.record_request(1);
    browser.record_footprint(200 * MIB, &limits);
    for _ in 0..31 {
        browser.record_request(1);
        browser.record_footprint(200 * MIB, &limits);
    }
    assert_eq!(browser.high_water, 1);
    assert_eq!(browser.since_high_water, 31);
    // Still in warm-up on the 31st request after the high.
    browser.record_footprint(450 * MIB, &limits);
    assert_eq!(recycle(&browser, false, 0, &limits), None);
    assert_eq!(browser.warm_up(), Some(450 * MIB));

    // The 32nd request after the high ends warm-up.
    browser.record_request(1);
    assert_eq!(browser.since_high_water, 32);
    browser.record_footprint(900 * MIB + 1, &limits);
    assert_eq!(
        recycle(&browser, false, 0, &limits),
        Some(Recycle::MemoryGrowth)
    );
}

/// Covers: setting:governor.browser.recycle_at_once
#[test]
fn a_second_browser_past_growth_waits_while_one_drains_but_not_for_memory_cap() {
    let limits = Limits {
        pages: Some(nz(5)),
        memory_cap: Some(800 * MIB),
        ..defaults()
    };
    let mut browser = Use::default();

    browser.record_request(1);
    browser.record_footprint(200 * MIB, &limits);
    for _ in 0..32 {
        browser.record_request(1);
    }
    browser.record_footprint(500 * MIB, &limits);

    // With one browser already draining (recycle_at_once = 1), growth and
    // pages both wait.
    assert_eq!(recycle(&browser, false, 1, &limits), None);
    assert_eq!(recycle_pages(&browser, false, 1, &limits), None);

    // MemoryCap never waits for draining browsers.
    browser.record_footprint(800 * MIB + 1, &limits);
    assert_eq!(
        recycle(&browser, false, 1, &limits),
        Some(Recycle::MemoryCap)
    );

    // With recycle_at_once unset, growth does not wait either.
    let unlimited = Limits {
        pages: None,
        memory_cap: None,
        recycle_at_once: None,
        ..defaults()
    };
    browser.record_footprint(500 * MIB, &unlimited);
    assert_eq!(
        recycle(&browser, false, 3, &unlimited),
        Some(Recycle::MemoryGrowth)
    );
}

#[test]
fn held_browsers_are_never_recycled() {
    let limits = Limits {
        pages: Some(nz(1)),
        memory_cap: Some(1),
        ..defaults()
    };
    let mut browser = Use::default();
    browser.record_request(1);
    browser.record_footprint(100 * MIB, &limits);
    for _ in 0..32 {
        browser.record_request(1);
    }
    browser.record_footprint(900 * MIB, &limits);

    assert_eq!(recycle_pages(&browser, true, 0, &limits), None);
    assert_eq!(recycle(&browser, true, 0, &limits), None);
}

#[test]
fn every_recycle_reason_is_a_declared_value_of_browser_recycled_metric() {
    let label = BROWSER_RECYCLED
        .labels
        .iter()
        .find(|label| label.name == RECYCLE_REASON_LABEL.name)
        .expect("`goodfetch.browser.recycled` declares its `reason` label");
    let LabelValues::Static(values) = label.values else {
        panic!("`reason` label values must be static");
    };
    let declared = values();
    let reasons = [Recycle::Pages, Recycle::MemoryGrowth, Recycle::MemoryCap];
    for reason in reasons {
        match reason {
            Recycle::Pages | Recycle::MemoryGrowth | Recycle::MemoryCap => {}
        }
        assert!(
            declared.contains(&reason.as_str()),
            "Recycle::{reason:?} ({}) is missing from goodfetch.browser.recycled's declared values: {declared:?}",
            reason.as_str()
        );
    }
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// A footprint that never exceeds its warm-up size never recycles for
    /// memory growth (with `memory_growth >= 100`, `pages: None`, `memory_cap: None`).
    #[test]
    fn a_footprint_that_never_exceeds_its_warm_up_size_never_recycles(
        warm_up_pages in 1_u64..=64,
        memory_growth in prop::option::of(100_u64..=1000),
        events in prop::collection::vec((1_usize..=16, 0_u64..=10_000), 1..=128),
    ) {
        let limits = Limits {
            pages: None,
            memory_cap: None,
            warm_up_pages: nz(warm_up_pages),
            memory_growth,
            recycle_at_once: None,
            ..defaults()
        };
        let mut browser = Use::default();
        for (open_pages, raw_footprint) in events {
            browser.record_request(open_pages);
            let footprint = match browser.warm_up() {
                Some(warm_up) if browser.since_high_water >= limits.warm_up_pages.get() => {
                    raw_footprint.min(warm_up)
                }
                _ => raw_footprint,
            };
            browser.record_footprint(footprint, &limits);
            prop_assert_eq!(recycle(&browser, false, 0, &limits), None);
        }
    }
}

fn seats(contexts: u64, retiring: bool, own: bool) -> Seats {
    Seats {
        contexts,
        retiring,
        own,
        window: Window::Headless,
    }
}

#[rstest]
#[case::no_browser_yet(vec![], Placement::Shared, None)]
#[case::the_first_with_room(vec![(1, seats(8, false, false)), (2, seats(3, false, false)), (3, seats(0, false, false))], Placement::Shared, Some(2))]
#[case::every_browser_full(vec![(1, seats(8, false, false)), (2, seats(8, false, false))], Placement::Shared, None)]
#[case::a_recycled_browser_takes_no_session(vec![(1, seats(1, true, false))], Placement::Shared, None)]
#[case::a_process_of_its_own_is_never_shared(vec![(1, seats(1, false, true))], Placement::Shared, None)]
#[case::a_per_process_session_never_shares(vec![(1, seats(0, false, false))], Placement::OwnProcess, None)]
fn a_session_shares_the_first_browser_of_its_run_with_room_or_gets_a_new_one(
    #[case] browsers: Vec<(u64, Seats)>,
    #[case] placement: Placement,
    #[case] expected: Option<u64>,
) {
    assert_eq!(
        place(browsers, (placement, Window::Headless), &defaults()),
        expected
    );
}

/// A Session goes only to a browser of its window: a headful `stealth`
/// Session never shares a headless browser, nor the reverse.
#[rstest]
#[case::a_headful_browser_takes_a_headful_session(Window::Headful, Window::Headful, Some(1))]
#[case::a_headless_browser_takes_no_headful_session(Window::Headless, Window::Headful, None)]
#[case::a_headful_browser_takes_no_headless_session(Window::Headful, Window::Headless, None)]
fn a_session_goes_only_to_a_browser_of_its_window(
    #[case] browser: Window,
    #[case] session: Window,
    #[case] expected: Option<u64>,
) {
    let browsers = vec![(
        1,
        Seats {
            window: browser,
            ..seats(0, false, false)
        },
    )];

    assert_eq!(
        place(browsers, (Placement::Shared, session), &defaults()),
        expected
    );
}

#[test]
fn a_contexts_per_process_of_zero_still_seats_one_session_a_browser() {
    let limits = Limits {
        contexts_per_process: 0,
        ..defaults()
    };

    assert_eq!(
        (
            place(
                vec![(1, seats(0, false, false))],
                (Placement::Shared, Window::Headless),
                &limits
            ),
            place(
                vec![(1, seats(1, false, false))],
                (Placement::Shared, Window::Headless),
                &limits
            ),
        ),
        (Some(1), None)
    );
}
