//! Covers: story:6-259

use goodfetch_protocol::foxhound::fetch::FetchTier;

use super::{Row, Service, Verdict, verdict};

/// The tiers, cheapest first, as each case lists what they serve.
const TIERS: [FetchTier; 5] = [
    FetchTier::Http,
    FetchTier::DiscoveredApi,
    FetchTier::BrowserFetch,
    FetchTier::LightBrowser,
    FetchTier::Browser,
];

use Service::{
    Escalates as E, FromMarkup as M, FromReplayedCalls as R, OverTheSameTier as O, Served as S,
    WhenAlreadyTrue as W,
};

/// Each row on each tier, as spec #582's table writes it, and the row one of
/// its calls belongs to.
#[rstest::rstest]
#[case::read(Row::Read, Some("page.formats"), [S, S, S, S, S])]
#[case::read_content(Row::Read, Some("page.content"), [S, S, S, S, S])]
#[case::question(Row::Question, Some("locator.is_visible"), [M, M, M, S, S])]
#[case::state_wait(Row::StateWait, Some("locator.wait_for"), [W, W, W, S, S])]
#[case::network_wait(Row::NetworkWait, Some("page.wait_for_response"), [E, R, E, S, S])]
#[case::script(Row::Script, Some("page.evaluate"), [E, E, E, S, S])]
#[case::layout(Row::Layout, None, [E, E, E, E, S])]
#[case::layout_observe(Row::Layout, Some("page.observe"), [E, E, E, E, S])]
#[case::layout_locator_observe(Row::Layout, Some("locator.observe"), [E, E, E, E, S])]
#[case::gesture(Row::Gesture, Some("locator.click"), [E, E, E, E, S])]
#[case::navigation(Row::Navigation, Some("page.goto"), [O, O, O, S, S])]
#[case::request(Row::Request, Some("page.request"), [S, S, S, S, S])]
#[case::lifecycle(Row::Lifecycle, Some("page.close"), [S, S, S, S, S])]
fn each_row_on_each_tier_serves_what_the_specs_table_writes(
    #[case] row: Row,
    #[case] call: Option<&str>,
    #[case] expected: [Service; 5],
) {
    assert_eq!(
        (
            TIERS.each_ref().map(|tier| row.on(tier)),
            call.and_then(Row::of)
        ),
        (expected, call.map(|_| row)),
    );
}

/// What a call leads to on a tier, under `auto` and under a forced tier: a
/// call the tier cannot serve exactly escalates under `auto` and fails with
/// `browser_required` when forced; one it serves is served either way.
#[rstest::rstest]
#[case::served_under_auto("page.formats", FetchTier::Http, false, Verdict::Serve(S))]
#[case::served_when_forced("page.formats", FetchTier::Http, true, Verdict::Serve(S))]
#[case::content_served_under_auto("page.content", FetchTier::Http, false, Verdict::Serve(S))]
#[case::content_served_when_forced("page.content", FetchTier::Http, true, Verdict::Serve(S))]
#[case::replayed_when_forced(
    "page.wait_for_response",
    FetchTier::DiscoveredApi,
    true,
    Verdict::Serve(R)
)]
#[case::wait_for_request_replayed_when_forced(
    "page.wait_for_request",
    FetchTier::DiscoveredApi,
    true,
    Verdict::Serve(R)
)]
#[case::wait_for_request_finished_replayed_under_auto(
    "page.wait_for_request_finished",
    FetchTier::DiscoveredApi,
    false,
    Verdict::Serve(R)
)]
#[case::kept_response_replayed_when_forced(
    "crawl_request.kept_response",
    FetchTier::DiscoveredApi,
    true,
    Verdict::Serve(R)
)]
#[case::kept_responses_replayed_under_auto(
    "crawl_request.kept_responses",
    FetchTier::DiscoveredApi,
    false,
    Verdict::Serve(R)
)]
#[case::unserved_under_auto("page.evaluate", FetchTier::Http, false, Verdict::Escalate)]
#[case::unserved_when_forced("page.evaluate", FetchTier::Http, true, Verdict::BrowserRequired)]
#[case::on_the_browser_when_forced("page.evaluate", FetchTier::Browser, true, Verdict::Serve(S))]
#[case::observe_escalates_on_http("page.observe", FetchTier::Http, false, Verdict::Escalate)]
#[case::observe_refused_on_forced_light_browser(
    "page.observe",
    FetchTier::LightBrowser,
    true,
    Verdict::BrowserRequired
)]
#[case::observe_served_on_browser("page.observe", FetchTier::Browser, true, Verdict::Serve(S))]
#[case::locator_observe_escalates_on_light_browser(
    "locator.observe",
    FetchTier::LightBrowser,
    false,
    Verdict::Escalate
)]
#[case::locator_observe_served_on_browser(
    "locator.observe",
    FetchTier::Browser,
    true,
    Verdict::Serve(S)
)]
fn a_call_is_served_or_escalates_or_is_refused_when_forced(
    #[case] call: &str,
    #[case] tier: FetchTier,
    #[case] forced: bool,
    #[case] expected: Verdict,
) {
    assert_eq!(verdict(call, &tier, forced), Some(expected));
}

/// Every call of the catalog's page entries has a row, so none is served
/// or escalated by default.
#[test]
fn every_call_of_the_catalogs_page_entries_has_a_row() {
    let without: Vec<&str> = goodfetch_protocol::page::ENTRIES
        .operations
        .iter()
        .map(|operation| operation.name)
        .filter(|name| Row::of(name).is_none())
        .collect();
    assert_eq!(without, Vec::<&str>::new());
}

/// A call on no page has no row, so no table answers it.
#[test]
fn a_call_on_no_page_has_no_row() {
    assert_eq!(
        (
            Row::of("run.start"),
            verdict("run.start", &FetchTier::Http, true)
        ),
        (None, None)
    );
}

/// On a page with no document, every row that reads, waits on or acts on
/// the document fails with `response_not_document`; the page's network,
/// navigating, requests and closing read none.
#[test]
fn the_rows_that_read_the_document_are_those_a_page_with_none_refuses() {
    let rows = [
        Row::Read,
        Row::Question,
        Row::StateWait,
        Row::NetworkWait,
        Row::Script,
        Row::Layout,
        Row::Gesture,
        Row::Navigation,
        Row::Request,
        Row::Lifecycle,
    ];
    assert_eq!(
        rows.map(Row::reads_document),
        [
            true, true, true, false, true, true, true, false, false, false
        ]
    );
}
