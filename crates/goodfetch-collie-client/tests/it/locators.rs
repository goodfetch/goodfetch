//! Locators by what a user sees, actions that wait for one actionable element,
//! and one obvious way per task (ADRs 0085, 0092 and 0121; issue #1237):
//! - Scripted engine as Daemon (`locators-wire-and-errors`): composed semantic
//!   constructors, `SecretPlaceholder`, immediate queries (`is_visible`,
//!   `is_hidden`, `count`, `all`), and `target_not_unique` / `target_unsupported`
//!   / `selector_invalid` errors.
//! - Unit checks on wire encoding of `TextMatch`, `ByRole`, `Filter`,
//!   `SelectOptions`, and `secret()`.

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    AriaRole, ByRole, ClientConnection, ConnectionRuntime, Error, ErrorCode, Filter, Permission,
    SelectOption, SelectOptions, TextInput, TextMatch, TextPattern, secret, settings,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::{
    SelectorInvalidDetails, TargetNotUniqueDetails, TargetUnsupportedDetails,
};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const SCRIPT: &str = "sdk-rust/run/locators-wire-and-errors.json";

struct ScriptedWireOutcome {
    selected: Vec<String>,
    visible: bool,
    hidden: bool,
    total: u64,
    items_len: usize,
    second_visible: bool,
    not_unique: Error,
    unsupported: Error,
    invalid_selector: Error,
}

async fn run_scripted_wire_sequence(endpoint: DaemonEndpoint) -> ScriptedWireOutcome {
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
        ByRole::new(AriaRole::Button).name(TextPattern::regex_with_flags("Search", "i")),
    )
    .and(&page.get_by_text("Search"))
    .filter(Filter::new().visible(true))
    .first()
    .click()
    .force(true)
    .await
    .unwrap();
    page.get_by_label("Password")
        .fill(secret("account_pw"))
        .await
        .unwrap();
    page.get_by_placeholder("Code")
        .press_sequentially(secret("account_otp"))
        .await
        .unwrap();
    let selected = page
        .get_by_label("Author")
        .select_option("Cleo Marsh")
        .await
        .unwrap();
    page.get_by_test_id("card")
        .drag_to(page.locator("#drop"))
        .await
        .unwrap();

    let visible = page.locator("li.quote").is_visible().await.unwrap();
    let hidden = page.locator("#gone").is_hidden().await.unwrap();
    let total = page.locator("li.quote").count().await.unwrap();
    let items = page.locator("li.quote").all().await.unwrap();
    let second_visible = items[1].is_visible().await.unwrap();

    let not_unique = failure(page.locator("select").is_visible().await);
    let unsupported = failure(page.get_by_role(AriaRole::Button).check().await);
    let invalid_selector = failure(page.locator("text=Search").click().await);

    page.close().await.unwrap();
    run.finish().await.unwrap();
    connection.close().await.unwrap();

    ScriptedWireOutcome {
        selected,
        visible,
        hidden,
        total,
        items_len: items.len(),
        second_visible,
        not_unique,
        unsupported,
        invalid_selector,
    }
}

