//! Covers: story:5-115

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::deadline::{Deadline, Enclosing};
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::parsed_url::ParsedUrl;
use goodfetch_engine::settings::{Layers, resolve};
use goodfetch_page::page_value::{RemovedFieldsSlot, ServedDocument};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{EnclosingCall, Form};
use goodfetch_protocol::foxhound::crawl::{ATTEMPT_ENDED, TIMEOUT_HANDLER};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::read::PAGE_READ;
use goodfetch_protocol::page::session_pages::PAGE_CLOSE;
use goodfetch_protocol::page::waits::{
    Count, Counted, ElementState, LOCATOR_WAIT_FOR, LocatorWaitForParams, WaitForCountParams,
};
use goodfetch_protocol::page::{
    LOCATOR_COUNT, LOCATOR_IS_HIDDEN, LOCATOR_IS_VISIBLE, Locator, LocatorBool, PageId,
    TARGET_NOT_UNIQUE,
};
use goodfetch_protocol::settings::SettingsLayer;

use super::super::served::Served as ServedState;
use super::super::tests::{LiveRun, loopback_browser_run_tier, test_hand_over, test_run_hand_over};
use super::{
    check_served_gate, locator_count, locator_visibility, locator_wait_for, locator_wait_for_count,
};
use crate::choice::{Forced, TierChoice};

#[derive(Debug)]
struct ToggleEnclosingLease {
    released: crate::sync::Mutex<bool>,
    deadline: tokio::time::Instant,
}

impl LeaseCheck for ToggleEnclosingLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if *self.released.lock() {
            Err(LeaseEnded::Released)
        } else {
            Ok(())
        }
    }

    fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
        CallError::new(
            &ATTEMPT_ENDED,
            format!("withheld {method}"),
            &serde_json::json!({}),
        )
    }

    fn enclosing(&self) -> Option<Enclosing> {
        let deadline = Deadline::given(&TIMEOUT_HANDLER, 30_000, SettingsLayer::Default);
        let ends_at = self.deadline;
        Some(Enclosing::new(
            &deadline,
            EnclosingCall {
                operation: "crawl_request.handle".to_owned(),
                call_id: RequestId::Number(1),
            },
            move || ends_at,
        ))
    }
}

async fn open_served_http_page(
    html: &str,
    forced: bool,
    lease: Arc<dyn LeaseCheck>,
) -> (LiveRun, Arc<ServedState>, PageId) {
    let live = LiveRun::start().await;
    let (of_run, second_copies) = test_run_hand_over(&live);
    let hand_over = test_hand_over(&of_run, &second_copies, "req-calls", 1, lease);
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (http, _) = loopback_browser_run_tier(&resolved);
    let tiers = Arc::new(ServedState::default());
    let page_id = PageId("served-calls-page".to_owned());
    let doc_url = ParsedUrl::parse("https://site.test/").unwrap();
    let document = Arc::new(ServedDocument {
        run: Arc::clone(&live.browser),
        url: doc_url.clone(),
        base_url: doc_url,
        html: bytestring::ByteString::from(html),
        extractor: None,
        tree: None,
        formats: None,
        removed_fields: Arc::new(RemovedFieldsSlot::default()),
    });
    let choice = TierChoice {
        tier: FetchTier::Http,
        forced: forced.then_some(Forced {
            label: None,
            strict_http: false,
        }),
    };
    tiers.insert_test_http_page(&page_id, document, http, choice, hand_over);
    (live, tiers, page_id)
}

fn live_lease() -> Arc<ToggleEnclosingLease> {
    Arc::new(ToggleEnclosingLease {
        released: crate::sync::Mutex::new(false),
        deadline: goodfetch_engine::clock::Clock::system().now() + Duration::from_secs(30),
    })
}

