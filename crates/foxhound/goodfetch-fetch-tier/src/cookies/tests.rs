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

/// Production [`WithJar`] + [`crate::chain::follow`] on both `HyperTransport` and
/// `Wreq` reject bare-CR `Set-Cookie` and `Location` heads with
/// `net::ERR_INVALID_HTTP_RESPONSE` without mutating the jar or following the
/// redirect, while a valid `Set-Cookie` and `302 Location` prove the jar and
/// redirect follower are non-vacuously active (#4911 disp-B7).
#[rstest::rstest]
#[case::reqwest(false)]
#[case::wreq(true)]
fn with_jar_and_follow_reject_bare_cr_without_mutating_cookies_or_redirects(
    #[case] use_wreq: bool,
) {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::time::SystemTime;

    use crate::sync::{AtomicU64, Ordering};

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::tls::{CertificateExceptions, Trust};
    use goodfetch_page::page_value::Permit;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use crate::chain::{FollowRuntime, Following, Gating, HopGate, Stop, follow};
    use crate::driver::{FetchBounds, Hop, Transport, fetch};
    use crate::http_profile::HttpProfile;
    use crate::transports::{HyperTransport, TransportConfig, Wreq};

    struct PassGate;
    impl HopGate for PassGate {
        fn admit<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
            Box::pin(async { Ok(Permit::new(|| {})) })
        }
        fn wait_until<'a>(&'a self, _hop: &'a Hop, _until: SystemTime) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn unparsable_retry_after<'a>(
            &'a self,
            _hop: &'a Hop,
            _status: u16,
            _value: &'a str,
        ) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn sending<'a>(&'a self, _hop: &'a Hop, _lead: bool) -> Gating<'a, Result<(), Stop>> {
            Box::pin(async { Ok(()) })
        }
        fn answered<'a>(&'a self, _hop: &'a Hop, _latency: Duration) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn reached<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[expect(
        clippy::disallowed_types,
        reason = "loopback TCP test peer inside unit test"
    )]
    async fn bind_loopback() -> tokio::net::TcpListener {
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()
    }

    // Real loopback TCP I/O with HyperTransport/Wreq must run on a real-time runtime
    // so Tokio's paused-clock auto-advance cannot trip request timeouts early
    // under host CPU load.
    let rt = goodfetch_test_support::real_time_runtime();
    rt.block_on(async {
        let listener = bind_loopback().await;
        let addr = listener.local_addr().unwrap();
        let redirects = Arc::new(AtomicU64::new(0));
        let seen_cookies = Arc::new(crate::sync::Mutex::new(Vec::<String>::new()));
        let s_redirs = Arc::clone(&redirects);
        let s_cookies = Arc::clone(&seen_cookies);
        let server = tokio::spawn(async move {
            for _ in 0..7 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req = [0_u8; 4096];
                let n = stream.read(&mut req).await.unwrap();
                let raw = String::from_utf8_lossy(&req[..n]);
                let path = raw
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");
                if path == "/redirected" {
                    s_redirs.fetch_add(1, Ordering::SeqCst);
                }
                if path == "/control" {
                    for line in raw.lines() {
                        if line.to_ascii_lowercase().starts_with("cookie:") {
                            s_cookies.lock().push(line.to_owned());
                        }
                    }
                }
                let resp: &[u8] = match path {
                    "/bare-cr-cookie" => b"HTTP/1.1 200 OK\r\nX-Note: one\rSet-Cookie: injected=1; Path=/\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
                    "/bare-cr-redirect" => b"HTTP/1.1 302 Found\r\nX-Note: one\rLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/control" => b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncontrol",
                    "/valid-cookie" => b"HTTP/1.1 200 OK\r\nSet-Cookie: legit=1; Path=/\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlegit",
                    "/valid-redirect" => b"HTTP/1.1 302 Found\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/redirected" => b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nredirected",
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = stream.write_all(resp).await;
                let _ = stream.shutdown().await;
            }
        });

        let clock = Clock::system();
        let cfg = TransportConfig {
            trust: Trust::default_roots(),
            exceptions: CertificateExceptions::default(),
            client_certificates: None,
            proxy: None,
            egress: Policy::new(&["*"], &[] as &[&str])
                .unwrap()
                .with_private_ranges(&["jar-barecr.test"])
                .unwrap(),
            resolve: HostMapping::new(vec![("jar-barecr.test".to_owned(), vec![addr.ip()])]),
            clock,
            resolver: ResolverSource::system(),
            local: None,
            delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        };
        let inner: Arc<dyn Transport> = if use_wreq {
            Arc::new(Wreq::new(cfg, HttpProfile::default()).unwrap())
        } else {
            Arc::new(HyperTransport::new(cfg).unwrap())
        };
        let jar = Arc::new(Jar::new(clock));
        let wrapped = super::WithJar {
            transport: inner,
            jar: Arc::clone(&jar),
        };
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let following = Following {
            max: 5,
            refresh: false,
            refresh_max_delay: None,
            handled: BTreeSet::new(),
            retry_after_max: None,
            conditional_revisit: false,
        };
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work = CountedWork::default();
        let run_follow = |url| {
            let (wrapped, bounds, clock, following, owner, work) =
                (&wrapped, &bounds, &clock, &following, &owner, &work);
            async move {
                follow(
                    Hop::get(url),
                    following,
                    &PassGate,
                    FollowRuntime { clock, owner, work },
                    |hop| async move { fetch(wrapped, &hop, bounds, clock).await },
                )
                .await
            }
        };

        for path in ["/bare-cr-cookie", "/bare-cr-redirect"] {
            let url = Url::parse(&format!("http://jar-barecr.test:{}{path}", addr.port())).unwrap();
            let err = run_follow(url).await.unwrap_err();
            let Stop::Failed(failure) = err else {
                panic!("expected Stop::Failed, got {err:?}");
            };
            let call_err = failure.into_error();
            assert_eq!(call_err.code(), "navigation_failed");
            assert_eq!(
                call_err.details().unwrap()["error"],
                serde_json::json!("net::ERR_INVALID_HTTP_RESPONSE")
            );
        }

        let control_url =
            Url::parse(&format!("http://jar-barecr.test:{}/control", addr.port())).unwrap();
        let control = run_follow(control_url.clone()).await.unwrap();
        assert_eq!(control.body.as_ref(), b"control");
        assert!(jar.cookie(&control_url).is_none());
        assert!(seen_cookies.lock().is_empty());
        assert_eq!(redirects.load(Ordering::SeqCst), 0);

        // Positive controls proving WithJar + follow are active.
        let valid_cookie_url = Url::parse(&format!(
            "http://jar-barecr.test:{}/valid-cookie",
            addr.port()
        ))
        .unwrap();
        let _ = run_follow(valid_cookie_url).await.unwrap();
        assert_eq!(jar.cookie(&control_url).as_deref(), Some("legit=1"));
        let _ = run_follow(control_url).await.unwrap();
        assert!(seen_cookies.lock().iter().any(|c| c.contains("legit=1")));

        let valid_redirect_url = Url::parse(&format!(
            "http://jar-barecr.test:{}/valid-redirect",
            addr.port()
        ))
        .unwrap();
        let redirected = run_follow(valid_redirect_url).await.unwrap();
        assert_eq!(redirected.body.as_ref(), b"redirected");
        assert_eq!(redirects.load(Ordering::SeqCst), 1);

        owner.stop().await;
        server.await.unwrap();
    });
}