/// The `locators-wire-and-errors` client conformance case, played by the
/// Scripted engine's Daemon: composed locators, `secret()`, `select_option`,
/// `drag_to`, immediate queries (`is_visible`, `is_hidden`, `count`, `all`),
/// and typed `target_not_unique` / `target_unsupported` / `selector_invalid`
/// errors.
///
/// Covers: story:11-78, story:11-79, story:11-80, operation:locator.count, operation:locator.is_visible, operation:locator.is_hidden, operation:locator.select_option, operation:locator.drag_to, operation:locator.press_sequentially, error:selector_invalid, error:target_not_unique, error:target_unsupported
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#[test]
fn locators_wire_and_errors_over_scripted_daemon() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "locators-wire-and-errors",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let runtime = goodfetch_test_support::real_time_runtime();
    let out = runtime.block_on(run_scripted_wire_sequence(endpoint));
    let status = process.child().wait().unwrap();

    case.check("the Scripted engine played its script whole", || {
        assert!(status.success(), "scripted daemon exited with {status}");
    });
    case.check("select_option and immediate queries answered", || {
        assert_eq!(out.selected, vec!["Cleo Marsh".to_owned()]);
        assert!(out.visible);
        assert!(out.hidden);
        assert_eq!(out.total, 2);
        assert_eq!(out.items_len, 2);
        assert!(out.second_visible);
    });
    case.check("locator errors carry typed details", || {
        assert_eq!(out.not_unique.code(), ErrorCode::TARGET_NOT_UNIQUE);
        let nu: TargetNotUniqueDetails = out.not_unique.details().unwrap();
        assert_eq!(nu.matches.len(), 2);

        assert_eq!(out.unsupported.code(), ErrorCode::TARGET_UNSUPPORTED);
        let tu: TargetUnsupportedDetails = out.unsupported.details().unwrap();
        assert_eq!(tu.action, "locator.check");
        assert_eq!(tu.found, "<button>Search</button>");

        assert_eq!(out.invalid_selector.code(), ErrorCode::SELECTOR_INVALID);
        let si: SelectorInvalidDetails = out.invalid_selector.details().unwrap();
        assert!(si.fix.contains("get_by_text"), "fix was: {}", si.fix);
    });
}

/// Unit verification of `TextMatch`, `TextPattern`, `ByRole`, `Filter`,
/// `SelectOptions`, `Permission`, and `secret()`.
///
/// Covers: story:11-78, story:11-80
#[test]
fn locator_helper_types_preserve_exact_semantics() {
    let placeholder = secret("account_pw");
    assert_eq!(placeholder.name(), "account_pw");
    assert_eq!(
        format!("{placeholder:?}"),
        "SecretPlaceholder(\"account_pw\")"
    );

    let from_str: TextInput = "plain".into();
    let from_owned: TextInput = String::from("plain").into();
    let owned = String::from("plain");
    let from_ref_string: TextInput = (&owned).into();
    let from_secret: TextInput = placeholder.into();
    assert_eq!(from_str, from_owned);
    assert_eq!(from_str, from_ref_string);
    assert_ne!(from_str, from_secret);
    assert_ne!(TextInput::from("account_pw"), from_secret);

    assert_ne!(TextMatch::exact("Search"), TextMatch::from("Search"));
    assert_ne!(TextMatch::regex("^Search$"), TextMatch::from("^Search$"));
    assert_eq!(
        TextMatch::regex_with_flags("Search", ""),
        TextMatch::regex("Search")
    );
    assert_ne!(
        TextMatch::regex_with_flags("Search", "i"),
        TextMatch::regex("Search")
    );
    assert_eq!(
        TextMatch::from(TextPattern::regex_with_flags("Search", "i")),
        TextMatch::regex_with_flags("Search", "i")
    );
    assert_eq!(
        TextPattern::regex_with_flags("Search", ""),
        TextPattern::regex("Search")
    );

    let role_exact = ByRole::new(AriaRole::Button)
        .name("Search")
        .exact(true)
        .disabled(false)
        .level(2);
    let role_default = ByRole::new(AriaRole::Button)
        .name("Search")
        .disabled(false)
        .level(2);
    assert_ne!(role_exact, role_default);

    let visible_filter = Filter::new()
        .has_text("quote")
        .has_not_text(TextPattern::regex("draft"))
        .visible(true);
    let hidden_filter = Filter::new()
        .has_text("quote")
        .has_not_text(TextPattern::regex("draft"))
        .visible(false);
    assert_ne!(visible_filter, hidden_filter);

    let opts_single: SelectOptions = "inspirational".into();
    let opts_explicit: SelectOptions = SelectOption::value("inspirational").into();
    let opts_label: SelectOptions = SelectOption::label("Cleo Marsh").into();
    let opts_multi: SelectOptions = [SelectOption::index(0), SelectOption::value("a")].into();
    assert_eq!(opts_single, opts_explicit);
    assert_ne!(opts_single, opts_label);
    assert_ne!(opts_multi, opts_single);

    // Catalog-generated `Permission` plugs directly into `settings::browser::PERMISSIONS`.
    let _browser_settings = settings::Settings::new().set(
        settings::browser::PERMISSIONS,
        vec![Permission::Geolocation],
    );
}