/// A locator's CSS selector counts and waits on the elements of a static
/// document through the real `tiers::calls` interface; an unparsable selector
/// fails `invalid_params`, and a declarative shadow root escalates on waits.
#[rstest::rstest]
#[case::its_matches(
    "<ul><li class=\"product\">a</li><li class=\"product\">b</li></ul>",
    "li.product, li.item",
    Some(2)
)]
#[case::none_yet(
    "<ul class=\"items\"></ul><script>fill()</script>",
    "li.product, li.item",
    Some(0)
)]
#[case::a_selector_it_cannot_parse("<p>a</p>", "p[", None)]
#[case::a_declarative_shadow_root(
    "<div><template shadowrootmode=\"open\"><li class=\"item\">a</li></template></div>",
    "li.item",
    None
)]
#[case::noscript_escalates("<noscript><p id=\"x\">a</p></noscript>", "#x", None)]
#[case::stateful_pseudo_escalates("<button>Go</button>", "button:enabled", None)]
#[case::document_parent_star_child_star_escalates(
    "<html><body><p>a</p></body></html>",
    "* > *",
    None
)]
#[case::quirks_uppercase_id_escalates("<button id=\"Go\">Go</button>", "#go", None)]
#[case::no_quirks_uppercase_id_matches(
    "<!doctype html><button id=\"Go\">Go</button>",
    "#Go",
    Some(1)
)]
#[case::attr_modifier_s_escalates("<!doctype html><div id=\"a\">a</div>", "div[id='a' s]", None)]
#[case::attr_modifier_s_escaped_escalates(
    "<!doctype html><div id=\"a\">a</div>",
    "div[id=\"a\" \\73]",
    None
)]
#[case::svg_not_viewbox_escalates(
    "<!doctype html><svg viewBox=\"0 0 10 10\"></svg>",
    "svg:not([viewbox])",
    None
)]
#[case::svg_not_foreignobject_escalates(
    "<!doctype html><svg><foreignObject><p>hi</p></foreignObject></svg>",
    "svg > :not(foreignobject)",
    None
)]
fn a_static_documents_matches_are_its_markups_or_unknown(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] expected: Option<u64>,
) {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let (live, tiers, page_id) = open_served_http_page(html, false, live_lease()).await;
        let locator = Locator::new(page_id.clone(), selector);
        let page = tiers.served_page(&page_id).expect("page open");

        let wait_params = WaitForCountParams {
            locator: locator.clone(),
            count: Count {
                min: Some(0),
                max: None,
            },
            timeout: None,
        };
        let wait_res =
            locator_wait_for_count(&tiers, &page_id, Arc::clone(&page), &wait_params).await;

        match expected {
            Some(expected_count) => {
                let raw = wait_res.expect("wait_for_count must answer from static markup");
                let counted: Counted = serde_json::from_str(raw.get()).unwrap();
                assert_eq!(counted.count, expected_count);

                let count_raw = locator_count(&tiers, &page_id, Arc::clone(&page), &locator)
                    .await
                    .expect("locator.count succeeds");
                let answered: Counted = serde_json::from_str(count_raw.get()).unwrap();
                assert_eq!(answered.count, expected_count);
            }
            None if selector == "p[" => {
                let err = wait_res.expect_err("unparsable selector must fail");
                assert_eq!(err.code(), "invalid_params");
                let count_err = locator_count(&tiers, &page_id, page, &locator)
                    .await
                    .expect_err("unparsable selector must fail locator_count too");
                assert_eq!(count_err.code(), "invalid_params");
            }
            None => {
                let err = wait_res.expect_err("declarative shadow root must escalate wait");
                assert_eq!(err.code(), ATTEMPT_ENDED.name);
            }
        }

        live.finish().await;
    });
}

