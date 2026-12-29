//! The primitives of the page a Session's request is sent from under the
//! browser-fetch tier (ADRs 0020 and 0118): the page made to send that
//! request alone, its document load started, the events it follows until
//! the load ends, and the body of a paused response read from the
//! browser's stream of it, chunk by chunk, which the interception's Route
//! fetches read too.

use data_encoding::DecodeError;
use goodfetch_cdp::Subscription;
use goodfetch_cdp::generated::{emulation, fetch, io, network, page};
use goodfetch_engine::CallError;
use goodfetch_engine::net_error::NetError;
use goodfetch_protocol::page::emulation::{DeviceScaleFactor, Viewport};

use super::CdpPage;
use super::driver::cdp_response;
use super::paused::{AuthChallenge, LoadingFailed, NotTaken, PausedRequest};
use super::requests::PausedId;

/// Maximum raw body bytes whose Base64 fits in one CDP pipe frame (192 MiB for
/// a 256 MiB frame). Upper bound for the durable buffer cap on hidden
/// browser-fetch hop pages (`Network.configureDurableMessages`).
pub(crate) const MAX_DURABLE_BODY_BYTES: usize = goodfetch_cdp::MAX_FRAME / 4 * 3;

/// Returns the durable network buffer byte cap for a browser-fetch hop page
/// given `max_body_size` (`network.max_body_size`), bounded by
/// [`MAX_DURABLE_BODY_BYTES`].
pub(crate) fn durable_body_cap(max_body_size: u64) -> usize {
    usize::try_from(max_body_size)
        .unwrap_or(usize::MAX)
        .min(MAX_DURABLE_BODY_BYTES)
}

/// What the browser-fetch tier follows of its page's events.
#[derive(Debug)]
pub(crate) enum HopEvent {
    /// A request, or its response, paused.
    Paused(PausedRequest),
    /// A request was challenged.
    AuthRequired(AuthChallenge),
    /// Extra response metadata of the hop `network_id` from
    /// `Network.responseReceivedExtraInfo`: wire header byte length when
    /// `headersText` is non-empty, plus whether `headers` carried `Set-Cookie`
    /// (including on HTTP/2 where `headersText` is absent; #1615).
    ResponseExtra {
        network_id: String,
        header_encoded: Option<u64>,
        has_set_cookie: bool,
    },
    /// The response of the hop `network_id` arrived, from the network or,
    /// unless `from_the_network`, from the cache or a service worker, with
    /// `header_encoded` header bytes reported by CDP on
    /// `Network.responseReceived`.
    ResponseReceived {
        network_id: String,
        from_the_network: bool,
        header_encoded: u64,
    },
    /// Decoded body bytes arrived for `network_id`.
    DataReceived {
        network_id: String,
        data_length: u64,
    },
    /// The hop `network_id`'s body ended whole, after `encoded` bytes on
    /// the wire as the browser counts them.
    LoadingFinished { network_id: String, encoded: f64 },
    /// A request failed.
    LoadingFailed(LoadingFailed),
}

/// The events of one page the browser-fetch tier follows, each read from
/// the page's subscription once.
pub(crate) struct HopEvents {
    events: Subscription,
}

impl HopEvents {
    /// The next event the browser-fetch tier follows; `None` once the
    /// page's target went.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no event.
    pub(crate) async fn next(&mut self) -> Option<HopEvent> {
        while let Some(event) = self.events.next().await {
            if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
                return Some(HopEvent::Paused(PausedRequest::of(paused)));
            }
            if let Some(required) = event.read::<fetch::AuthRequiredEvent>() {
                return Some(HopEvent::AuthRequired(AuthChallenge::of(required)));
            }
            if let Some(extra) = event.read::<network::ResponseReceivedExtraInfoEvent>() {
                let header_encoded = extra
                    .headers_text
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .and_then(|text| u64::try_from(text.len()).ok());
                let has_set_cookie = extra
                    .headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("set-cookie"));
                if header_encoded.is_some() || has_set_cookie {
                    return Some(HopEvent::ResponseExtra {
                        network_id: extra.request_id,
                        header_encoded,
                        has_set_cookie,
                    });
                }
            }
            if let Some(received) = event.read::<network::ResponseReceivedEvent>() {
                return Some(HopEvent::ResponseReceived {
                    from_the_network: cdp_response::from_the_network(&received.response),
                    header_encoded: cdp_response::header_encoded_bytes(&received.response),
                    network_id: received.request_id,
                });
            }
            if let Some(data) = event.read::<network::DataReceivedEvent>() {
                return Some(HopEvent::DataReceived {
                    network_id: data.request_id,
                    data_length: u64::try_from(data.data_length).unwrap_or(0),
                });
            }
            if let Some(finished) = event.read::<network::LoadingFinishedEvent>() {
                return Some(HopEvent::LoadingFinished {
                    network_id: finished.request_id,
                    encoded: finished.encoded_data_length,
                });
            }
            if let Some(failed) = event.read::<network::LoadingFailedEvent>() {
                return Some(HopEvent::LoadingFailed(LoadingFailed(failed)));
            }
        }
        None
    }
}

