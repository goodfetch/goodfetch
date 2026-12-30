//! Discovery clicks on a browser page (issue 1087): finds links that exist
//! only in scripts (`onclick`, popups, `history.pushState`) by clicking each
//! matched element in document order through the guard (`check.js` by handle)
//! while the interception pipeline records and aborts navigations, popups and
//! unsafe requests (`method` not `GET`/`HEAD`/`OPTIONS`) unsent.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Locator, LocatorStep};
use serde::{Deserialize, Serialize};

use crate::guard::{self, Action, Request, SentMark, Window};
use crate::interception::DiscoveryCapture;
use crate::locator::{self, LocatorRef};
use crate::page_value::DiscoveredByClicking;
use crate::sessions::{OpenPage, PageEvent, Sessions};

/// Operation name passed to guard checks during discovery clicks.
const OPERATION: &str = "crawl_request.enqueue_links_by_clicking_elements";

/// Maximum wait after a click that produced no synchronous `pushState` for an
/// asynchronous navigation, popup attach or unsafe fetch to reach interception.
const QUIET_SETTLE: Duration = Duration::from_millis(200);

/// Maximum wait for an attached popup's first intercepted request to arrive.
const POPUP_SETTLE: Duration = Duration::from_secs(2);

/// Resolves every element matching `selector` and composed `steps` in document
/// order through `resolveLocator`, registers each in the guard world's target
/// map under a fresh handle, and returns those handles with the document's
/// current and base URLs.
const COLLECT_HANDLES: &str = r#"function({ selector, by, steps, test_id_attribute }, resolveLocator) {
  const world = globalThis;
  const KEY = Symbol.for("goodfetch.guard.targets");
  const NEXT = Symbol.for("goodfetch.guard.discovery_next_handle");
  const targets = (world[KEY] ??= new Map());
  let next = typeof world[NEXT] === "number" ? world[NEXT] : 1000000;
  let found;
  try {
    found = resolveLocator(document, selector, steps, undefined, by, test_id_attribute);
  } catch (error) {
    return {
      state: "invalid",
      selector: error?.goodfetchSelector ?? null,
      message: String(error?.message ?? error),
    };
  }
  const handles = [];
  for (const element of found) {
    const handle = next++;
    targets.set(handle, element);
    handles.push(handle);
  }
  world[NEXT] = next;
  return {
    state: "ok",
    handles,
    href: location.href,
    base_url: document.baseURI || location.href,
  };
}"#;

/// [`COLLECT_HANDLES`] with the canonical composed-locator resolver bound.
static COLLECT_HANDLES_SCRIPT: LazyLock<String> =
    LazyLock::new(|| locator::wrap_call_function(COLLECT_HANDLES));

/// Reads `location.href` after a click; if History API (`pushState` or
/// `replaceState`) moved it away from `original`, restores `original` and
/// returns the discovered URL, otherwise `null`.
const READ_AND_RESTORE_HREF: &str = r#"function({ original }) {
  const current = location.href;
  if (current !== original) {
    try { history.replaceState(history.state, "", original); } catch {}
    return current;
  }
  return null;
}"#;

/// Removes temporary discovery handles from the guard world's target map.
const CLEAR_HANDLES: &str = r#"function({ handles }) {
  const targets = globalThis[Symbol.for("goodfetch.guard.targets")];
  if (targets) {
    for (const handle of handles) targets.delete(handle);
  }
  return null;
}"#;

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Collected {
    Ok {
        handles: Vec<u64>,
        href: String,
        base_url: String,
    },
    Invalid {
        #[serde(default)]
        selector: Option<String>,
        message: String,
    },
}

/// Validates `locator` for discovery clicks, refusing frame-scoped locators
/// instead of silently dropping `locator.frames` and clicking the main frame.
pub(crate) fn validate_discovery_locator(locator: LocatorRef<'_>) -> Result<(), CallError> {
    locator::validate(locator)?;
    if !locator.frames.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`{OPERATION}` does not support frame locators; target elements in the page's main document",
            ),
        ));
    }
    Ok(())
}