/// Real `tiers::calls` dispatch for absence, `<template>` exclusion, and
/// multi-match behavior across `locator.wait_for`, `locator.is_visible`, and
/// `locator.is_hidden`.
#[rstest::rstest]
#[case::absent("<h1>title</h1>", "h2", true)]
#[case::a_templates_content_is_no_element("<template><p>a</p></template>", "p", true)]
#[case::two_matches("<p>a</p><p>b</p>", "p", false)]
#[case::absent_whatever_its_stylesheet("<style>p { color: red }</style><p>a</p>", "h2", true)]
fn served_locator_calls_handle_absence_templates_and_strict_multi_match(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] is_absent: bool,
) {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let (live, tiers, page_id) = open_served_http_page(html, false, live_lease()).await;
        let locator = Locator::new(page_id.clone(), selector);
        let page = tiers.served_page(&page_id).expect("page open");

        let hidden_wait = LocatorWaitForParams {
            locator: locator.clone(),
            state: Some(ElementState::Hidden),
            timeout: None,
        };
        let wait_res = locator_wait_for(&tiers, &page_id, Arc::clone(&page), &hidden_wait).await;

        let vis_res = locator_visibility(
            &tiers,
            &page_id,
            Arc::clone(&page),
            &locator,
            Form::Rust,
            false,
        )
        .await;
        let hid_res = locator_visibility(&tiers, &page_id, page, &locator, Form::Rust, true).await;

        if is_absent {
            wait_res.expect("absent element satisfies wait_for(hidden)");
            let vis: LocatorBool = serde_json::from_str(vis_res.unwrap().get()).unwrap();
            let hid: LocatorBool = serde_json::from_str(hid_res.unwrap().get()).unwrap();
            assert!(!vis.value);
            assert!(hid.value);
        } else {
            let err = wait_res.expect_err("multi-match wait_for must escalate");
            assert_eq!(err.code(), ATTEMPT_ENDED.name);
            let vis_err = vis_res.expect_err("multi-match is_visible fails target_not_unique");
            assert_eq!(vis_err.code(), TARGET_NOT_UNIQUE.name);
            let hid_err = hid_res.expect_err("multi-match is_hidden fails target_not_unique");
            assert_eq!(hid_err.code(), TARGET_NOT_UNIQUE.name);
        }

        live.finish().await;
    });
}

/// Document-tier locator calls and `page.read` are bound to the attempt's
/// lease: once the lease ends, `check_served_gate` rejects them with
/// `attempt_ended`, `Served::enclosing` returns `None` (never masking
/// `attempt_ended` with `deadline_exceeded`), and `page.close` still passes
/// the gate and closes the page.
#[test]
fn expired_lease_rejects_served_calls_hides_enclosing_and_allows_page_close() {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let lease = live_lease();
        let (live, tiers, page_id) = open_served_http_page(
            "<h1>Hello</h1>",
            true,
            Arc::clone(&lease) as Arc<dyn LeaseCheck>,
        )
        .await;
        let page = tiers.served_page(&page_id).expect("page open");

        // While live, `enclosing` exposes the lease deadline and the gate allows served calls.
        assert!(tiers.enclosing(&page_id).is_some());
        assert!(check_served_gate(&tiers, &page_id, &page, LOCATOR_COUNT.name).is_none());
        let count_raw = locator_count(
            &tiers,
            &page_id,
            Arc::clone(&page),
            &Locator::new(page_id.clone(), "h1"),
        )
        .await
        .expect("live lease serves locator.count");
        let live_count: Counted = serde_json::from_str(count_raw.get()).unwrap();
        assert_eq!(live_count.count, 1);

        // End the lease.
        *lease.released.lock() = true;
        assert!(
            tiers.enclosing(&page_id).is_none(),
            "enclosing must return None once lease has ended"
        );

        // Locator questions, waits, and `page.read` all fail with `attempt_ended`.
        for op in [
            LOCATOR_COUNT.name,
            LOCATOR_IS_VISIBLE.name,
            LOCATOR_IS_HIDDEN.name,
            LOCATOR_WAIT_FOR.name,
            PAGE_READ.name,
        ] {
            let err = check_served_gate(&tiers, &page_id, &page, op)
                .expect("ended lease must be gated")
                .await
                .expect_err("ended lease must fail");
            assert_eq!(err.code(), ATTEMPT_ENDED.name, "op {op}");
        }

        // `page.close` skips the lease check so a handler or cleanup can still close the page.
        assert!(
            check_served_gate(&tiers, &page_id, &page, PAGE_CLOSE.name).is_none(),
            "page.close must remain allowed after the lease ends"
        );
        drop(page);
        tiers.close(&page_id);
        assert!(tiers.served_page(&page_id).is_none());

        live.finish().await;
    });
}
