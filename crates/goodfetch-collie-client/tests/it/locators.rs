//! Semantic locators, combinators, `fill(secret(...))`, instant queries, and
//! locator errors (ADRs 0085, 0092 and 0121; spec #607, issue 1237): the
//! `locators-constructors-combinators-and-errors` client conformance case on
//! the Scripted engine as the Daemon.

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    AriaRole, ClientConnection, ConnectionRuntime, Error, ErrorCode, LocatorFilterOptions,
    RoleOptions, TextMatch, TextOptions, secret,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::{
    SelectorInvalidDetails, TargetNotUniqueDetails, TargetUnsupportedDetails,
};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const SCRIPT: &str = "sdk-rust/page/locators-constructors-combinators-and-errors.json";

struct ScriptedLocatorsOutcome {
    visible: bool,
    count: u64,
    all_len: usize,
    not_unique: Error,
    unsupported: Error,
    invalid: Error,
}

async fn exercise_locators(endpoint: DaemonEndpoint) -> ScriptedLocatorsOutcome {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();
    let run = connection.start().await.unwrap();
    let page = run.new_page().await.unwrap();

    page.get_by_role(
        AriaRole::Button,
        RoleOptions::default()
            .name(TextMatch::regex_with_flags("save", "i"))
            .exact(true)
            .disabled(false),
    )
    .filter(
        LocatorFilterOptions::default()
            .has_text("Save")
            .has_not_text(TextMatch::regex_with_flags("draft", "i"))
            .has(&page.get_by_test_id("icon"))
            .has_not(&page.locator(".spinner"))
            .visible(true),
    )
    .and(&page.get_by_title("Save changes", TextOptions::default()))
    .or(&page.get_by_text("Submit", TextOptions::default().exact(true)))
    .first()
    .last()
    .nth(0)
    .click()
    .await
    .unwrap();

    page.get_by_label("Password", TextOptions::default().exact(true))
        .fill(secret("account_password"))
        .await
        .unwrap();

    let visible = page
        .get_by_placeholder("Search", TextOptions::default())
        .or(&page.get_by_alt_text("Logo", TextOptions::default()))
        .is_visible()
        .await
        .unwrap();

    let items_locator = page.get_by_test_id("item");
    let count = items_locator.count().await.unwrap();
    let items = items_locator.all().await.unwrap();
    let all_len = items.len();
    items[1].click().await.unwrap();

    let not_unique = failure(page.locator("#items li").is_visible().await);
    let unsupported = failure(page.locator("#text-wrap").fill("hello").await);
    let invalid = failure(page.locator("text=Save").click().await);

    run.finish().await.unwrap();
    connection.close().await.unwrap();
    ScriptedLocatorsOutcome {
        visible,
        count,
        all_len,
        not_unique,
        unsupported,
        invalid,
    }
}

/// The `locators-constructors-combinators-and-errors` client conformance case,
/// played by the Scripted engine's Daemon: sends all seven semantic locator
/// constructors, every combinator (`filter`, `and`, `or`, `first`, `last`,
/// `nth`), `fill(secret(...))`, instant `is_visible`/`count`/`all`, and
/// decodes typed `target_not_unique`, `target_unsupported` and
/// `selector_invalid` errors.
/// Covers: story:11-78, story:11-79, story:11-80, operation:locator.fill, operation:locator.click, operation:locator.count, operation:locator.is_visible, error:target_not_unique, error:target_unsupported, error:selector_invalid
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#[test]
fn locators_constructors_combinators_and_errors() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "locators-constructors-combinators-and-errors",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let runtime = goodfetch_test_support::real_time_runtime();
    let outcome = runtime.block_on(exercise_locators(endpoint));
    let status = process.child().wait().unwrap();

    case.check("the Scripted engine played its script whole", || {
        assert!(status.success(), "scripted daemon exited with {status}");
    });
    case.check(
        "instant is_visible, count and all answer without waiting",
        || {
            assert!(outcome.visible);
            assert_eq!(outcome.count, 2);
            assert_eq!(outcome.all_len, 2);
        },
    );
    case.check(
        "target_not_unique decodes matches in Rust spelling with elapsed 0",
        || {
            assert_eq!(outcome.not_unique.code(), ErrorCode::TARGET_NOT_UNIQUE);
            let details: TargetNotUniqueDetails = outcome.not_unique.details().unwrap();
            assert_eq!(details.elapsed, 0);
            assert!(details.limit.is_none());
            assert_eq!(details.matches.len(), 2);
            assert_eq!(
                details.matches[0].locator,
                "page.locator(\"#items li\").nth(0)"
            );
            assert_eq!(
                details.matches[1].locator,
                "page.locator(\"#items li\").nth(1)"
            );
        },
    );
    case.check(
        "target_unsupported decodes action, accepts and found",
        || {
            assert_eq!(outcome.unsupported.code(), ErrorCode::TARGET_UNSUPPORTED);
            let details: TargetUnsupportedDetails = outcome.unsupported.details().unwrap();
            assert_eq!(details.action, "locator.fill");
            assert!(details.accepts.contains("<input>"));
            assert!(details.found.starts_with("<div"));
        },
    );
    case.check(
        "selector_invalid decodes selector, reason and fix naming the locator method",
        || {
            assert_eq!(outcome.invalid.code(), ErrorCode::SELECTOR_INVALID);
            let details: SelectorInvalidDetails = outcome.invalid.details().unwrap();
            assert_eq!(details.selector, "text=Save");
            assert!(details.fix.contains("getByText"));
        },
    );
}