/// Runs discovery clicks for `locator` on its open browser page.
pub(super) async fn run(
    sessions: &Sessions,
    page: &OpenPage,
    locator: &Locator,
    context: &CallContext,
) -> Result<DiscoveredByClicking, CallError> {
    validate_discovery_locator(LocatorRef::of(locator))?;
    let collected = collect(page, locator).await?;
    let (handles, original_href, base_url) = match collected {
        Collected::Ok {
            handles,
            href,
            base_url,
        } => (handles, href, base_url),
        Collected::Invalid { selector, message } => {
            return Err(locator::unparsed(selector.as_deref(), &message));
        }
    };

    let mut urls = Vec::new();
    let mut aborted = Vec::new();
    let mut refused = Vec::new();

    for (index, &handle) in handles.iter().enumerate() {
        let outcome = click_one(sessions, page, locator, handle, &original_href, context).await;
        match outcome {
            ClickOutcome::Clicked {
                urls: found,
                aborted: unsafe_reqs,
            } => {
                urls.extend(found);
                aborted.extend(unsafe_reqs);
            }
            ClickOutcome::Refused(error) => {
                refused.push((
                    u64::try_from(index).unwrap_or(u64::MAX),
                    error.code().to_owned(),
                    error.message().to_owned(),
                ));
            }
        }
    }

    clear_handles(page, &handles).await;
    Ok(DiscoveredByClicking {
        base_url,
        urls,
        aborted,
        refused,
    })
}

enum ClickOutcome {
    Clicked {
        urls: Vec<String>,
        aborted: Vec<(String, String)>,
    },
    Refused(CallError),
}

async fn click_one(
    sessions: &Sessions,
    page: &OpenPage,
    locator: &Locator,
    handle: u64,
    original_href: &str,
    context: &CallContext,
) -> ClickOutcome {
    let capture = DiscoveryCapture::new();
    let armed = page.owner.arm_discovery(Arc::clone(&capture));
    if let Err(error) = page.owner.ensure_fetch().await {
        drop(armed);
        return ClickOutcome::Refused(error);
    }
    let (limit, duration) = page.action_timeout.clone();
    let acted = page
        .life
        .call_gesture(context.acts_for_model(), |stop| {
            let request = Request {
                operation: OPERATION,
                locator: LocatorRef::of(locator),
                handle: Some(handle),
                action: Action::Click(crate::guard::ClickOptions::default()),
                force: false,
                window: Window {
                    limit,
                    duration,
                    spent: Duration::ZERO,
                    progress: Some(page.run.progress.clone()),
                },
                form: context.form(),
                hiding: page
                    .owner
                    .hidden(&page.run.trace, (&locator.page_id, &page.session)),
                owner: &page.owner,
                sent: SentMark {
                    window: &page.run.send_window,
                    lease: page.lease(),
                },
                human_input: None,
                test_id_attribute: &page.test_id_attribute,
                trace: page
                    .trace_capture
                    .as_ref()
                    .map(|stage| crate::guard::TraceAction {
                        stage,
                        page_id: &locator.page_id,
                        latest_frame: &page.latest_frame,
                    }),
                stop,
            };
            guard::act(&page.driver, request, &page.clock)
        })
        .await;
    if let Err(error) = acted {
        drop(armed);
        close_popups(sessions, &capture).await;
        return ClickOutcome::Refused(error);
    }

    let mut found_urls = Vec::new();
    let history_url = read_and_restore_href(page, original_href).await;
    let saw_history = if let Some(url) = history_url {
        found_urls.push(url);
        true
    } else {
        false
    };

    settle_capture(&capture, saw_history, &page.clock).await;
    drop(armed);

    let (captured_urls, captured_aborted, popups) = capture.take_all();
    found_urls.extend(captured_urls);
    for popup in popups {
        let _ = sessions.close_page(&popup, false).await;
    }
    ClickOutcome::Clicked {
        urls: found_urls,
        aborted: captured_aborted,
    }
}

