//! Browser-fetch (ADR 0020; spec #579's `transports`): the transport of a
//! Session that may move to the browser, which sends each hop from inside
//! that Session's browser context through Collie's browser-fetch tier, the
//! one `page.request` sends through, so the site sees one TLS and HTTP/2
//! fingerprint and one cookie jar for the whole Session, whichever tier
//! fetches (pitfall H20).
//!
//! The browser follows no redirect for it (a 3xx answers as it came), hands
//! its response head over before reading its body so `crawl.content_types`
//! stops a refused type unread (issue 1632), and reads an accepted body whole
//! with its content codings decoded, so the driver only checks it
//! ([`Sent::decoded`]) and `timeout.first_byte` bounds the head while
//! `timeout.navigation` bounds the whole fetch. The browser asks for its own
//! content codings, so the driver's `Accept-Encoding` is not sent over
//! them, and resends a hop the site never processed itself, so its
//! failures are [`TransportFailure::Browser`], never sent again; the
//! egress policy judges each URL before the browser is asked, as the
//! other transports judge it.

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::CallContext;
use goodfetch_engine::egress::{self, Policy, RequestKind};
use goodfetch_page::page_value::{
    BrowserPages, EngineFetch, FetchObservation, FetchedBody, FinishedBody, PageValue,
    PooledSession, ReleaseOptions,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::run::RunId;

use crate::driver::{
    Body, CallFailure, Finishing, Hop, ObservationTime, Reuse, Sending, Sent, Transport,
    TransportFailure,
};

/// Browser-fetch, sending from the browser context of one pool Session.
pub(crate) struct BrowserFetch {
    pub(crate) pages: Arc<dyn BrowserPages>,
    pub(crate) run_id: RunId,
    pub(crate) pooled: PooledSession,
    /// The value of the pages it sends from: the attempt's lease, and a
    /// gate that admits at once, since the chain gates each hop itself.
    pub(crate) value: PageValue,
    /// The call whose Connection's Client its pages are reached from.
    pub(crate) context: CallContext,
    pub(crate) egress: Arc<Policy>,
    /// `crawl.browser.page_reuse`, `spare_page`, and `spare_page_idle` for the
    /// Session's kept hop page (ADR 0143; #3266).
    pub(crate) reuse: ReleaseOptions,
}

impl Transport for BrowserFetch {
    fn tier(&self) -> FetchTier {
        FetchTier::BrowserFetch
    }

    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            if !self
                .context
                .engine()
                .recordings()
                .is_replaying(&self.run_id)
                && let Err(refused) = egress::judge_url(&hop.url, RequestKind::Fetch, &self.egress)
            {
                return Err(TransportFailure::Egress(refused));
            }
            let request = EngineFetch {
                url: hop.url.to_string(),
                method: hop.method.to_string(),
                headers: hop
                    .headers
                    .iter()
                    .filter(|(name, _)| *name != "accept-encoding")
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
                body: hop.body.clone(),
                reuse: self.reuse,
            };
            let fetched = self
                .pages
                .fetch(
                    &self.run_id,
                    &self.pooled,
                    self.value.clone(),
                    &request,
                    &self.context,
                )
                .await
                .map_err(|error| TransportFailure::Browser(CallFailure(error)))?;
            Ok(sent_from_engine_fetched(fetched))
        })
    }
}

/// Converts an [`EngineFetched`] from Collie's `browser_fetch` tier into a
/// driver [`Sent`], preserving any Response recording observation time and
/// origin on the handed body (ADR 0123).
fn sent_from_engine_fetched(fetched: goodfetch_page::page_value::EngineFetched) -> Sent {
    let (observation, origin) = match fetched.observation {
        FetchObservation::Live => (ObservationTime::Live, None),
        FetchObservation::At(recorded_at) => (
            ObservationTime::At(recorded_at),
            Some(ResponseOrigin::ResponseRecording { recorded_at }),
        ),
        FetchObservation::Unknown => (ObservationTime::Unknown, None),
    };
    Sent {
        status: fetched.status,
        headers: fetched.headers.into_iter().collect(),
        body: Box::new(Handed {
            body: Some(fetched.body),
            observation,
        }),
        reused: false,
        decoded: true,
        certificate_exception: None,
        custom_tls: false,
        origin,
        forwarded: fetched.forwarded,
    }
}

