//! A site's `Retry-After` read in both its forms (ADR 0118; RFC 9110
//! §10.2.3), each against the response's own `Date`, at a reading of the
//! engine's clock the tests give.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rstest::rstest;

use super::{RetryAfter, detail, of_detail, read};

/// 2026-10-21T07:27:00Z, the response's `Date` in the cases below.
fn date() -> SystemTime {
    UNIX_EPOCH + Duration::from_mins(29_876_127)
}

/// The engine's clock, an hour ahead of the site's: a date is measured
/// against the response's `Date`, so the skew changes nothing.
fn skewed() -> SystemTime {
    date() + Duration::from_hours(1)
}

/// Covers: story:3-159
#[rstest]
#[case::seconds("120", None, RetryAfter::Until(skewed() + Duration::from_secs(120)))]
#[case::seconds_with_spaces(" 30 ", None, RetryAfter::Until(skewed() + Duration::from_secs(30)))]
#[case::imf_fixdate(
    "Wed, 21 Oct 2026 07:28:00 GMT",
    Some("Wed, 21 Oct 2026 07:27:00 GMT"),
    RetryAfter::Until(skewed() + Duration::from_mins(1))
)]
#[case::rfc_850(
    "Wednesday, 21-Oct-26 07:28:00 GMT",
    Some("Wed, 21 Oct 2026 07:27:00 GMT"),
    RetryAfter::Until(skewed() + Duration::from_mins(1))
)]
#[case::asctime(
    "Wed Oct 21 07:28:00 2026",
    Some("Wed, 21 Oct 2026 07:27:00 GMT"),
    RetryAfter::Until(skewed() + Duration::from_mins(1))
)]
#[case::date_without_the_responses_date(
    "Wed, 21 Oct 2026 09:27:30 GMT",
    None,
    RetryAfter::Until(skewed() + Duration::from_mins(60) + Duration::from_secs(30))
)]
fn a_retry_after_in_either_form_asks_for_its_time(
    #[case] value: &str,
    #[case] response_date: Option<&str>,
    #[case] asked: RetryAfter,
) {
    assert_eq!(read(value, response_date, skewed()), asked);
}

/// A value that does not parse, `0`, or a date already past adds no wait;
/// one that does not parse is told apart, so the Run trace notes it.
///
/// Covers: story:3-159
#[rstest]
#[case::zero("0", None, RetryAfter::NoWait)]
#[case::date_already_past(
    "Wed, 21 Oct 2026 07:26:00 GMT",
    Some("Wed, 21 Oct 2026 07:27:00 GMT"),
    RetryAfter::NoWait
)]
#[case::date_equal_to_the_responses(
    "Wed, 21 Oct 2026 07:27:00 GMT",
    Some("Wed, 21 Oct 2026 07:27:00 GMT"),
    RetryAfter::NoWait
)]
#[case::words("soon", None, RetryAfter::Unparsable)]
#[case::negative("-5", None, RetryAfter::Unparsable)]
#[case::fraction("1.5", None, RetryAfter::Unparsable)]
#[case::empty("", None, RetryAfter::Unparsable)]
#[case::date_not_in_gmt("Wed, 21 Oct 2026 07:28:00 CET", None, RetryAfter::Unparsable)]
fn a_retry_after_that_asks_for_nothing_adds_no_wait(
    #[case] value: &str,
    #[case] response_date: Option<&str>,
    #[case] asked: RetryAfter,
) {
    assert_eq!(read(value, response_date, skewed()), asked);
}

/// A `Date` that does not parse leaves a date measured against the
/// engine's clock.
///
/// Covers: story:3-159
#[test]
fn an_unreadable_response_date_measures_against_the_engines_clock() {
    let asked = read("Wed, 21 Oct 2026 08:28:00 GMT", Some("yesterday"), skewed());

    assert_eq!(asked, RetryAfter::Until(skewed() + Duration::from_mins(1)));
}

