//! The HTTP tier's transport answering from the Run's `ResponseSource`
//! (ADR 0046): a fresh response the Response cache holds is served with no
//! request; a stale one is revalidated, its request sent with the
//! cache's `If-None-Match` and `If-Modified-Since`, and a 304 answering
//! them serves the stored body; any other answer is sent on as it arrives,
//! its body kept beside the read and stored once it ended whole. A body
//! cut, decoded by a browser or reached under a certificate exception is
//! never stored. A Run whose source only sends, `cache.mode: off` with no
//! recording, sends on its transport alone and never opens the cache.
//!
//! Each hop is judged as it leaves: the driver has added the headers its
//! Session presents, a `Cookie` among them, which keeps a credentialed
//! request out of the public partition. A pool Session that sends its HTTP
//! itself keeps such a response in its own partition, which no other
//! Session reads and which leaves when it retires; the Run's own transport
//! has no keeper, so such a request is neither answered from the cache nor
//! stored there. The partition is the Run's person; the proxy's exit
//! country, the language and the device class stay empty until the Run's
//! Proxy and Identity profile give them. The Run's `Caching` is the
//! engine's, which the browser's interception asks alike, so an entry one
//! tier stored is served to the other.

use std::sync::Arc;

use crate::sync::Mutex;

use bytes::{Bytes, BytesMut};
use goodfetch_engine::response_cache::{CacheRequest, Caching, KeptOut, ResponseHead, Source};
use goodfetch_engine::response_recording::not_recorded_error;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;

use crate::driver::{
    Body, CallFailure, Finishing, Hop, ObservationTime, Reuse, Sending, Sent, Transport,
    TransportFailure,
};

/// One completed HTTP response held in memory until Block classification and
/// Page check pass (ADRs 0006 and 0046, issue 795).
struct PendingStore {
    caching: Arc<Caching>,
    request: CacheRequest,
    head: ResponseHead,
    body: Bytes,
}

/// Deferred Response cache entries and kept-out flag for one document fetch.
#[derive(Default)]
struct DeferredState {
    pending: Vec<PendingStore>,
    kept_out: bool,
}

/// Completed responses of one document fetch waiting for post-load checks
/// before entering the Response cache (ADRs 0006 and 0046, issue 795).
#[derive(Clone, Default)]
pub(crate) struct DeferredStores(Arc<Mutex<DeferredState>>);

impl DeferredStores {
    fn push(&self, pending: PendingStore) {
        let mut state = self.0.lock();
        if !state.kept_out {
            state.pending.push(pending);
        }
    }

    /// Marks the document kept out (Block cause or failed Page check) and
    /// drops any held responses so they never enter the Response cache.
    pub(crate) fn keep_out(&self) {
        let mut state = self.0.lock();
        state.kept_out = true;
        state.pending.clear();
    }

    /// Commits every held response to the Response cache unless marked kept
    /// out by Block classification or Page check.
    pub(crate) async fn commit(&self) {
        let pending = {
            let mut state = self.0.lock();
            if state.kept_out {
                state.pending.clear();
                return;
            }
            std::mem::take(&mut state.pending)
        };
        for entry in pending {
            entry
                .caching
                .store(&entry.request, &entry.head, entry.body)
                .await;
        }
    }
}

/// `transport` answering from `caching`'s sources first.
pub fn over(caching: &Arc<Caching>, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
    Arc::new(Cached {
        transport,
        caching: Arc::clone(caching),
        deferred: None,
    })
}

/// `transport` answering from `caching`'s sources first, holding completed
/// responses in `deferred` until the caller commits them after Block
/// classification and Page check pass (ADRs 0006 and 0046, issue 795).
pub(crate) fn over_deferred(
    caching: &Arc<Caching>,
    transport: Arc<dyn Transport>,
    deferred: DeferredStores,
) -> Arc<dyn Transport> {
    Arc::new(Cached {
        transport,
        caching: Arc::clone(caching),
        deferred: Some(deferred),
    })
}