async fn close_popups(sessions: &Sessions, capture: &DiscoveryCapture) {
    let (_, _, popups) = capture.take_all();
    for popup in popups {
        let _ = sessions.close_page(&popup, false).await;
    }
}

async fn settle_capture(capture: &DiscoveryCapture, saw_history: bool, clock: &Clock) {
    let mut changes = capture.subscribe();
    if !saw_history && !capture.has_activity() && capture.pending_popups() == 0 {
        tokio::select! {
            biased;
            _ = changes.changed() => {}
            () = clock.sleep(QUIET_SETTLE) => {}
        }
    }
    if capture.pending_popups() > 0 {
        let deadline = clock.now() + POPUP_SETTLE;
        while capture.pending_popups() > 0 {
            let remaining = deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                break;
            }
            tokio::select! {
                biased;
                res = changes.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                () = clock.sleep(remaining) => break,
            }
        }
    }
}

async fn collect(page: &OpenPage, locator: &Locator) -> Result<Collected, CallError> {
    #[derive(Serialize)]
    struct CollectArgument<'a> {
        selector: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        by: Option<&'a goodfetch_protocol::page::LocatorBy>,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        steps: &'a [LocatorStep],
        #[serde(skip_serializing_if = "Option::is_none")]
        test_id_attribute: Option<&'a str>,
    }
    let test_id_attribute = (page.test_id_attribute.as_ref()
        != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
        .then_some(page.test_id_attribute.as_ref());
    page.life
        .call(PageEvent::Read, async {
            page.owner
                .reads()
                .await?
                .in_page_typed::<_, Collected>(
                    &COLLECT_HANDLES_SCRIPT,
                    &CollectArgument {
                        selector: &locator.selector,
                        by: locator.by.as_ref(),
                        steps: &locator.steps,
                        test_id_attribute,
                    },
                    OPERATION,
                )
                .await
        })
        .await?
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                "unreadable discovery-click handle collection result: missing value",
            )
        })
}

async fn read_and_restore_href(page: &OpenPage, original: &str) -> Option<String> {
    #[derive(Serialize)]
    struct OriginalArgument<'a> {
        original: &'a str,
    }
    page.life
        .call(PageEvent::Read, async {
            page.owner
                .reads()
                .await?
                .in_page_if_readable::<_, String>(
                    READ_AND_RESTORE_HREF,
                    &OriginalArgument { original },
                    OPERATION,
                )
                .await
        })
        .await
        .ok()
        .flatten()
}

async fn clear_handles(page: &OpenPage, handles: &[u64]) {
    #[derive(Serialize)]
    struct HandlesArgument<'a> {
        handles: &'a [u64],
    }
    if handles.is_empty() {
        return;
    }
    let _ = page
        .life
        .call(PageEvent::Read, async {
            page.owner
                .reads()
                .await?
                .in_page_if_readable::<_, serde::de::IgnoredAny>(
                    CLEAR_HANDLES,
                    &HandlesArgument { handles },
                    OPERATION,
                )
                .await
        })
        .await;
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::page::{FrameLocator, Locator, PageId};

    use super::validate_discovery_locator;
    use crate::locator::LocatorRef;

    #[test]
    fn discovery_refuses_frame_locators_instead_of_falling_back_to_main_frame() {
        let page_id = PageId("page-1".to_owned());
        let plain = Locator::new(page_id.clone(), "a.card");
        assert!(validate_discovery_locator(LocatorRef::of(&plain)).is_ok());

        for frame_locator in [
            FrameLocator::new(page_id.clone(), Some("#frame")).locator("a.card"),
            FrameLocator::new(page_id, None).locator("a.card"),
        ] {
            let err = validate_discovery_locator(LocatorRef::of(&frame_locator))
                .expect_err("frame locator must be refused by discovery clicks");
            assert_eq!(err.code(), "invalid_params");
            assert!(
                err.message().contains("does not support frame locators"),
                "unexpected message: {}",
                err.message()
            );
        }
    }
}
