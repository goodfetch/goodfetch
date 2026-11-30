#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Tokio's paused clock (ADR 0059)"
)]

use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use rstest::rstest;
use url::Url;

use super::{Jar, MAX_COOKIES, MAX_SIZE};
use crate::headers::Headers;

/// A jar that kept what the answer from `from` set with `set_cookies`.
fn kept(from: &str, set_cookies: &[&str]) -> Jar {
    kept_on(Clock::system(), from, set_cookies)
}

/// A jar on `clock` that kept what the answer from `from` set with
/// `set_cookies`.
fn kept_on(clock: Clock, from: &str, set_cookies: &[&str]) -> Jar {
    let jar = Jar::new(clock);
    let headers: Headers = set_cookies
        .iter()
        .map(|value| ("set-cookie", *value))
        .collect();
    jar.keep(&Url::parse(from).unwrap(), &headers);
    jar
}

/// The `Cookie` header `jar` gives a request to `url`.
fn sent(jar: &Jar, url: &str) -> Option<String> {
    jar.cookie(&Url::parse(url).unwrap())
}

#[rstest]
#[case::its_own_host("https://shop.example.com/b", Some("hop=1"))]
#[case::another_host_of_its_site("https://www.example.com/", None)]
#[case::another_site("https://example.org/", None)]
fn a_cookie_with_no_domain_goes_back_to_its_host_alone(
    #[case] to: &str,
    #[case] cookie: Option<&str>,
) {
    let jar = kept("https://shop.example.com/a", &["hop=1; Path=/"]);

    assert_eq!(sent(&jar, to).as_deref(), cookie);
}

#[rstest]
#[case::a_secure_cookie_over_plain_http("hop=1; Path=/; Secure", "http://example.com/", None)]
#[case::a_secure_cookie_over_tls("hop=1; Path=/; Secure", "https://example.com/", Some("hop=1"))]
#[case::a_domain_cookie_on_a_subdomain(
    "hop=1; Domain=example.com",
    "https://www.example.com/",
    Some("hop=1")
)]
#[case::a_path_it_was_not_set_for("hop=1; Path=/account", "https://example.com/", None)]
#[case::a_cookie_already_expired("hop=1; Max-Age=0", "https://example.com/", None)]
#[case::a_cookie_for_another_site("hop=1; Domain=example.org", "https://example.org/", None)]
#[case::a_cookie_for_a_public_suffix("hop=1; Domain=com", "https://example.com/", None)]
#[case::a_cookie_for_a_multi_label_public_suffix(
    "hop=1; Domain=co.uk",
    "https://example.co.uk/",
    None
)]
fn a_cookie_is_sent_where_a_browser_sends_it(
    #[case] set_cookie: &str,
    #[case] to: &str,
    #[case] cookie: Option<&str>,
) {
    let jar = kept("https://example.com/", &[set_cookie]);

    assert_eq!(sent(&jar, to).as_deref(), cookie);
}

#[test]
fn a_host_that_is_a_public_suffix_keeps_its_own_cookie_for_itself_alone() {
    let jar = kept("https://github.io/", &["hop=1; Domain=github.io"]);

    assert_eq!(
        (
            sent(&jar, "https://github.io/").as_deref(),
            sent(&jar, "https://someone.github.io/")
        ),
        (Some("hop=1"), None)
    );
}

#[test]
fn cookies_leave_longest_path_first_then_by_name() {
    let jar = kept(
        "https://example.com/shop/cart",
        &["b=2; Path=/", "a=1; Path=/", "c=3; Path=/shop"],
    );

    assert_eq!(
        sent(&jar, "https://example.com/shop/cart").as_deref(),
        Some("c=3; a=1; b=2")
    );
}

#[test]
fn a_later_answer_replaces_and_removes_a_cookie() {
    let jar = kept("https://example.com/", &["a=1; Path=/", "b=1; Path=/"]);
    jar.keep(
        &Url::parse("https://example.com/").unwrap(),
        &[
            ("set-cookie", "a=2; Path=/"),
            ("set-cookie", "b=; Path=/; Max-Age=0"),
        ]
        .into_iter()
        .collect(),
    );

    assert_eq!(sent(&jar, "https://example.com/").as_deref(), Some("a=2"));
}

#[test]
fn a_set_cookie_past_the_size_a_browser_keeps_is_dropped() {
    let long = format!("a={}", "x".repeat(MAX_SIZE));
    let jar = kept("https://example.com/", &[&long, "b=1"]);

    assert_eq!(sent(&jar, "https://example.com/").as_deref(), Some("b=1"));
}