/// `sent`, the answer to `request`, its body kept as it is read and stored
/// in `caching` (and/or recorded when in `mode: "record"`) once it ends.
fn kept(
    caching: &Arc<Caching>,
    deferred: Option<&DeferredStores>,
    request: CacheRequest,
    sent: Sent,
    in_effect: bool,
) -> Sent {
    let head = ResponseHead {
        status: sent.status,
        headers: sent.headers.as_pairs().to_vec(),
    };
    let kept_out = in_effect.then_some(KeptOut::Effect).or_else(|| {
        (sent.certificate_exception.is_some() || sent.custom_tls)
            .then_some(KeptOut::CertificateException)
    });
    let store_in_cache = !sent.decoded && caching.stores(&request, &head, kept_out);
    let record_live = caching.recording();
    if !store_in_cache && !record_live {
        return sent;
    }
    Sent {
        body: Box::new(Teed {
            body: sent.body,
            read: BytesMut::new(),
            ended: false,
            storing: Some(Storing {
                caching: Arc::clone(caching),
                deferred: deferred.cloned(),
                request,
                head,
                store_in_cache,
                record_live,
            }),
        }),
        ..sent
    }
}

/// A transport answering from a Run's sources before it sends.
struct Cached {
    transport: Arc<dyn Transport>,
    caching: Arc<Caching>,
    deferred: Option<DeferredStores>,
}

impl Transport for Cached {
    crate::driver::delegate_transport_meta!(transport, presents);

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let caching = &self.caching;
            let in_effect = caching.in_effect();
            let request = CacheRequest::new(
                hop.method.as_str(),
                &hop.url,
                hop.headers.as_pairs(),
                hop.body.clone().unwrap_or_default(),
            );
            let stale = match caching
                .source(&request, in_effect.then_some(KeptOut::Effect))
                .await
            {
                Source::Routed(served) => {
                    return Ok(whole(served.head, served.body, None, ObservationTime::Live));
                }
                Source::Recorded {
                    served,
                    recorded_at,
                } => {
                    let origin = recorded_at
                        .map(|recorded_at| ResponseOrigin::ResponseRecording { recorded_at });
                    let observed_at =
                        recorded_at.map_or(ObservationTime::Unknown, ObservationTime::At);
                    return Ok(whole(
                        served.head.clone(),
                        served.body.clone(),
                        origin,
                        observed_at,
                    ));
                }
                Source::RecordedCut(served) => {
                    return Ok(cut_body(served.head.clone(), served.body.clone()));
                }
                Source::NotRecorded(miss) => {
                    return Err(TransportFailure::Recorded(CallFailure(not_recorded_error(
                        &miss,
                    ))));
                }
                Source::Fresh(hit) => {
                    let observed_at = ObservationTime::At(hit.fetched_at);
                    return Ok(whole(
                        hit.head,
                        hit.body,
                        Some(ResponseOrigin::ResponseCache {
                            fetched_at: hit.fetched_at,
                            run_id: hit.run_id,
                        }),
                        observed_at,
                    ));
                }
                Source::Network => {
                    let sent = self.transport.send(hop, reuse).await?;
                    return Ok(kept(
                        caching,
                        self.deferred.as_ref(),
                        request,
                        sent,
                        in_effect,
                    ));
                }
                Source::Stale(stale) => stale,
            };
            let mut conditional = hop.clone();
            conditional.headers.retain(|name, _| {
                !stale
                    .conditions
                    .iter()
                    .any(|(condition, _)| name.eq_ignore_ascii_case(condition))
            });
            conditional.headers.extend(stale.conditions.iter().cloned());
            let sent = self.transport.send(&conditional, reuse).await?;
            if sent.status != 304 {
                return Ok(kept(
                    caching,
                    self.deferred.as_ref(),
                    request,
                    sent,
                    in_effect,
                ));
            }
            let head = ResponseHead {
                status: sent.status,
                headers: sent.headers.as_pairs().to_vec(),
            };
            if let Some(hit) = caching.revalidated(stale, &request, &head).await {
                let observed_at = ObservationTime::At(hit.fetched_at);
                return Ok(Sent {
                    reused: sent.reused,
                    ..whole(
                        hit.head,
                        hit.body,
                        Some(ResponseOrigin::ResponseCache {
                            fetched_at: hit.fetched_at,
                            run_id: hit.run_id,
                        }),
                        observed_at,
                    )
                });
            }
            // The entry or its body is gone: the request is sent again
            // without the conditions, as the site was asked.
            drop(sent);
            let sent = self.transport.send(hop, reuse).await?;
            Ok(kept(
                caching,
                self.deferred.as_ref(),
                request,
                sent,
                in_effect,
            ))
        })
    }
}

