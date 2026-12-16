//! The proxy-or-site rule over the HTTP tiers' answers (spec #579's
//! Testing Decisions: property-tested in process): an answer is the
//! proxy's exactly when the proxy refused, wanted credentials for or never
//! opened the tunnel, or forwarded the request itself and named an error of
//! its own in the last member of `Proxy-Status`; and only the site's
//! answers back a domain off, only the proxy's lower its ceiling.
//!
//! Covers: story:5-133

use goodfetch_frontier::backoff_classes::{Class, Met, class, party_of};
use goodfetch_page::Party;
use proptest::prelude::*;

use super::TransportFailure;
use crate::headers::Headers;

mod asked;
mod coded;
mod kept;
mod untyped;

/// What an HTTP tier's hop met, as the backoff classes read it (spec #579).
fn met(status: u16, headers: &Headers, forwarded: bool) -> Met<'_> {
    Met::Response {
        status,
        proxy_status: headers.get("proxy-status"),
        forwarded,
    }
}

/// Every failure an HTTP tier's transport meets that names no value of
/// its own, with whether it is the proxy's.
fn failures() -> Vec<(TransportFailure, bool)> {
    vec![
        (TransportFailure::NameNotResolved, false),
        (TransportFailure::ConnectionRefused, false),
        (TransportFailure::ConnectionTimedOut, false),
        (TransportFailure::ConnectionReset, false),
        (TransportFailure::ConnectionClosed, false),
        (TransportFailure::ClosedAtReuse, false),
        (TransportFailure::GoAwayUnprocessed, false),
        (TransportFailure::RefusedStream, false),
        (TransportFailure::Http11Required, false),
        (TransportFailure::EnhanceYourCalm, false),
        (TransportFailure::Tls, false),
        (TransportFailure::InvalidResponse, false),
        (TransportFailure::ContentDecodingFailed, false),
        (TransportFailure::ZstdWindowSizeTooBig, false),
        (TransportFailure::Other, false),
        (TransportFailure::TunnelRefused, true),
        (TransportFailure::ProxyAuthenticationRequired, true),
        (TransportFailure::ProxyUnreachable, true),
    ]
}

/// One member of a `Proxy-Status` field: an intermediary's name, then
/// parameters, an `error` among them when `error` names one.
fn member() -> impl Strategy<Value = (String, bool)> {
    (
        "[a-z][a-z0-9.-]{0,12}",
        prop::option::of("[a-z_]{1,24}"),
        prop::option::of(("[a-z]{1,8}", "[a-z0-9]{1,8}")),
    )
        .prop_map(|(name, error, other)| {
            let mut member = name;
            if let Some((key, value)) = other.filter(|(key, _)| key != "error") {
                member = format!("{member}; {key}={value}");
            }
            if let Some(error) = &error {
                member = format!("{member}; error={error}");
            }
            (member, error.is_some())
        })
}

/// A `Proxy-Status` field of one to three members, with whether its last
/// member, the nearest intermediary's, names an error.
fn proxy_status() -> impl Strategy<Value = (String, bool)> {
    prop::collection::vec(member(), 1..=3).prop_map(|members| {
        let last_names_error = members.last().is_some_and(|(_, error)| *error);
        let field = members
            .into_iter()
            .map(|(member, _)| member)
            .collect::<Vec<_>>()
            .join(", ");
        (field, last_names_error)
    })
}

proptest! {
    #[test]
    fn a_response_is_the_proxy_s_only_when_it_forwarded_it_and_named_its_own_error(
        status in 100_u16..600,
        field in prop::option::of(proxy_status()),
        forwarded in any::<bool>(),
        other_headers in prop::collection::vec(("[a-z-]{1,12}", "[ -~]{0,16}"), 0..4),
    ) {
        let mut headers: crate::headers::Headers = other_headers
            .into_iter()
            .filter(|(name, _)| name != "proxy-status")
            .collect();
        if let Some((value, _)) = &field {
            headers.push("proxy-status", value.clone());
        }
        let by_proxy = forwarded && field.as_ref().is_some_and(|(_, error)| *error);

        let answered = met(status, &headers, forwarded);
        let (party, class) = (party_of(answered), class(answered));

        prop_assert_eq!(party, if by_proxy { Party::Proxy } else { Party::Site });
        prop_assert_eq!(
            class,
            match (by_proxy, status) {
                (true, 429 | 502) => Class::ProxyRefusal,
                (false, 429) => Class::TooManyRequests,
                (false, 502..=504) => Class::BackOff,
                (true | false, _) => Class::Done,
            }
        );
    }

    #[test]
    fn a_failure_is_the_proxy_s_only_when_the_proxy_answered_the_tunnel(
        index in 0..failures().len(),
    ) {
        let (failure, by_proxy) = failures().swap_remove(index);

        let answered = failure.met();
        let (party, class) = (party_of(answered), class(answered));

        prop_assert_eq!(party, if by_proxy { Party::Proxy } else { Party::Site });
        let backs_off = matches!(
            failure,
            TransportFailure::ConnectionRefused
                | TransportFailure::ConnectionTimedOut
                | TransportFailure::EnhanceYourCalm
        );
        prop_assert_eq!(
            class,
            match failure {
                TransportFailure::TunnelRefused => Class::ProxyRefusal,
                _ if backs_off => Class::BackOff,
                _ => Class::Done,
            }
        );
    }
}