/// A body the browser handed over whole, cut, or still paused at its response
/// stage until read or aborted (issue 1632).
struct Handed {
    body: Option<FetchedBody>,
    observation: ObservationTime,
}

impl Body for Handed {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async move {
            let finished = match self.body.take() {
                None => return Ok(None),
                Some(FetchedBody::Whole(bytes)) => FinishedBody::Whole(bytes),
                Some(FetchedBody::Cut { received, expected }) => {
                    FinishedBody::Cut { received, expected }
                }
                Some(FetchedBody::Pending(pending)) => pending
                    .read()
                    .await
                    .map_err(|error| TransportFailure::Browser(CallFailure(error)))?,
            };
            match finished {
                FinishedBody::Whole(bytes) => Ok(Some(Bytes::from(bytes))),
                // The driver names the body cut (ADR 0118).
                FinishedBody::Cut { .. } => Err(TransportFailure::ConnectionClosed),
            }
        })
    }

    fn abort(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            if let Some(FetchedBody::Pending(pending)) = self.body.take() {
                pending.abort().await;
            }
        })
    }

    fn observation_time(&self) -> ObservationTime {
        self.observation
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use bytes::Bytes;
    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_page::page_value::{
        EngineFetched, FetchObservation, FetchedBody, FinishedBody, Opening, PendingBody,
        PendingBodyDriver,
    };
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use url::Url;

    use super::sent_from_engine_fetched;
    use crate::driver::{
        FetchBounds, Hop, Reuse, Sending, Sent, Transport, TransportFailure, fetch,
    };
    use crate::sync::{AtomicBool, AtomicU64, Ordering};

    struct HandedTransport(FetchObservation);

    impl Transport for HandedTransport {
        fn tier(&self) -> FetchTier {
            FetchTier::BrowserFetch
        }

        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let url = hop.url.to_string();
            let observation = self.0;
            Box::pin(async move {
                Ok(sent_from_engine_fetched(EngineFetched {
                    url,
                    status: 200,
                    headers: vec![("content-type".to_owned(), "text/html".to_owned())],
                    body: FetchedBody::Whole(b"<p>browser-fetch</p>".to_vec()),
                    forwarded: false,
                    observation,
                }))
            })
        }
    }

    /// Regression for #4900 (R4 B1): `BrowserFetch` (`sent_from_engine_fetched`
    /// + `Handed::observation_time`) propagates `FetchObservation::At(recorded_at)`
    /// and `Unknown` into `driver::fetch`'s `Fetched.observed_at` (and
    /// `ResponseOrigin::ResponseRecording`) without leaking `clock.wall()`.
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-memory Handed body with deterministic Clock::paused()"
    )]
    #[tokio::test]
    async fn browser_fetch_transport_preserves_observation_time_through_handed_body() {
        let live_now = UNIX_EPOCH + Duration::from_hours(500_000);
        let recorded_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let clock = Clock::paused(live_now);
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let hop = Hop::get(Url::parse("https://example.test/observed").unwrap());

        let dated = fetch(
            &HandedTransport(FetchObservation::At(recorded_at)),
            &hop,
            &bounds,
            &clock,
        )
        .await
        .expect("dated browser_fetch succeeds");
        assert_eq!(
            dated.observed_at,
            Some(recorded_at),
            "dated browser_fetch replay must preserve recorded_at, not clock.wall()"
        );
        assert_eq!(
            dated.origin,
            Some(ResponseOrigin::ResponseRecording { recorded_at }),
        );

        let undated = fetch(
            &HandedTransport(FetchObservation::Unknown),
            &hop,
            &bounds,
            &clock,
        )
        .await
        .expect("undated browser_fetch succeeds");
        assert_eq!(
            undated.observed_at, None,
            "undated browser_fetch replay must return None, never clock.wall()"
        );
        assert_eq!(undated.origin, None);

        let live = fetch(
            &HandedTransport(FetchObservation::Live),
            &hop,
            &bounds,
            &clock,
        )
        .await
        .expect("live browser_fetch succeeds");
        let live_observed = live
            .observed_at
            .expect("live browser_fetch must resolve via clock");
        assert!(
            live_observed >= live_now && live_observed < live_now + Duration::from_secs(60),
            "live browser_fetch observation {live_observed:?} should be near {live_now:?}"
        );
        assert_eq!(live.origin, None);
    }

    #[derive(Default)]
    struct PendingSpy {
        reads: AtomicU64,
        aborts: AtomicU64,
        dropped_unread: AtomicBool,
    }

    struct ScriptedPendingDriver {
        outcome: Option<Result<FinishedBody, CallError>>,
        spy: Arc<PendingSpy>,
    }

    impl ScriptedPendingDriver {
        fn new(outcome: Result<FinishedBody, CallError>) -> (PendingBody, Arc<PendingSpy>) {
            let spy = Arc::new(PendingSpy::default());
            let driver = Self {
                outcome: Some(outcome),
                spy: Arc::clone(&spy),
            };
            (PendingBody::new(Box::new(driver)), spy)
        }
    }

    impl PendingBodyDriver for ScriptedPendingDriver {
        fn read(mut self: Box<Self>) -> Opening<'static, Result<FinishedBody, CallError>> {
            self.spy.reads.fetch_add(1, Ordering::AcqRel);
            let outcome = self
                .outcome
                .take()
                .expect("invariant: scripted pending driver read at most once");
            Box::pin(async move { outcome })
        }

        fn abort(mut self: Box<Self>) -> Opening<'static, ()> {
            self.spy.aborts.fetch_add(1, Ordering::AcqRel);
            let _ = self.outcome.take();
            Box::pin(async {})
        }
    }

    impl Drop for ScriptedPendingDriver {
        fn drop(&mut self) {
            if self.outcome.is_some() {
                self.spy.dropped_unread.store(true, Ordering::Release);
            }
        }
    }

    fn engine_fetched(body: FetchedBody, observation: FetchObservation) -> EngineFetched {
        EngineFetched {
            url: "https://example.test/hop".to_owned(),
            status: 200,
            headers: vec![("content-type".to_owned(), "text/html".to_owned())],
            body,
            forwarded: false,
            observation,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-memory Handed body without I/O"
    )]
    #[tokio::test]
    async fn handed_ready_whole_and_cut_bodies_map_to_bytes_and_connection_closed() {
        let mut whole = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Whole(b"<p>ready</p>".to_vec()),
            FetchObservation::Live,
        ));
        assert_eq!(
            whole.body.chunk().await.expect("ready whole returns bytes"),
            Some(Bytes::from_static(b"<p>ready</p>"))
        );
        assert_eq!(
            whole.body.chunk().await.expect("second chunk ends stream"),
            None
        );
        whole.body.abort().await;

        let mut cut = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Cut {
                received: 12,
                expected: Some(100),
            },
            FetchObservation::Live,
        ));
        assert!(matches!(
            cut.body.chunk().await,
            Err(TransportFailure::ConnectionClosed)
        ));
        assert_eq!(
            cut.body.chunk().await.expect("exhausted cut ends stream"),
            None
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-memory PendingBodyDriver with deterministic Clock::paused()"
    )]
    #[tokio::test]
    async fn handed_paused_whole_and_cut_bodies_resolve_through_pending_body_read() {
        struct PausedTransport {
            pending: crate::sync::Mutex<Option<PendingBody>>,
            observation: FetchObservation,
        }

        impl Transport for PausedTransport {
            fn tier(&self) -> FetchTier {
                FetchTier::BrowserFetch
            }

            fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
                let pending = self
                    .pending
                    .lock()
                    .take()
                    .expect("invariant: PausedTransport called once");
                let observation = self.observation;
                let url = hop.url.to_string();
                Box::pin(async move {
                    Ok(sent_from_engine_fetched(EngineFetched {
                        url,
                        status: 200,
                        headers: vec![("content-type".to_owned(), "text/html".to_owned())],
                        body: FetchedBody::Pending(pending),
                        forwarded: true,
                        observation,
                    }))
                })
            }
        }

        let live_now = UNIX_EPOCH + Duration::from_hours(500_000);
        let recorded_at = UNIX_EPOCH + Duration::from_secs(1_700_000_123);
        let clock = Clock::paused(live_now);
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let hop = Hop::get(Url::parse("https://example.test/paused").unwrap());

        let (pending_whole, whole_spy) =
            ScriptedPendingDriver::new(Ok(FinishedBody::Whole(b"<p>paused</p>".to_vec())));
        let transport = PausedTransport {
            pending: crate::sync::Mutex::new(Some(pending_whole)),
            observation: FetchObservation::At(recorded_at),
        };
        let fetched = fetch(&transport, &hop, &bounds, &clock)
            .await
            .expect("paused whole fetch succeeds");
        assert_eq!(fetched.body.as_ref(), b"<p>paused</p>");
        assert_eq!(fetched.observed_at, Some(recorded_at));
        assert_eq!(
            fetched.origin,
            Some(ResponseOrigin::ResponseRecording { recorded_at })
        );
        assert!(fetched.forwarded);
        assert_eq!(whole_spy.reads.load(Ordering::Acquire), 1);
        assert_eq!(whole_spy.aborts.load(Ordering::Acquire), 0);
        assert!(!whole_spy.dropped_unread.load(Ordering::Acquire));

        let (pending_cut, cut_spy) = ScriptedPendingDriver::new(Ok(FinishedBody::Cut {
            received: 5,
            expected: Some(50),
        }));
        let mut sent_cut = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Pending(pending_cut),
            FetchObservation::Live,
        ));
        assert!(matches!(
            sent_cut.body.chunk().await,
            Err(TransportFailure::ConnectionClosed)
        ));
        assert_eq!(cut_spy.reads.load(Ordering::Acquire), 1);
        assert_eq!(cut_spy.aborts.load(Ordering::Acquire), 0);
        assert!(!cut_spy.dropped_unread.load(Ordering::Acquire));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-memory PendingBodyDriver without I/O"
    )]
    #[tokio::test]
    async fn handed_paused_read_error_propagates_as_browser_transport_failure() {
        let (pending, spy) = ScriptedPendingDriver::new(Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "browser body decode failed",
        )));
        let mut sent = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Pending(pending),
            FetchObservation::Live,
        ));
        let err = sent
            .body
            .chunk()
            .await
            .expect_err("read error must propagate");
        match err {
            TransportFailure::Browser(failure) => {
                assert_eq!(failure.0.message(), "browser body decode failed");
            }
            other => panic!("expected TransportFailure::Browser, got {other:?}"),
        }
        assert_eq!(spy.reads.load(Ordering::Acquire), 1);
        assert_eq!(spy.aborts.load(Ordering::Acquire), 0);
        assert!(!spy.dropped_unread.load(Ordering::Acquire));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives in-memory PendingBodyDriver without I/O"
    )]
    #[tokio::test]
    async fn handed_paused_explicit_abort_and_unread_drop_cleanup_without_reading() {
        let (pending_abort, abort_spy) =
            ScriptedPendingDriver::new(Ok(FinishedBody::Whole(b"never-read".to_vec())));
        let mut sent_abort = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Pending(pending_abort),
            FetchObservation::Live,
        ));
        sent_abort.body.abort().await;
        assert_eq!(abort_spy.reads.load(Ordering::Acquire), 0);
        assert_eq!(abort_spy.aborts.load(Ordering::Acquire), 1);
        assert!(!abort_spy.dropped_unread.load(Ordering::Acquire));
        assert_eq!(
            sent_abort
                .body
                .chunk()
                .await
                .expect("chunk after abort ends stream"),
            None
        );
        assert_eq!(abort_spy.reads.load(Ordering::Acquire), 0);

        let (pending_drop, drop_spy) =
            ScriptedPendingDriver::new(Ok(FinishedBody::Whole(b"dropped-unread".to_vec())));
        let sent_drop = sent_from_engine_fetched(engine_fetched(
            FetchedBody::Pending(pending_drop),
            FetchObservation::Live,
        ));
        drop(sent_drop);
        assert_eq!(drop_spy.reads.load(Ordering::Acquire), 0);
        assert_eq!(drop_spy.aborts.load(Ordering::Acquire), 0);
        assert!(drop_spy.dropped_unread.load(Ordering::Acquire));
    }
}