/// `head` and `body` as a hop's answer, its body whole.
fn whole(
    head: ResponseHead,
    body: Bytes,
    origin: Option<ResponseOrigin>,
    observed_at: ObservationTime,
) -> Sent {
    Sent {
        status: head.status,
        headers: head.headers.into_iter().collect(),
        body: Box::new(Whole {
            body: Some(body).filter(|body| !body.is_empty()),
            observed_at,
        }),
        reused: false,
        decoded: false,
        certificate_exception: None,
        custom_tls: false,
        origin,
        forwarded: false,
    }
}

/// `head` and `body` as a hop's answer whose body broke off: yields its
/// recorded bytes, then fails with `ConnectionClosed` so the driver reports
/// `response_truncated` (ADR 0118).
fn cut_body(head: ResponseHead, body: Bytes) -> Sent {
    Sent {
        status: head.status,
        headers: head.headers.into_iter().collect(),
        body: Box::new(Cut(Some(body).filter(|body| !body.is_empty()))),
        reused: false,
        decoded: false,
        certificate_exception: None,
        custom_tls: false,
        origin: None,
        forwarded: false,
    }
}

/// A body served whole from a source.
struct Whole {
    body: Option<Bytes>,
    observed_at: ObservationTime,
}

impl Body for Whole {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let next = self.body.take();
        Box::pin(async move { Ok(next) })
    }

    fn observation_time(&self) -> ObservationTime {
        self.observed_at
    }
}

/// A recorded body marked truncated: yields any partial bytes then reports
/// a closed connection.
struct Cut(Option<Bytes>);

impl Body for Cut {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let next = self.0.take();
        Box::pin(async move {
            match next {
                Some(bytes) => Ok(Some(bytes)),
                None => Err(TransportFailure::ConnectionClosed),
            }
        })
    }
}

/// What a body stores and/or records once it ends.
struct Storing {
    caching: Arc<Caching>,
    deferred: Option<DeferredStores>,
    request: CacheRequest,
    head: ResponseHead,
    store_in_cache: bool,
    record_live: bool,
}

/// A body read on, its bytes kept until the driver finishes decoding it
/// whole (when they are stored and/or recorded) or it breaks off (when a
/// recording Run records the cut response with `WARC-Truncated: disconnect`
/// and the cache stores nothing).
struct Teed {
    body: Box<dyn Body>,
    read: BytesMut,
    ended: bool,
    storing: Option<Storing>,
}

impl Body for Teed {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async move {
            match self.body.chunk().await {
                Ok(Some(chunk)) => {
                    self.read.extend_from_slice(&chunk);
                    Ok(Some(chunk))
                }
                Ok(None) => {
                    self.ended = true;
                    Ok(None)
                }
                Err(error) => {
                    if let Some(storing) = self.storing.take()
                        && storing.record_live
                    {
                        let body = std::mem::take(&mut self.read).freeze();
                        storing
                            .caching
                            .record(storing.request, storing.head, body, true)
                            .await;
                    }
                    Err(error)
                }
            }
        })
    }

    fn finish(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.finish().await;
            if !self.ended {
                return;
            }
            if let Some(storing) = self.storing.take() {
                let body = std::mem::take(&mut self.read).freeze();
                if storing.record_live {
                    storing
                        .caching
                        .record(
                            storing.request.clone(),
                            storing.head.clone(),
                            body.clone(),
                            false,
                        )
                        .await;
                }
                if storing.store_in_cache {
                    if let Some(deferred) = storing.deferred {
                        deferred.push(PendingStore {
                            caching: storing.caching,
                            request: storing.request,
                            head: storing.head,
                            body,
                        });
                    } else {
                        storing
                            .caching
                            .store(&storing.request, &storing.head, body)
                            .await;
                    }
                }
            }
        })
    }

    fn truncated(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.truncated().await;
            if let Some(storing) = self.storing.take()
                && storing.record_live
            {
                let body = std::mem::take(&mut self.read).freeze();
                storing
                    .caching
                    .record(storing.request, storing.head, body, true)
                    .await;
            }
        })
    }

    fn abort(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.abort().await;
        })
    }

    fn protocol(&self) -> Option<&'static str> {
        self.body.protocol()
    }

    fn observation_time(&self) -> ObservationTime {
        self.body.observation_time()
    }
}

#[cfg(test)]
mod tests;