/// A date is measured against the response's own `Date`, whose one-second
/// resolution it shares, so a response received just before the engine's
/// clock ticks a second keeps its whole wait from that moment: nothing is
/// lost or gained to the second boundary.
///
/// Covers: story:3-159
#[test]
fn a_date_received_just_before_a_second_ticks_keeps_its_whole_wait() {
    let received = skewed() + Duration::from_millis(999);

    let asked = read(
        "Wed, 21 Oct 2026 07:27:02 GMT",
        Some("Wed, 21 Oct 2026 07:27:00 GMT"),
        received,
    );

    assert_eq!(asked, RetryAfter::Until(received + Duration::from_secs(2)));
}

/// An absurd number of seconds saturates rather than overflow.
///
/// Covers: story:3-159
#[test]
fn an_absurd_number_of_seconds_is_still_a_time() {
    let asked = read("99999999999999999999999999", None, skewed());

    assert!(
        matches!(asked, RetryAfter::Until(until) if until > skewed() + Duration::from_hours(876_000)),
        "{asked:?}"
    );
}

/// Boundary huge `Retry-After` delta-seconds near `i64::MAX - now_secs`,
/// `u64::MAX`, and 100-digit numbers never panic in `read` or subsequent
/// `SystemTime`/`Instant` additions.
#[rstest]
#[case::near_i64_max(None)]
#[case::exact_i64_max_minus_now(Some(0))]
#[case::u64_max(Some(u64::MAX))]
fn huge_retry_after_values_never_overflow_wall_or_instant_arithmetic(
    #[case] explicit: Option<u64>,
) {
    let received = skewed();
    let now_secs = received.duration_since(UNIX_EPOCH).unwrap().as_secs();
    let header = match explicit {
        None => ((i64::MAX as u64).saturating_sub(now_secs).saturating_sub(1)).to_string(),
        Some(0) => ((i64::MAX as u64).saturating_sub(now_secs)).to_string(),
        Some(v) => v.to_string(),
    };
    let RetryAfter::Until(until) = read(&header, None, received) else {
        panic!("expected Until for {header}");
    };
    assert!(until > received + Duration::from_hours(876_000));
    let wait = until.duration_since(received).unwrap();
    let instant_now = crate::clock::Clock::system().now();
    let _ = super::saturating_add_instant(instant_now, wait);
    let _ = super::saturating_add_wall(received + Duration::from_secs(60), wait);
    let _ = super::saturating_add_instant(instant_now, Duration::MAX);
    let _ = super::saturating_add_wall(received, Duration::MAX);

    let hundred_digits = "9".repeat(100);
    assert!(matches!(
        read(&hundred_digits, None, received),
        RetryAfter::Until(u) if u > received + Duration::from_hours(876_000)
    ));
}

/// The time a site asked for reads back from the `retry_after` detail it is
/// written as, and a detail that names no time names none.
///
/// Covers: story:3-160
#[test]
fn a_retry_after_detail_names_the_time_the_site_asked_for() {
    let asked = date() + Duration::from_secs(30);

    assert_eq!(
        (
            detail(asked),
            of_detail(&serde_json::json!(detail(asked))),
            of_detail(&serde_json::Value::Null),
        ),
        ("2026-10-21T07:27:30Z".to_owned(), Some(asked), None)
    );
}

/// `MAX_WAIT` stays safely below `i64::MAX` nanoseconds (~292 years), so it
/// fits without overflow on both `i64`-ns and macOS `x86_64` `u64`-ns `Instant`
/// representations while staying strictly above 100 years (ADR 0118; #4851).
#[test]
fn max_wait_fits_safely_in_signed_and_unsigned_64bit_nanoseconds() {
    assert!(
        super::MAX_WAIT.as_nanos() < u128::from(i64::MAX as u64),
        "MAX_WAIT ({:?}) must stay below i64::MAX ns",
        super::MAX_WAIT
    );
    assert!(
        super::MAX_WAIT > Duration::from_hours(876_000),
        "MAX_WAIT ({:?}) must remain above 100 years",
        super::MAX_WAIT
    );
}
