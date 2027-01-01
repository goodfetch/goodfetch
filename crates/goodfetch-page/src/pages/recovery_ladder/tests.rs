use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_test_support::runtime;
use serde_json::{Value, json};

use super::current_page_for_rejudge;
use crate::cdp::driver::replay::{self, FRAME};
use crate::live_run::played_page;
use crate::page_navigation::Destination;

fn frame_tree_answer(command: &Value, loader: &str, url: &str, fragment: Option<&str>) -> Value {
    let mut frame = json!({
        "id": FRAME,
        "loaderId": loader,
        "url": url,
        "domainAndRegistry": "site.test",
        "securityOrigin": "https://site.test",
        "mimeType": "text/html",
        "secureContextType": "Secure",
        "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": [],
    });
    if let Some(fragment) = fragment {
        frame["urlFragment"] = json!(fragment);
    }
    replay::answer(command, json!({ "frameTree": { "frame": frame } }))
}

fn resolve_with_frame_tree(
    target: &str,
    frame_loader: &str,
    frame_url: &str,
    frame_fragment: Option<&str>,
) -> Option<(PageResponse, Option<String>)> {
    runtime().block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-recovery".to_owned());
        let resolved = {
            let fut = current_page_for_rejudge(&driver, &page_id, Destination::Url(target));
            tokio::pin!(fut);

            let command = tokio::select! {
                biased;
                command = played.command() => command,
                _ = &mut fut => panic!("resolved before Page.getFrameTree answer"),
                () = &mut connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(command["method"], "Page.getFrameTree");
            played
                .send(&[frame_tree_answer(
                    &command,
                    frame_loader,
                    frame_url,
                    frame_fragment,
                )])
                .await;

            tokio::select! {
                biased;
                resolved = &mut fut => resolved,
                () = &mut connection => panic!("CDP connection ended unexpectedly"),
            }
        };
        drop((driver, played));
        connection.await;
        resolved
    })
}

/// After a login handler reloads or redirects back to the same target URL,
/// `current_page_for_rejudge` reads the live main-frame `loaderId` directly
/// from `Page.getFrameTree` instead of matching a stale pre-login loader by
/// URL equality.
#[test]
fn current_page_for_rejudge_reads_live_loader_id_after_same_url_reload() {
    let (response, loader) = resolve_with_frame_tree(
        "https://site.test/app",
        "loader-post-login",
        "https://site.test/app",
        None,
    )
    .expect("same-URL target matches current page");

    assert_eq!(response.url, "https://site.test/app");
    assert_eq!(loader.as_deref(), Some("loader-post-login"));
}

/// When the target destination includes a `#fragment`, `Page.getFrameTree`'s
/// `url` and `urlFragment` combine so the fragment matches and its live
/// `loaderId` is preserved.
#[test]
fn current_page_for_rejudge_matches_target_with_url_fragment() {
    let (response, loader) = resolve_with_frame_tree(
        "https://site.test/app#section",
        "loader-frag-2",
        "https://site.test/app",
        Some("#section"),
    )
    .expect("fragment target matches current page");

    assert_eq!(response.url, "https://site.test/app#section");
    assert_eq!(loader.as_deref(), Some("loader-frag-2"));
}

/// When the page is still on a different URL (such as `/login`),
/// `current_page_for_rejudge` returns `None` so recovery reloads the target.
#[test]
fn current_page_for_rejudge_returns_none_when_url_differs() {
    let resolved = resolve_with_frame_tree(
        "https://site.test/app",
        "loader-login",
        "https://site.test/login",
        None,
    );

    assert!(resolved.is_none());
}

/// An empty `loaderId` from `Page.getFrameTree` falls back to `None` instead
/// of registering an empty loader ID on `Walls`.
#[test]
fn current_page_for_rejudge_maps_empty_loader_id_to_none() {
    let (_, loader) =
        resolve_with_frame_tree("https://site.test/app", "", "https://site.test/app", None)
            .expect("target matches current page");

    assert_eq!(loader, None);
}

/// Usage Limit stop errors (`limit_reached`, `limit_not_understood`) are fatal
/// in the recovery ladder so re-import / reload steps never downgrade them to
/// `StepFailed` / `logged_out` (ADRs 0031, 0041; issue #1009).
#[test]
fn limit_errors_are_fatal_in_recovery_ladder() {
    use goodfetch_engine::CallError;
    use goodfetch_protocol::connection::DEADLINE_EXCEEDED;
    use goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED;
    use goodfetch_protocol::usage::{LIMIT_NOT_UNDERSTOOD, LIMIT_REACHED};

    let limit_reached = CallError::new(&LIMIT_REACHED, "limit reached", &json!({}));
    let limit_unknown = CallError::new(&LIMIT_NOT_UNDERSTOOD, "unknown limit", &json!({}));
    let deadline = CallError::new(&DEADLINE_EXCEEDED, "timed out", &json!({}));
    let declined = CallError::new(&HUMAN_PAUSE_DECLINED, "declined", &json!({}));

    assert!(super::is_fatal_lifecycle_error(&limit_reached));
    assert!(super::is_fatal_lifecycle_error(&limit_unknown));
    assert!(!super::is_fatal_lifecycle_error(&deadline));
    assert!(!super::is_fatal_lifecycle_error(&declined));
}
