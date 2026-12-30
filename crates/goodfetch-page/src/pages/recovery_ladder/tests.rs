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

#[test]
fn record_login_handler_failure_records_exception_and_malformed_on_timeline() {
    use std::sync::Arc;

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::run_trace::{RunTrace, TimelineRead, read_timeline};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::page::recovery::SESSION_LOGIN_HANDLE;
    use goodfetch_protocol::page::route::PAGE_HANDLER_FAILED;
    use goodfetch_protocol::run_trace::TimelineKind;
    use goodfetch_test_support::TestEnv;

    let env = TestEnv::new();
    runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            Masks::new().for_run(Redaction::On),
            CountedWork::default(),
            true,
        );
        let page_id = PageId("page-login".to_owned());

        let mut details = serde_json::Map::new();
        details.insert("exception_type".to_owned(), Value::from("AuthError"));
        details.insert(
            "exception_message".to_owned(),
            Value::from("invalid 2FA code"),
        );
        super::record_login_handler_failure(
            &trace,
            &page_id,
            "https://site.test/login",
            PAGE_HANDLER_FAILED.name,
            "invalid 2FA code",
            Some(&details),
        )
        .await;

        super::record_login_handler_failure(
            &trace,
            &page_id,
            "https://site.test/login",
            PAGE_HANDLER_FAILED.name,
            "malformed login reply",
            None,
        )
        .await;

        owner.stop().await;
    });

    let timeline = read_timeline(TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(20),
        kinds: Some(&[TimelineKind::Handler]),
    })
    .expect("read login handler timeline");

    assert_eq!(timeline.steps.len(), 2, "{:?}", timeline.steps);
    assert_eq!(timeline.steps[0].name.as_deref(), Some("session.on_login"));
    assert_eq!(
        timeline.steps[0].operation.as_deref(),
        Some(SESSION_LOGIN_HANDLE.name)
    );
    assert_eq!(timeline.steps[0].page_id.as_deref(), Some("page-login"));
    assert_eq!(
        timeline.steps[0]
            .exception
            .as_ref()
            .map(|e| (e.exception_type.as_str(), e.message.as_str())),
        Some(("AuthError", "invalid 2FA code"))
    );
    assert_eq!(
        timeline.steps[1]
            .exception
            .as_ref()
            .map(|e| (e.exception_type.as_str(), e.message.as_str())),
        Some(("MalformedAnswer", "malformed login reply"))
    );
}