mod resend_matrix {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::SystemTime;

    use bytes::Bytes;
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::run_trace::{RequestLog, RunTrace, TRANSPORT_RESEND};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::home::RUN_TRACE_REQUESTS;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use goodfetch_test_support::TestEnv;
    use rstest::rstest;
    use url::Url;

    use crate::driver::{
        Body, FetchBounds, Finishing, Hop, Reuse, Sending, Sent, Transport, TransportFailure, fetch,
    };
    use crate::headers::Headers;
    use crate::sync::Mutex;

    enum Outcome {
        Err(TransportFailure),
        Ok {
            status: u16,
            reused: bool,
            protocol: &'static str,
            cut: bool,
        },
    }

    struct FakeBody {
        protocol: &'static str,
        cut: bool,
        aborted: Arc<Mutex<usize>>,
        done: bool,
    }

    impl Body for FakeBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            Box::pin(async move {
                if self.done {
                    return Ok(None);
                }
                self.done = true;
                if self.cut {
                    return Err(TransportFailure::ConnectionClosed);
                }
                Ok(Some(Bytes::from_static(b"ok")))
            })
        }

        fn abort(&mut self) -> Finishing<'_> {
            *self.aborted.lock() += 1;
            Box::pin(async {})
        }

        fn protocol(&self) -> Option<&'static str> {
            Some(self.protocol)
        }
    }

    struct Scripted {
        outcomes: Mutex<VecDeque<Outcome>>,
        seen_reuse: Mutex<Vec<Reuse>>,
        aborted: Arc<Mutex<usize>>,
        trace: Option<RequestLog>,
    }

    impl Scripted {
        fn new(outcomes: Vec<Outcome>, trace: Option<RequestLog>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                seen_reuse: Mutex::new(Vec::new()),
                aborted: Arc::new(Mutex::new(0)),
                trace,
            }
        }
    }

    impl Transport for Scripted {
        fn resend_trace(&self) -> Option<&RequestLog> {
            self.trace.as_ref()
        }

        fn send<'a>(&'a self, _hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                self.seen_reuse.lock().push(reuse);
                let next = self
                    .outcomes
                    .lock()
                    .pop_front()
                    .expect("scripted transport ran out of outcomes");
                match next {
                    Outcome::Err(failure) => Err(failure),
                    Outcome::Ok {
                        status,
                        reused,
                        protocol,
                        cut,
                    } => Ok(Sent {
                        status,
                        headers: Headers::new(),
                        body: Box::new(FakeBody {
                            protocol,
                            cut,
                            aborted: Arc::clone(&self.aborted),
                            done: false,
                        }),
                        reused,
                        decoded: false,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    }),
                }
            })
        }
    }

    fn bounds() -> FetchBounds {
        FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        }
    }

    fn hop(read: bool) -> Hop {
        let mut hop = Hop::get(Url::parse("https://site.test/item").unwrap());
        if !read {
            hop.method = http::Method::POST;
            hop.body = Some(Bytes::from_static(b"payload"));
            hop.read = false;
        }
        hop
    }

    fn ok_200() -> Outcome {
        Outcome::Ok {
            status: 200,
            reused: false,
            protocol: "http/1.1",
            cut: false,
        }
    }

    #[rstest]
    #[case::goaway_unprocessed_post(
        Outcome::Err(TransportFailure::GoAwayUnprocessed),
        false,
        Reuse::Never,
        "goaway_unprocessed"
    )]
    #[case::refused_stream_post(
        Outcome::Err(TransportFailure::RefusedStream),
        false,
        Reuse::Never,
        "refused_stream"
    )]
    #[case::http11_required_post(
        Outcome::Err(TransportFailure::Http11Required),
        false,
        Reuse::Never,
        "http_1_1_required"
    )]
    #[case::misdirected_421_dedicated_post(
        Outcome::Ok { status: 421, reused: false, protocol: "h2", cut: false },
        false,
        Reuse::DedicatedOrigin,
        "misdirected_request_421"
    )]
    #[case::reused_close_read(
        Outcome::Err(TransportFailure::ClosedAtReuse),
        true,
        Reuse::Never,
        "reused_connection_closed"
    )]
    #[case::reused_http1_408_read(
        Outcome::Ok { status: 408, reused: true, protocol: "http/1.1", cut: false },
        true,
        Reuse::Never,
        "reused_http1_408"
    )]
    fn positive_evidence_resends_once_and_logs_reason(
        #[case] first: Outcome,
        #[case] read: bool,
        #[case] expected_second_reuse: Reuse,
        #[case] expected_reason: &str,
    ) {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let work = CountedWork::default();
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            Masks::new().for_run(Redaction::On),
            work,
            false,
        );
        let log = RequestLog::new(&trace);
        let transport = Scripted::new(vec![first, ok_200()], Some(log));
        let clock = Clock::system();

        let fetched = goodfetch_test_support::runtime().block_on(async {
            let fetched = fetch(&transport, &hop(read), &bounds(), &clock)
                .await
                .unwrap();
            owner.stop().await;
            fetched
        });

        assert_eq!(fetched.status, 200);
        assert_eq!(
            *transport.seen_reuse.lock(),
            vec![Reuse::Allowed, expected_second_reuse]
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "test reads the Run trace file after stopping the task owner"
        )]
        let raw = std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS)).unwrap();
        let entries: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["event"], TRANSPORT_RESEND);
        assert_eq!(entries[0]["data"]["reason"], expected_reason);
        assert!(entries[0]["data"]["bytes"].as_u64().unwrap() > 0);
    }

    #[rstest]
    #[case::http2_408_reused_read(
        Outcome::Ok { status: 408, reused: true, protocol: "h2", cut: false },
        true,
        Some(408)
    )]
    #[case::fresh_http1_408_read(
        Outcome::Ok { status: 408, reused: false, protocol: "http/1.1", cut: false },
        true,
        Some(408)
    )]
    #[case::reused_http1_408_write(
        Outcome::Ok { status: 408, reused: true, protocol: "http/1.1", cut: false },
        false,
        Some(408)
    )]
    #[case::reused_close_write(Outcome::Err(TransportFailure::ClosedAtReuse), false, None)]
    #[case::fresh_close_read(Outcome::Err(TransportFailure::ConnectionClosed), true, None)]
    #[case::cut_body_read(
        Outcome::Ok { status: 200, reused: true, protocol: "http/1.1", cut: true },
        true,
        None
    )]
    fn forbidden_cases_never_resend(
        #[case] first: Outcome,
        #[case] read: bool,
        #[case] expected_status: Option<u16>,
    ) {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let work = CountedWork::default();
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            Masks::new().for_run(Redaction::On),
            work.clone(),
            false,
        );
        let transport = Scripted::new(vec![first], Some(RequestLog::new(&trace)));
        let clock = Clock::system();

        let result = goodfetch_test_support::runtime().block_on(async {
            let result = fetch(&transport, &hop(read), &bounds(), &clock).await;
            owner.stop().await;
            result
        });

        assert_eq!(transport.seen_reuse.lock().len(), 1);
        assert_eq!(work.read(Row::InterceptedEntries), 0);
        match expected_status {
            Some(status) => assert_eq!(result.unwrap().status, status),
            None => assert!(result.is_err()),
        }
    }

    #[test]
    fn second_failure_never_resends_and_stopped_trace_does_zero_work() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let work = CountedWork::default();
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            Masks::new().for_run(Redaction::On),
            work.clone(),
            false,
        );
        let transport = Scripted::new(
            vec![
                Outcome::Err(TransportFailure::GoAwayUnprocessed),
                Outcome::Err(TransportFailure::GoAwayUnprocessed),
            ],
            Some(RequestLog::new(&trace)),
        );
        let clock = Clock::system();

        let err = goodfetch_test_support::runtime().block_on(async {
            trace
                .stop_for_storage(env.folder().to_path_buf(), SystemTime::UNIX_EPOCH)
                .await;
            let err = fetch(&transport, &hop(true), &bounds(), &clock)
                .await
                .unwrap_err();
            owner.stop().await;
            err
        });

        assert_eq!(transport.seen_reuse.lock().len(), 2);
        assert_eq!(err.transport(), Some(&TransportFailure::GoAwayUnprocessed));
        assert_eq!(
            [
                Row::RunTraceRunFileOpens,
                Row::RunTraceRunSpawns,
                Row::RunTraceFileOpens,
                Row::RunTraceSpawns,
                Row::InterceptedEntries,
            ]
            .map(|row| work.read(row)),
            [0, 0, 0, 0, 0]
        );
    }
}
