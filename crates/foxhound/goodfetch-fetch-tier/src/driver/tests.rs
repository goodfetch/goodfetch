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
        charging: Option<(goodfetch_engine::ledger::RunCharging, Option<String>)>,
    }

    impl Scripted {
        fn new(outcomes: Vec<Outcome>, trace: Option<RequestLog>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                seen_reuse: Mutex::new(Vec::new()),
                aborted: Arc::new(Mutex::new(0)),
                trace,
                charging: None,
            }
        }

        fn with_charging(
            mut self,
            charging: goodfetch_engine::ledger::RunCharging,
            proxy_kind: Option<String>,
        ) -> Self {
            self.charging = Some((charging, proxy_kind));
            self
        }
    }

    impl Transport for Scripted {
        fn resend_trace(&self) -> Option<&RequestLog> {
            self.trace.as_ref()
        }

        fn resend_charging(
            &self,
            _url: &Url,
        ) -> Option<(&goodfetch_engine::ledger::RunCharging, Option<&str>)> {
            self.charging
                .as_ref()
                .map(|(charging, kind)| (charging, kind.as_deref()))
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

    /// Transport resend accounting through stacked production wrappers
    /// (`WithJar` -> `Cached`/`Teed` -> `WarcTap`/`TappedBody`), verifying:
    /// - proxied resend charges `PROXY_BYTES` > 0 under its proxy kind,
    /// - `REQUESTS` == 0 (never charges a second request),
    /// - `E3` covered charge does 0 ledger SQL statements (`Row::ChargeStatements`),
    /// - direct (unproxied) `Reqwest` and `Wreq` return `None` from `resend_charging`
    ///   so direct resends charge 0 `PROXY_BYTES`,
    /// - wrapped `Body::protocol()` (`"h2"`) and `Body::abort()` survive `Teed` and
    ///   `TappedBody` on `421` resends,
    /// - original hop's Politeness `Permit` is preserved with 0 extra Politeness
    ///   starts or crawl retries (ADR 0118, #4916 AC3).
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test uses deterministic Clock::paused and Entropy::seeded (ADR 0059)"
    )]
    fn wrapped_resend_charges_proxied_bytes_zero_requests_preserves_permit_and_skips_direct_proxy_bytes()
     {
        use std::collections::BTreeMap;

        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::dns::{HostMapping, ResolverSource};
        use goodfetch_engine::egress::Policy;
        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::home::{Home, RunStateLocation};
        use goodfetch_engine::politeness::{Ending, Holder, Politeness, PolitenessOptions, Taken};
        use goodfetch_engine::response_cache::{Caching, ResponseCache, ResponseSource};
        use goodfetch_engine::run_state::RunStateOptions;
        use goodfetch_engine::runs::{EndedBy, Start, Started};
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_engine::tls::{CertificateExceptions, Trust};
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_engine::{
            CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine,
            Handler, Identity,
        };
        use goodfetch_protocol::catalog::{
            Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
        };
        use goodfetch_protocol::connection::ProductVersion;
        use goodfetch_protocol::foxhound::warc::WarcContent;
        use goodfetch_protocol::response_cache::CacheMode;
        use goodfetch_protocol::run::{RunId, RunKind, Tags};
        use goodfetch_protocol::usage::PROXY_BYTES;
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        use crate::cookies::{Jar, WithJar};
        use crate::transports::{Reqwest, TransportConfig, Wreq};
        use crate::warc::{WarcCapture, wrap as wrap_warc};
        use crate::{HttpProfile, cached_transport};

        const RESEND_ACCOUNTING_OP: Operation = Operation {
            name: "test.resend_accounting",
            description: "Verifies wrapped resend trace, Usage charging, E3 statements, and Permit preservation.",
            class: OperationClass::Effect,
            kind: OperationKind::RoundTrip,
            reach: Reach::AllSurfaces,
            params: schema_of::<Value>,
            result: schema_of::<Value>,
            events: &[],
            cancellable: false,
            input: None,
            bound: None,
            stability: Stability::Experimental,
            deprecated: None,
            arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
        };

        async fn op(params: Value, context: CallContext) -> Result<Value, CallError> {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let proxied = params["proxied"].as_bool().unwrap();
            let started = context
                .runs()
                .start(Start {
                    run_id: Some(run_id.clone()),
                    tags: Tags::default(),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    inputs: BTreeMap::new(),
                    ended_by: EndedBy::Finish,
                    initialize: None,
                    initialize_sealed: None,
                    policy_version: None,
                    weakened: Vec::new(),
                    binding: None,
                    clean_up_digest: None,
                    checkpoint_interval: None,
                    timeout: None,
                    settings: None,
                    detached: false,
                })
                .await
                .map_err(goodfetch_engine::run::start_error)?;
            let Started::New(run) = started else {
                panic!("run already existed");
            };

            let clock = run.identity.clock();
            let work = context.runs().counted_work();

            // Direct Reqwest and Wreq without proxy must return None from resend_charging
            // even when `.with_resend_charging(...)` is attached.
            let cfg = TransportConfig {
                trust: Trust::default_roots(),
                exceptions: CertificateExceptions::default(),
                client_certificates: None,
                proxy: None,
                resolve: HostMapping::default(),
                egress: Policy::new(&["*"], &[] as &[&str]).unwrap(),
                clock,
                resolver: ResolverSource::system(),
                local: None,
                delays: goodfetch_engine::happy_eyeballs::Delays::default(),
            };
            let direct_reqwest = Reqwest::new(cfg.clone())
                .unwrap()
                .with_resend_charging(run.charging.clone(), None);
            let direct_wreq = Wreq::new(cfg, HttpProfile::default())
                .unwrap()
                .with_resend_charging(run.charging.clone(), None);
            let target_url = Url::parse("https://site.test/item").unwrap();
            assert!(
                direct_reqwest.resend_charging(&target_url).is_none(),
                "direct Reqwest must never expose PROXY_BYTES resend charging"
            );
            assert!(
                direct_wreq.resend_charging(&target_url).is_none(),
                "direct Wreq must never expose PROXY_BYTES resend charging"
            );

            // Warm a PROXY_BYTES slice so the resend charge is a covered charge (E3).
            let warm_bytes = if proxied {
                run.charging
                    .charge_part(PROXY_BYTES, "residential", 1, None)
                    .await
                    .unwrap();
                1_u64
            } else {
                0_u64
            };

            // Acquire one Politeness Permit for `site.test` and verify the transport resend
            // keeps it with zero extra starts / round trips.
            let mut layers = Layers::default();
            let raw = json!({ "politeness": { "domain": { "concurrency": 1 } } });
            layers.run = Values::read(
                SettingsLayer::Run,
                raw.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap();
            let settings = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
            let politeness_owner = TaskOwner::root(BlockingPolicy::Inline);
            let politeness =
                Politeness::in_memory(&PolitenessOptions::default(), &politeness_owner).unwrap();
            let holder = Holder {
                run_id: run_id.as_str().to_owned(),
                epoch: 1,
                run_folder: run.identity.folder().to_path_buf(),
                delegates: false,
            };
            let rule = goodfetch_frontier::domain_rule(&settings, Entropy::seeded(1));
            let Taken::Granted(permit) = politeness
                .take("site.test", &holder, rule.clone(), clock.wall())
                .await
                .unwrap()
            else {
                panic!("expected initial Politeness permit");
            };

            let log = RequestLog::new(&run.trace);
            let mut inner = Scripted::new(
                vec![
                    Outcome::Ok {
                        status: 421,
                        reused: false,
                        protocol: "h2",
                        cut: false,
                    },
                    ok_200(),
                ],
                Some(log),
            );
            if proxied {
                inner = inner.with_charging(run.charging.clone(), Some("residential".to_owned()));
            }
            let aborted = Arc::clone(&inner.aborted);

            // Stack production wrappers: WithJar -> Cached (Teed) -> WarcTap (TappedBody) -> Scripted.
            let warc_capture = WarcCapture::new(
                WarcContent::All,
                Masks::new().for_run(Redaction::On),
                clock,
                run.identity.owner().state_owner(),
            );
            let warc_wrapped = wrap_warc(warc_capture, Arc::new(inner));
            let cache_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let cache = ResponseCache::of(
                run.identity.folder().join("cache"),
                None,
                Arc::clone(&cache_owner),
                CountedWork::default(),
            );
            let caching = Caching::of(
                ResponseSource::of(&cache, CacheMode::Revalidate),
                "tester",
                run_id.clone(),
                clock,
            )
            .unwrap();
            let cached_wrapped = cached_transport(&caching, warc_wrapped);
            let jar = Arc::new(Jar::new(clock));
            let wrapped = WithJar {
                transport: cached_wrapped,
                jar,
            };

            let statements_before = work.read(Row::ChargeStatements);
            let second_copies_before = work.read(Row::SecondCopyRoundTrips);
            let politeness_reads_before = work.read(Row::PolitenessReadRoundTrips);

            let fetched = fetch(&wrapped, &hop(false), &bounds(), &clock)
                .await
                .unwrap();

            let statements_delta = work.read(Row::ChargeStatements) - statements_before;
            let second_copies_delta = work.read(Row::SecondCopyRoundTrips) - second_copies_before;
            let politeness_reads_delta =
                work.read(Row::PolitenessReadRoundTrips) - politeness_reads_before;

            assert_eq!(fetched.status, 200);
            assert_eq!(
                *aborted.lock(),
                1,
                "Body::abort() must propagate through Teed + TappedBody on 421 resend"
            );
            assert_eq!(
                second_copies_delta, 0,
                "transport resend must not acquire a second Politeness copy"
            );
            assert_eq!(
                politeness_reads_delta, 0,
                "transport resend must not start a new Politeness turn"
            );
            assert_eq!(
                statements_delta, 0,
                "E3: covered PROXY_BYTES resend charge must execute 0 SQLite statements"
            );

            // Original Permit is still uniquely held (a second take_beside with max_concurrency=1
            // sees the slot still occupied by the original permit).
            let beside = politeness
                .take_beside("site.test", &holder, rule.clone(), clock.wall())
                .await
                .unwrap();
            assert!(
                !matches!(beside, Taken::Granted(_)),
                "original Permit must remain held across the transport resend"
            );
            politeness
                .give_back(permit, rule, Ending::Done, clock.wall())
                .await
                .unwrap();
            politeness_owner.stop().await;
            cache_owner.stop().await;

            Ok(json!({
                "warm_bytes": warm_bytes,
                "run_folder": run.identity.folder().to_string_lossy(),
            }))
        }

        let run_case = |run_id: &str, proxied: bool| {
            let env = TestEnv::new();
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("1.4.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(
                    Contribution::new("test").with_handler(Handler::new(&RESEND_ACCOUNTING_OP, op)),
                );
            let engine = Engine::new(identity, &composition).unwrap();
            let answers = goodfetch_test_support::runtime().block_on(async {
                let deps = Dependencies {
                    environment: BTreeMap::new(),
                    keychain: goodfetch_engine::secrets::Keychain::absent(),
                    home: Home::new(env.home().to_owned()),
                    clock: Clock::paused(env.start_time()),
                    entropy: Entropy::seeded(env.seed()),
                    blocking: BlockingPolicy::Inline,
                    run_state_location: RunStateLocation::PerMajor,
                    run_state: RunStateOptions::default(),
                    politeness: PolitenessOptions::default(),
                };
                let (network, dialer) = transport::in_memory();
                let client = async {
                    let (reader, mut writer) = dialer.connect().await.unwrap().split();
                    let mut lines = BufReader::new(reader).lines();
                    let mut call = async |id: i64, method: &str, params: Value| {
                        let mut line = serde_json::to_vec(
                            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                        )
                        .unwrap();
                        line.push(b'\n');
                        writer.write_all(&line).await.unwrap();
                        loop {
                            let line = lines.next_line().await.unwrap().unwrap();
                            let msg: Value = serde_json::from_str(&line).unwrap();
                            if msg["id"] == json!(id) {
                                return msg;
                            }
                        }
                    };
                    let _ = call(
                        0,
                        "hello",
                        json!({
                            "protocol_version": "0.1",
                            "surface": "rust",
                            "needs": "collie",
                            "product_version": "1.4.0",
                        }),
                    )
                    .await;
                    let a = call(
                        1,
                        "test.resend_accounting",
                        json!({ "run_id": run_id, "proxied": proxied }),
                    )
                    .await;
                    let b = call(2, "run.finish", json!({ "run_id": run_id })).await;
                    let c = call(3, "run.usage", json!({ "run_id": run_id })).await;
                    drop(call);
                    writer.shutdown().await.unwrap();
                    (a, b, c)
                };
                let (served, answers) =
                    tokio::join!(engine.run_attached(Network::InMemory(network), deps), client);
                served.unwrap();
                answers
            });

            assert!(answers.0.get("result").is_some(), "{:?}", answers.0);
            assert!(answers.1.get("result").is_some(), "{:?}", answers.1);
            let run_folder =
                std::path::PathBuf::from(answers.0["result"]["run_folder"].as_str().unwrap());
            #[expect(
                clippy::disallowed_methods,
                reason = "test reads the Run trace file after run.finish flushed it"
            )]
            let raw = std::fs::read_to_string(run_folder.join(RUN_TRACE_REQUESTS)).unwrap();
            let entries: Vec<Value> = raw
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["event"], TRANSPORT_RESEND);
            assert_eq!(entries[0]["data"]["reason"], "misdirected_request_421");
            assert_eq!(
                entries[0]["data"]["protocol"], "h2",
                "Body::protocol() must survive WithJar/Cached/WarcTap wrapping"
            );
            answers.2["result"].clone()
        };

        let proxied_usage = run_case("resend-proxied", true);
        let proxied_bytes = proxied_usage["proxy_bytes"].as_u64().unwrap();
        assert!(
            proxied_bytes > 1,
            "proxied resend must charge PROXY_BYTES beyond the 1-byte warmup: {proxied_usage}"
        );
        assert_eq!(
            proxied_usage["requests"].as_u64().unwrap_or(0),
            0,
            "transport resend must never increment REQUESTS: {proxied_usage}"
        );

        let direct_usage = run_case("resend-direct", false);
        assert_eq!(
            direct_usage["proxy_bytes"].as_u64().unwrap_or(0),
            0,
            "direct resend must charge 0 PROXY_BYTES: {direct_usage}"
        );
        assert_eq!(
            direct_usage["requests"].as_u64().unwrap_or(0),
            0,
            "direct resend must charge 0 REQUESTS: {direct_usage}"
        );
    }
}