#[test]
fn a_full_jar_still_updates_what_it_holds_and_makes_room_from_what_expired() {
    let url = Url::parse("https://example.com/").unwrap();
    let set = |cookies: Vec<String>| -> Headers {
        cookies
            .into_iter()
            .map(|cookie| ("set-cookie", cookie))
            .collect()
    };
    let jar = Jar::new(Clock::system());
    jar.keep(
        &url,
        &set((0..MAX_COOKIES)
            .map(|n| format!("c{n}=1; Path=/n"))
            .collect()),
    );

    // Full: a new cookie is dropped, one it holds is updated.
    jar.keep(
        &url,
        &set(vec!["new=1".to_owned(), "c0=2; Path=/n".to_owned()]),
    );
    let full = (
        sent(&jar, "https://example.com/"),
        sent(&jar, "https://example.com/n").is_some_and(|cookies| cookies.starts_with("c0=2; ")),
    );
    // One removed: the next new cookie takes its place.
    jar.keep(
        &url,
        &set(vec![
            "c1=; Path=/n; Max-Age=0".to_owned(),
            "new=1".to_owned(),
        ]),
    );

    assert_eq!(
        (full, sent(&jar, "https://example.com/").as_deref()),
        ((None, true), Some("new=1"))
    );
}

#[test]
fn a_jars_debug_form_names_no_cookie() {
    let jar = kept("https://example.com/", &["session=gfcanary-not-printed"]);

    assert_eq!(format!("{jar:?}"), "Jar { cookies: 1 }");
}

#[test]
fn a_host_written_with_a_trailing_dot_keeps_its_own_public_suffix_cookie() {
    let jar = kept("https://github.io./", &["hop=1; Domain=github.io"]);

    assert_eq!(sent(&jar, "https://github.io./").as_deref(), Some("hop=1"));
}

/// A paused `Clock` starting at `unix_secs` seconds after the Unix epoch.
fn paused_at(unix_secs: u64) -> Clock {
    Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(unix_secs))
}

#[tokio::test(start_paused = true)]
async fn a_max_age_cookie_expires_on_the_paused_clock() {
    // Start far from host wall time (2020-01-01T00:00:00Z).
    let clock = paused_at(1_577_836_800);
    let jar = kept_on(
        clock,
        "https://example.com/",
        &["hop=1; Path=/; Max-Age=60"],
    );

    tokio::time::advance(Duration::from_secs(59)).await;
    assert_eq!(sent(&jar, "https://example.com/").as_deref(), Some("hop=1"));

    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(sent(&jar, "https://example.com/"), None);
}

#[tokio::test(start_paused = true)]
async fn an_expires_cookie_uses_the_paused_clocks_wall_time() {
    // 2020-01-01T00:00:00Z, years away from the host's wall time.
    let clock = paused_at(1_577_836_800);
    let jar = kept_on(
        clock,
        "https://example.com/",
        &["hop=1; Path=/; Expires=Wed, 01 Jan 2020 00:01:00 GMT"],
    );

    tokio::time::advance(Duration::from_secs(59)).await;
    assert_eq!(sent(&jar, "https://example.com/").as_deref(), Some("hop=1"));

    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(sent(&jar, "https://example.com/"), None);
}

#[tokio::test(start_paused = true)]
async fn a_set_cookie_past_on_the_clock_or_with_zero_max_age_removes_the_cookie() {
    // 2030-01-01T00:01:00Z — ahead of host wall time, so Expires at 00:00:00Z
    // is past on the Clock even though future on the host.
    let clock = paused_at(1_893_456_060);
    let url = Url::parse("https://example.com/").unwrap();
    let jar = kept_on(clock, url.as_str(), &["a=1; Path=/", "b=1; Path=/"]);

    jar.keep(
        &url,
        &[
            (
                "set-cookie",
                "a=; Path=/; Expires=Tue, 01 Jan 2030 00:00:00 GMT",
            ),
            ("set-cookie", "b=; Path=/; Max-Age=0"),
        ]
        .into_iter()
        .collect(),
    );

    assert_eq!(sent(&jar, url.as_str()), None);
}

#[tokio::test(start_paused = true)]
async fn a_full_jar_makes_room_from_cookies_expired_on_the_clock() {
    let clock = paused_at(1_577_836_800);
    let url = Url::parse("https://example.com/").unwrap();
    let set = |cookies: Vec<String>| -> Headers {
        cookies
            .into_iter()
            .map(|cookie| ("set-cookie", cookie))
            .collect()
    };
    let jar = Jar::new(clock);
    jar.keep(
        &url,
        &set((0..MAX_COOKIES)
            .map(|n| format!("c{n}=1; Path=/n; Max-Age=10"))
            .collect()),
    );

    // Still unexpired at 9 s: jar is full, new cookie is dropped.
    tokio::time::advance(Duration::from_secs(9)).await;
    jar.keep(&url, &set(vec!["before=1".to_owned()]));
    assert_eq!(sent(&jar, "https://example.com/"), None);

    // Past 10 s on the Clock: expired cookies make room for a new one.
    tokio::time::advance(Duration::from_secs(2)).await;
    jar.keep(&url, &set(vec!["after=1".to_owned()]));
    assert_eq!(
        sent(&jar, "https://example.com/").as_deref(),
        Some("after=1")
    );
}