/// Value-keyed [`super::Jars`] reuses cached [`super::WithJar`] chains for
/// equal descriptor keys, invalidates and rebuilds when any key field changes
/// while preserving the Session's [`Jar`], leaves the cached chain intact on
/// [`super::Jars::jar_and_caching`], isolates Sessions, and drops entries on
/// [`super::Jars::forget`] (spec #5181 / #5183).
#[test]
fn jars_cache_by_value_key_invalidate_on_change_and_release_on_forget() {
    use std::sync::Arc;

    use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
    use crate::sync::{AtomicU64, Ordering};
    use goodfetch_protocol::page::SessionId;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct DescriptorKey {
        locale: Option<&'static str>,
        use_backend: bool,
        caching_enabled: bool,
    }

    struct StubBody;
    impl Body for StubBody {
        fn chunk(&mut self) -> Sending<'_, Option<bytes::Bytes>> {
            Box::pin(async { Ok(None) })
        }
    }

    struct StubTransport {
        locale: &'static str,
    }

    impl Transport for StubTransport {
        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let mut headers = Headers::new();
            headers.push("set-cookie", "sid=kept; Path=/");
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(StubBody),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }

        fn presents(&self, _url: &Url) -> Headers {
            let mut headers = Headers::new();
            headers.push("accept-language", self.locale);
            headers
        }
    }

    let jars: super::Jars<DescriptorKey> = super::Jars::new(Clock::system());
    let s1 = SessionId("s-val-1".to_owned());
    let s2 = SessionId("s-val-2".to_owned());
    let builds = Arc::new(AtomicU64::new(0));
    let url = Url::parse("https://example.com/").unwrap();

    let key_en = DescriptorKey {
        locale: None,
        use_backend: false,
        caching_enabled: false,
    };
    let key_fr = DescriptorKey {
        locale: Some("fr-FR"),
        use_backend: false,
        caching_enabled: false,
    };
    let key_backend = DescriptorKey {
        locale: Some("fr-FR"),
        use_backend: true,
        caching_enabled: false,
    };

    let build = |locale: &'static str| {
        let builds = Arc::clone(&builds);
        move |_caching: Option<&Arc<goodfetch_engine::response_cache::Caching>>| -> Arc<dyn Transport> {
            builds.fetch_add(1, Ordering::SeqCst);
            Arc::new(StubTransport { locale })
        }
    };

    // Equal value keys reuse the exact cached WithJar without rebuilding.
    let t1 = jars.with_jar(&s1, &key_en, None, build("en-US"));
    let t1_repeat = jars.with_jar(&s1, &key_en.clone(), None, build("en-US"));
    assert!(Arc::ptr_eq(&t1, &t1_repeat));
    assert_eq!(builds.load(Ordering::SeqCst), 1);

    // Distinct Sessions receive separate jars and cached transports.
    let t2 = jars.with_jar(&s2, &key_en, None, build("en-US"));
    assert!(!Arc::ptr_eq(&t1, &t2));
    assert_eq!(builds.load(Ordering::SeqCst), 2);

    // Seed s1's jar via `jar_and_caching` and confirm it does not evict `t1`.
    let (jar_s1, caching_none) = jars.jar_and_caching(&s1, None);
    assert!(caching_none.is_none());
    jar_s1.keep(
        &url,
        &[("set-cookie", "sid=kept; Path=/")].into_iter().collect(),
    );
    let t1_still = jars.with_jar(&s1, &key_en, None, build("en-US"));
    assert!(Arc::ptr_eq(&t1, &t1_still));
    assert_eq!(builds.load(Ordering::SeqCst), 2);

    // Changing any descriptor field invalidates the cached transport while
    // keeping s1's cookies intact.
    let t1_fr = jars.with_jar(&s1, &key_fr, None, build("fr-FR"));
    assert!(!Arc::ptr_eq(&t1, &t1_fr));
    assert_eq!(builds.load(Ordering::SeqCst), 3);
    assert_eq!(t1_fr.presents(&url).get("accept-language"), Some("fr-FR"));
    assert_eq!(t1_fr.presents(&url).get("cookie"), Some("sid=kept"));

    let t1_backend = jars.with_jar(&s1, &key_backend, None, build("fr-FR"));
    assert!(!Arc::ptr_eq(&t1_fr, &t1_backend));
    assert_eq!(builds.load(Ordering::SeqCst), 4);
    assert_eq!(t1_backend.presents(&url).get("cookie"), Some("sid=kept"));

    // Forgetting the Session releases both its cached transport and its jar.
    jars.forget(&s1);
    let t1_after = jars.with_jar(&s1, &key_backend, None, build("fr-FR"));
    assert!(!Arc::ptr_eq(&t1_backend, &t1_after));
    assert_eq!(builds.load(Ordering::SeqCst), 5);
    assert_eq!(t1_after.presents(&url).get("cookie"), None);
}