/// The browser's stream of a paused response's body, until it is closed.
#[derive(Debug)]
pub(crate) struct BodyStream(String);

/// One chunk read from a [`BodyStream`].
#[derive(Debug)]
pub(crate) struct BodyChunk {
    /// Its bytes, after any content coding; an error when the browser gave
    /// them in Base64 that does not decode.
    pub(crate) bytes: Result<Vec<u8>, DecodeError>,
    /// Whether the stream ended with it.
    pub(crate) eof: bool,
}

impl CdpPage {
    /// The page's events the browser-fetch tier follows, from now.
    pub(crate) fn hop_events(&self) -> HopEvents {
        HopEvents {
            events: self.page.events(),
        }
    }

    /// Makes the page send one request alone, as a step of opening it: its
    /// scripts never run, borrowed pages get the default viewport so hidden
    /// hop targets without a window override do not stall on multi-megabyte
    /// plain-text bodies, no service worker answers its requests, durable
    /// buffers keep raw bodies outside Blink, and each request pauses before
    /// it leaves, the challenges the page answers too.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn isolate_opening(&self, max_body_size: u64) -> Result<(), CallError> {
        self.page
            .opening_command(&emulation::SetScriptExecutionDisabledParams { value: true })
            .await?;
        if self.page.access_info().borrowed {
            // Borrowed sessions skip `Emulation.setDeviceMetricsOverride` in
            // `prepare_page` so user tabs stay untouched. On a hidden hop
            // target, full Chromium without an explicit viewport stalls
            // (~14s-60s) laying out >16 MiB single-line plain-text responses,
            // while an extreme synthetic width freezes `chrome-headless-shell`
            // and leaks abnormal `Sec-CH-Viewport-Width` Client Hints. Applying
            // the realistic default viewport (1280x720) to borrowed hop targets
            // keeps loads fast (~2-4s) on both full Chrome and
            // `chrome-headless-shell` without clobbering managed Session
            // emulation or affecting user tabs.
            self.page
                .opening_command(&emulation::SetDeviceMetricsOverrideParams {
                    width: i64::from(Viewport::DEFAULT.width),
                    height: i64::from(Viewport::DEFAULT.height),
                    device_scale_factor: DeviceScaleFactor::DEFAULT.get(),
                    mobile: false,
                    scale: None,
                    screen_width: None,
                    screen_height: None,
                    position_x: None,
                    position_y: None,
                    dont_set_visible_size: None,
                    screen_orientation: None,
                    viewport: None,
                    display_feature: None,
                    device_posture: None,
                    scrollbar_type: None,
                    screen_orientation_lock_emulation: None,
                    viewport_meta: None,
                    text_layout_mode: None,
                })
                .await?;
        }
        self.page
            .opening_command(&network::SetBypassServiceWorkerParams { bypass: true })
            .await?;
        let max_bytes = i64::try_from(durable_body_cap(max_body_size))
            .expect("invariant: durable_body_cap fits in i64");
        self.page
            .opening_command(&network::ConfigureDurableMessagesParams {
                max_total_buffer_size: Some(max_bytes),
                max_resource_buffer_size: Some(max_bytes),
            })
            .await?;
        self.page
            .opening_command(&fetch::EnableParams {
                patterns: Some(vec![fetch::RequestPattern {
                    url_pattern: Some("*".to_owned()),
                    resource_type: None,
                    request_stage: Some(fetch::RequestStage::Request),
                }]),
                handle_auth_requests: self.page.answers_authentication().then_some(true),
            })
            .await
            .map(drop)
    }

    /// Toggles the page's HTTP cache (`Network.setCacheDisabled`) so a tier
    /// race's navigation bypasses Chrome's HTTP cache lock behind its
    /// in-flight browser-fetch for the same URL (ADR 0040; issue 1630).
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn set_cache_disabled(&self, cache_disabled: bool) -> Result<(), CallError> {
        self.page
            .opening_command(&network::SetCacheDisabledParams { cache_disabled })
            .await
            .map(drop)
    }

    /// Stops the engine page's document parser and blocks any further network
    /// request inside Chromium's network stack (`Network.setBlockedURLs` +
    /// `Page.stopLoading`), cancelling any subresource paused in `Fetch` so
    /// `Target.closeTarget` cannot resume it onto the wire (issue 1636).
    pub(crate) async fn stop_subresources(&self) {
        let _ = self
            .page
            .command(&network::SetBlockedURLsParams {
                url_patterns: None,
                urls: Some(vec!["*".to_owned()]),
            })
            .await;
        let _ = self.page.command(&page::StopLoadingParams {}).await;
    }

    /// Starts a load of `url` as the main frame's document: answers the
    /// browser's network error when it refused the load before it reached
    /// the network, as it does a URL no load may go to.
    ///
    /// # Errors
    ///
    /// [`NotTaken`] when the page went first.
    pub(crate) async fn load_document(&self, url: &str) -> Result<Option<NetError>, NotTaken> {
        let navigated = self
            .page
            .command(&page::NavigateParams {
                url: url.to_owned(),
                referrer: None,
                transition_type: None,
                frame_id: None,
                referrer_policy: None,
            })
            .await
            .map_err(NotTaken)?;
        Ok(navigated.error_text.as_deref().map(NetError::of))
    }

    /// Takes the body of the response paused at `id` as a stream the
    /// browser reads it from, after any content coding. The paused
    /// response cannot be sent on as it came after.
    ///
    /// # Errors
    ///
    /// [`NotTaken`] when the browser gives no stream of it, or the
    /// response or the page went first.
    pub(crate) async fn take_body_stream(&self, id: &PausedId) -> Result<BodyStream, NotTaken> {
        let taken = self
            .page
            .command(&fetch::TakeResponseBodyAsStreamParams {
                request_id: id.as_str().to_owned(),
            })
            .await
            .map_err(NotTaken)?;
        Ok(BodyStream(taken.stream))
    }

    /// Reads at most `size` bytes more of `stream`.
    ///
    /// # Errors
    ///
    /// [`NotTaken`] when the stream broke off, or the page went first.
    pub(crate) async fn read_body_stream(
        &self,
        stream: &BodyStream,
        size: u32,
    ) -> Result<BodyChunk, NotTaken> {
        let chunk = self
            .page
            .command(&io::ReadParams {
                handle: stream.0.clone(),
                offset: None,
                size: Some(i64::from(size)),
            })
            .await
            .map_err(NotTaken)?;
        Ok(BodyChunk {
            bytes: cdp_response::bytes_of(chunk.data, chunk.base64_encoded == Some(true)),
            eof: chunk.eof,
        })
    }

    /// Closes `stream`, so the browser holds none of the body more.
    ///
    /// # Errors
    ///
    /// [`NotTaken`] when it was closed already, or the page went first.
    pub(crate) async fn close_body_stream(&self, stream: BodyStream) -> Result<(), NotTaken> {
        self.taken(&io::CloseParams { handle: stream.0 }).await
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_test_support::runtime;
    use serde_json::json;

    use super::{CdpPage, HopEvent};
    use crate::cdp::driver::{PageDriver, replay};

    #[test]
    fn hop_events_emits_response_header_bytes_only_for_non_empty_headers_text() {
        runtime().block_on(async {
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection);
            let reading = driver.reading(None);
            let mut events = CdpPage::of(&driver).hop_events();
            let headers = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

            let ((), ()) = tokio::join!(
                async {
                    played
                        .send(&[
                            // HTTP/2 response with absent headersText: skipped.
                            replay::event(
                                "Network.responseReceivedExtraInfo",
                                json!({
                                    "requestId": "req-1",
                                    "blockedCookies": [],
                                    "headers": {},
                                    "resourceIPAddressSpace": "Public",
                                    "statusCode": 200
                                }),
                            ),
                            // Empty headersText: skipped.
                            replay::event(
                                "Network.responseReceivedExtraInfo",
                                json!({
                                    "requestId": "req-1",
                                    "blockedCookies": [],
                                    "headers": {},
                                    "resourceIPAddressSpace": "Public",
                                    "statusCode": 200,
                                    "headersText": ""
                                }),
                            ),
                            // HTTP/1.1 raw wire headers: emitted with exact byte length.
                            replay::event(
                                "Network.responseReceivedExtraInfo",
                                json!({
                                    "requestId": "req-1",
                                    "blockedCookies": [],
                                    "headers": {},
                                    "resourceIPAddressSpace": "Public",
                                    "statusCode": 200,
                                    "headersText": headers
                                }),
                            ),
                        ])
                        .await;
                    let first = events.next().await.expect("expected ResponseExtra");
                    assert!(
                        matches!(
                            first,
                            HopEvent::ResponseExtra {
                                ref network_id,
                                header_encoded: Some(header_encoded),
                                has_set_cookie: false,
                            } if network_id == "req-1"
                                && header_encoded == u64::try_from(headers.len()).expect("fits")
                        ),
                        "expected ResponseExtra, got {first:?}"
                    );
                    drop(events);
                    drop(driver);
                    drop(played);
                },
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
        });
    }
}
