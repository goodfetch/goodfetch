//! The AI-use signals' judgment as a function of a response's headers,
//! its document's markup, the files a site declares them in, and the
//! Purpose (spec #581's pure rules, tested in process).
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::response_limits::{LimitExceeded, Limits};
use goodfetch_protocol::response_limits::LimitSetting;
use rstest::rstest;
use url::Url;

use super::{
    MAX_SIGNAL_FILES, Purpose, SignalFiles, SignalNames, TdmReservation, UseSignals,
    content_signals_refusing, names_signals, rsl_location, tdmrep_location,
};
use crate::headers::Headers;
use crate::untouched::{UntouchedDemand, UntouchedReaders};

/// The signals `headers` and the markup `html` of a document a handler's
/// page navigated to at `at` carry, as the navigation gate reads them, and
/// the parses that read took.
fn read_markup(headers: &Headers, html: &str, at: &Url) -> (UseSignals, u64) {
    let work = CountedWork::default();
    let readers = UntouchedReaders::of(UntouchedDemand::default(), &work);
    let before = work.read(Row::PageParses);
    let signals = readers.markup_use_signals(UseSignals::of(headers), html, at, &work);
    (signals, work.read(Row::PageParses) - before)
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs.iter().copied().collect()
}

/// Drives an immediately-ready in-memory [`SignalFiles`] future to completion
/// without spawning a runtime.
fn poll_ready<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => panic!("in-memory SignalFiles future was unexpectedly pending"),
    }
}

/// Which of `ai-input`, `ai-train` and `collect` the headers refuse.
fn refused(pairs: &[(&str, &str)]) -> [bool; 3] {
    let signals = UseSignals::of(&headers(pairs));
    [Purpose::AiInput, Purpose::AiTrain, Purpose::Collect]
        .map(|purpose| signals.refusing_with(purpose, None, &[]).is_some())
}

#[rstest]
#[case::no_signal(&[], [false, false, false])]
#[case::a_tdm_reservation(&[("tdm-reservation", "1")], [true, true, true])]
#[case::a_tdm_reservation_in_any_case(&[("TDM-Reservation", " 1 ")], [true, true, true])]
#[case::no_tdm_reservation(&[("tdm-reservation", "0")], [false, false, false])]
#[case::aipref_refusing_training(&[("content-usage", "train-ai=n")], [false, true, false])]
#[case::aipref_refusing_ai_use(&[("content-usage", "ai-use=n, search=y")], [true, true, false])]
#[case::aipref_refusing_all_processing(&[("content-usage", "bulk=n")], [false, false, false])]
#[case::the_narrower_preference_wins(&[("content-usage", "ai-use=n, train-ai=y")], [true, false, false])]
#[case::aipref_allowing(&[("content-usage", "train-ai=y")], [false, false, false])]
#[case::aipref_unknown_values_say_nothing(&[("content-usage", "train-ai, ai-use=maybe")], [false, false, false])]
#[case::aipref_uppercase_keys_are_ignored(&[("content-usage", "Train-AI=n, AI-Use=n")], [false, false, false])]
#[case::aipref_narrower_refusal_overrides_broader_allow(&[("content-usage", "ai-use=y, train-ai=n")], [false, true, false])]
#[case::aipref_search_refusal_does_not_affect_other_purposes(&[("content-usage", "search=n")], [false, false, false])]
fn a_signal_refuses_the_purposes_it_names(
    #[case] pairs: &[(&str, &str)],
    #[case] expected: [bool; 3],
) {
    assert_eq!(refused(pairs), expected);
}

#[test]
fn no_signal_is_judged_against_search() {
    let signals = UseSignals::of(&headers(&[
        ("tdm-reservation", "1"),
        ("content-usage", "ai-use=n, search=n"),
    ]));

    assert_eq!(signals.refusing_with(Purpose::Search, None, &[]), None);
}

#[rstest]
#[case::search("search", Some(Purpose::Search))]
#[case::ai_input("ai-input", Some(Purpose::AiInput))]
#[case::ai_train("ai-train", Some(Purpose::AiTrain))]
#[case::collect("collect", Some(Purpose::Collect))]
#[case::an_unknown_name("training", None)]
fn a_purpose_is_named_as_the_setting_names_it(
    #[case] name: &str,
    #[case] expected: Option<Purpose>,
) {
    assert_eq!(Purpose::named(name), expected);
}

/// Which of `ai-input`, `ai-train` and `collect` `judge` refuses.
fn refusals(judge: impl Fn(Purpose) -> Option<&'static str>) -> [bool; 3] {
    [Purpose::AiInput, Purpose::AiTrain, Purpose::Collect].map(|purpose| judge(purpose).is_some())
}

fn signals(
    pairs: &[(&str, bool)],
) -> Vec<(String, goodfetch_engine::robots_txt::ContentSignalValue)> {
    pairs
        .iter()
        .map(|(name, allowed)| {
            (
                (*name).to_owned(),
                if *allowed {
                    goodfetch_engine::robots_txt::ContentSignalValue::Yes
                } else {
                    goodfetch_engine::robots_txt::ContentSignalValue::No
                },
            )
        })
        .collect()
}

#[rstest]
#[case::none(&[], [false, false, false])]
#[case::refusing_training(&[("search", true), ("ai-input", true), ("ai-train", false)], [false, true, false])]
#[case::refusing_input(&[("ai-input", false)], [true, false, false])]
#[case::the_last_line_wins(&[("ai-train", false), ("ai-train", true)], [false, false, false])]
#[case::search_refused_alone(&[("search", false)], [false, false, false])]
fn a_content_signal_refuses_the_purpose_it_names(
    #[case] pairs: &[(&str, bool)],
    #[case] expected: [bool; 3],
) {
    let signals = signals(pairs);

    assert_eq!(
        refusals(|purpose| content_signals_refusing(&signals, purpose)),
        expected
    );
}

#[rstest]
#[case::use_immediate(&[("use", "immediate")], [false, true, true])]
#[case::use_reference(&[("use", "reference")], [false, true, false])]
#[case::use_full(&[("use", "full")], [false, false, false])]
#[case::explicit_train_yes_beats_use_immediate(&[("use", "immediate"), ("ai-train", "yes")], [false, false, true])]
#[case::explicit_train_yes_before_use_immediate_still_wins(&[("ai-train", "yes"), ("use", "immediate")], [false, false, true])]
#[case::explicit_train_no_beats_use_full(&[("use", "full"), ("ai-train", "no")], [false, true, false])]
#[case::explicit_input_no_beats_use_full(&[("use", "full"), ("ai-input", "no")], [true, false, false])]
#[case::last_use_token_wins(&[("use", "immediate"), ("use", "full")], [false, false, false])]
fn a_content_signal_enum_value_refuses_the_purposes_it_governs(
    #[case] pairs: &[(&str, &str)],
    #[case] expected: [bool; 3],
) {
    use goodfetch_engine::robots_txt::ContentSignalValue;

    let signals: Vec<(String, ContentSignalValue)> = pairs
        .iter()
        .map(|(name, value)| {
            let parsed = match *value {
                "yes" => ContentSignalValue::Yes,
                "no" => ContentSignalValue::No,
                token => ContentSignalValue::Token(token.to_owned()),
            };
            ((*name).to_owned(), parsed)
        })
        .collect();

    assert_eq!(
        refusals(|purpose| content_signals_refusing(&signals, purpose)),
        expected
    );
    assert_eq!(content_signals_refusing(&signals, Purpose::Search), None);
}

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

/// The Proving ground's `access-policy` file: its catalog reserved.
const CATALOG_RESERVED: &str = r#"[{"location":"/catalog*","tdm-reservation":1,"tdm-policy":"https://example.test/tdm-policy.json"}]"#;

/// A file whose first rule leaves `/open/` free and whose second
/// reserves the rest.
const OPEN_THEN_RESERVED: &str =
    r#"[{"location":"/open/*","tdm-reservation":0},{"location":"/","tdm-reservation":1}]"#;

#[rstest]
#[case::reserved_under_its_location(CATALOG_RESERVED, "https://example.test/catalog/1", true)]
#[case::elsewhere_not(CATALOG_RESERVED, "https://example.test/about", false)]
#[case::the_first_match_wins(OPEN_THEN_RESERVED, "https://example.test/open/a", false)]
#[case::a_later_rule_when_the_first_does_not_match(
    OPEN_THEN_RESERVED,
    "https://example.test/closed",
    true
)]
#[case::an_anchored_location(
    r#"[{"location":"/*.pdf$","tdm-reservation":1}]"#,
    "https://example.test/a.pdf?x",
    false
)]
#[case::an_anchored_location_matching(
    r#"[{"location":"/*.pdf$","tdm-reservation":1}]"#,
    "https://example.test/doc/a.pdf",
    true
)]
#[case::matched_in_its_case(
    r#"[{"location":"/Catalog","tdm-reservation":1}]"#,
    "https://example.test/catalog",
    false
)]
#[case::an_invalid_value_is_unset(
    r#"[{"location":"/","tdm-reservation":2}]"#,
    "https://example.test/a",
    false
)]
#[case::no_json("not json", "https://example.test/a", false)]
fn a_tdmrep_file_reserves_what_its_first_matching_rule_does(
    #[case] file: &str,
    #[case] at: &str,
    #[case] reserved: bool,
) {
    assert_eq!(
        refusals(|purpose| tdmrep(file.as_bytes(), &url(at), purpose, &Limits::default()).unwrap()),
        [reserved; 3]
    );
}

/// `TDMRep`'s judgment of `file`, read from the site's well-known location.
fn tdmrep(
    file: &[u8],
    at: &Url,
    purpose: Purpose,
    limits: &Limits,
) -> Result<Option<&'static str>, LimitExceeded> {
    let location = url(FILE);
    let reservation = poll_ready(SignalFiles::default().tdmrep(
        &location,
        limits,
        std::future::ready(Some(file.to_vec())),
    ))?
    .and_then(|parsed| parsed.reservation_for(at));
    Ok(UseSignals::default().refusing_with(purpose, reservation, &[]))
}

/// An RSL file's judgment of `purpose` through [`SignalFiles::rsl`] and
/// [`super::ParsedRsl::refusing`].
fn rsl_refusing(file: &[u8], purpose: Purpose) -> Option<&'static str> {
    let location = url("https://example.test/license.xml");
    poll_ready(SignalFiles::default().rsl(&location, std::future::ready(Some(file.to_vec()))))
        .and_then(|parsed| parsed.refusing(purpose))
}

const FILE: &str = "https://example.test/.well-known/tdmrep.json";

/// A file `depth` levels deep, its rules one array and object in: the rule
/// reserves everything, so a file that reads reserves the URL.
fn nested_rules(depth: usize) -> String {
    let rule = r#"{"location":"/","tdm-reservation":1,"nested":"#;
    let filler = "[".repeat(depth - 2) + &"]".repeat(depth - 2);
    format!("[{rule}{filler}}}]")
}

/// `network.max_json_depth` decides what a file nested this deep says: within
/// it the file reads, past 127 levels too, where the parser alone gave up and
/// left the site's reservation unset; past it the file is refused, naming the
/// setting and the location it was read from.
#[rstest]
#[case::within_the_default(128, 128, Ok(true))]
#[case::past_the_default(129, 128, Err(128))]
#[case::under_a_raised_depth(129, 129, Ok(true))]
#[case::at_the_ceiling(1024, 1024, Ok(true))]
#[case::under_a_lowered_depth(4, 3, Err(3))]
fn the_json_depth_decides_what_a_tdmrep_file_says(
    #[case] depth: usize,
    #[case] limit: u64,
    #[case] wanted: Result<bool, u64>,
) {
    let limits = Limits {
        max_json_depth: limit,
        ..Limits::default()
    };

    let judged = tdmrep(
        nested_rules(depth).as_bytes(),
        &url("https://example.test/a"),
        Purpose::Collect,
        &limits,
    );

    let judged = judged
        .map(|reserved| reserved.is_some())
        .map_err(|exceeded| {
            assert_eq!(exceeded.url, FILE);
            assert_eq!(exceeded.setting, LimitSetting::MaxJsonDepth);
            exceeded.limit
        });
    assert_eq!(judged, wanted);
}

/// A site's file can state any location: one of 24 wildcards before a
/// byte the path lacks is judged against a path of 400 bytes in one pass,
/// as robots.txt's rules are, where trying every split of the path for
/// each wildcard would take longer than the test is given.
#[test]
fn a_hostile_location_of_many_wildcards_is_judged_on_a_long_path() {
    let location = format!("/{}*b", "*a".repeat(24));
    let file = format!(r#"[{{"location":"{location}","tdm-reservation":1}}]"#);
    let at = url(&format!("https://example.test/{}", "a".repeat(400)));

    let reserved = tdmrep(file.as_bytes(), &at, Purpose::Collect, &Limits::default());

    assert_eq!(reserved, Ok(None));
}

/// A license as RSL 1.0 writes one, holding `body`.
fn license(body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><rsl xmlns="https://rslstandard.org/rsl"><content url="https://example.test/"><license>{body}</license></content></rsl>"#
    )
}

#[rstest]
#[case::prohibiting_training(
    license(r#"<prohibits type="usage">ai-train</prohibits>"#),
    [false, true, false]
)]
#[case::prohibiting_all_ai(license(r#"<prohibits type="usage">ai-all</prohibits>"#), [true, true, false])]
#[case::prohibiting_all(license(r#"<prohibits type="usage">all</prohibits>"#), [true, true, true])]
#[case::permitting_search_alone(license(r#"<permits type="usage">search</permits>"#), [true, true, true])]
#[case::permitting_input(
    license(r#"<permits type="usage">search ai-input</permits>"#),
    [false, true, true]
)]
#[case::permitting_ai_index(
    license(r#"<permits type="usage">ai-index</permits>"#),
    [false, true, true]
)]
#[case::prohibiting_ai_index(
    license(r#"<prohibits type="usage">ai-index</prohibits>"#),
    [true, false, false]
)]
#[case::a_prohibition_wins(
    license(r#"<permits type="usage">ai-all</permits><prohibits type="usage">ai-train</prohibits>"#),
    [false, true, true]
)]
#[case::other_types_say_nothing(
    license(r#"<permits type="user">commercial</permits>"#),
    [false, false, false]
)]
#[case::no_license(
    r#"<rsl xmlns="https://rslstandard.org/rsl"></rsl>"#.to_owned(),
    [false, false, false]
)]
#[case::one_license_permitting_is_enough(
    r#"<rsl><content url="/"><license><prohibits type="usage">all</prohibits></license><license><permits type="usage">ai-train</permits></license></content></rsl>"#.to_owned(),
    [true, false, true]
)]
#[case::no_xml("not xml <".to_owned(), [false, false, false])]
fn an_rsl_file_refuses_what_none_of_its_licenses_permits(
    #[case] file: String,
    #[case] expected: [bool; 3],
) {
    assert_eq!(
        refusals(|purpose| rsl_refusing(file.as_bytes(), purpose)),
        expected
    );
}

#[test]
fn no_file_is_judged_against_search() {
    let rsl = license(r#"<prohibits type="usage">all</prohibits>"#);

    assert_eq!(
        (
            content_signals_refusing(&signals(&[("search", false)]), Purpose::Search),
            tdmrep(
                CATALOG_RESERVED.as_bytes(),
                &url("https://example.test/catalog"),
                Purpose::Search,
                &Limits::default(),
            )
            .unwrap(),
            rsl_refusing(rsl.as_bytes(), Purpose::Search),
        ),
        (None, None, None)
    );
}

#[rstest]
#[case::a_tdmrep_meta(r#"<head><meta name="tdm-reservation" content="1"></head>"#, true)]
#[case::a_tdmrep_meta_in_any_case(
    r#"<head><META NAME="TDM-Reservation" content=" 1"></head>"#,
    true
)]
#[case::a_tdmrep_meta_not_reserving(
    r#"<head><meta name="tdm-reservation" content="0"></head>"#,
    false
)]
#[case::no_markup("<p>tdm-reservation</p>", false)]
fn a_documents_meta_reserves_its_rights(#[case] html: &str, #[case] reserved: bool) {
    let (signals, _) = read_markup(&Headers::new(), html, &url("https://example.test/a/b"));

    assert_eq!(
        refusals(|purpose| signals.refusing_with(purpose, None, &[])),
        [reserved; 3]
    );
}

/// An RSL `Link` header field value naming `target`.
fn rsl_link(target: &str) -> String {
    format!(r#"<{target}>; rel="license"; type="application/rsl+xml""#)
}

#[rstest]
#[case::a_link_header(
    vec![rsl_link("https://example.test/license.xml")],
    "",
    Some("https://example.test/license.xml")
)]
#[case::a_relative_link_header_among_others(
    vec![format!("<style.css>; rel=stylesheet, {}", rsl_link("/license.xml"))],
    "",
    Some("https://example.test/license.xml")
)]
#[case::a_license_of_another_type(vec![r#"</license.html>; rel="license""#.to_owned()], "", None)]
#[case::a_link_element(
    vec![],
    r#"<head><base href="/base/"><link rel="license" type="application/rsl+xml" href="license.xml"></head>"#,
    Some("https://example.test/base/license.xml")
)]
#[case::the_header_first(
    vec![rsl_link("/header.xml")],
    r#"<head><link rel="license" type="application/rsl+xml" href="/element.xml"></head>"#,
    Some("https://example.test/header.xml")
)]
#[case::none(vec![], "<head></head>", None)]
fn a_document_names_its_rsl_license(
    #[case] links: Vec<String>,
    #[case] html: &str,
    #[case] expected: Option<&str>,
) {
    let at = url("https://example.test/a/b");
    let headers: Headers = links.into_iter().map(|value| ("link", value)).collect();
    let (signals, _) = read_markup(&headers, html, &at);

    assert_eq!(
        signals.license().map(String::from),
        expected.map(str::to_owned)
    );
}

/// A whole document whose head holds `head`, as a server sends one: its
/// tree is the streaming pass's stack.
fn document(head: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><title>A page</title>{head}</head><body><p>Text</p></body></html>"
    )
}

#[rstest]
#[case::a_tdmrep_meta(&[], r#"<meta name="tdm-reservation" content="1">"#)]
#[case::a_tdmrep_meta_in_any_case(&[], r#"<META NAME="TDM-Reservation" content=" 1">"#)]
#[case::a_tdmrep_meta_not_reserving(&[], r#"<meta name="tdm-reservation" content="0">"#)]
#[case::a_link_element_and_its_base(
    &[],
    r#"<base href="/base/"><link rel="stylesheet" href="s.css"><link rel="license" type="application/rsl+xml" href="license.xml">"#
)]
#[case::a_character_reference_in_its_href(
    &[],
    r#"<link rel="license" type="application/rsl+xml" href="/l&amp;i.xml">"#
)]
#[case::the_header_first(
    &[("link", r#"</header.xml>; rel="license"; type="application/rsl+xml""#)],
    r#"<link rel="license" type="application/rsl+xml" href="/element.xml">"#
)]
#[case::both(
    &[],
    r#"<base href="https://elsewhere.test/"><meta name="tdm-reservation" content="1"><link rel="license" type="application/rsl+xml" href="license.xml">"#
)]
fn a_documents_markup_signals_are_read_in_one_streaming_pass_as_its_tree_holds_them(
    #[case] pairs: &[(&str, &str)],
    #[case] head: &str,
) {
    let at = url("https://example.test/a/b");
    let html = document(head);
    let tree = {
        let work = CountedWork::default();
        let readers = UntouchedReaders::of(UntouchedDemand::default(), &work);
        let parsed = work.parse_html(Row::PageParses, &html);
        readers.use_signals(UseSignals::of(&headers(pairs)), (&html, &parsed), &at)
    };

    let (signals, parses) = read_markup(&headers(pairs), &html, &at);

    assert_eq!((signals, parses), (tree, 0));
}

#[test]
fn a_document_whose_tree_the_pass_cannot_vouch_for_is_parsed_once() {
    // No doctype: quirks mode, whose tree the pass does not follow.
    let html = r#"<head><meta name="tdm-reservation" content="1"></head>"#;

    let (signals, parses) = read_markup(&Headers::new(), html, &url("https://example.test/"));

    assert_eq!(
        (
            signals.refusing_with(Purpose::Collect, None, &[]).is_some(),
            parses
        ),
        (true, 1)
    );
}

#[rstest]
#[case::header_zero_overrides_meta_one_and_origin_one(
    &[("tdm-reservation", "0")],
    r#"<meta name="tdm-reservation" content="1">"#,
    Some(TdmReservation::Reserved),
    false
)]
#[case::header_one_overrides_meta_zero_and_origin_zero(
    &[("tdm-reservation", "1")],
    r#"<meta name="tdm-reservation" content="0">"#,
    Some(TdmReservation::NotReserved),
    true
)]
#[case::meta_zero_overrides_origin_one(
    &[],
    r#"<meta name="tdm-reservation" content="0">"#,
    Some(TdmReservation::Reserved),
    false
)]
#[case::meta_one_overrides_origin_zero(
    &[],
    r#"<meta name="tdm-reservation" content="1">"#,
    Some(TdmReservation::NotReserved),
    true
)]
#[case::origin_one_applies_when_page_signals_are_unset(
    &[],
    "",
    Some(TdmReservation::Reserved),
    true
)]
fn tdmrep_precedence_is_http_header_over_meta_over_origin_file(
    #[case] header_pairs: &[(&str, &str)],
    #[case] head: &str,
    #[case] origin: Option<TdmReservation>,
    #[case] expected_refused: bool,
) {
    let at = url("https://example.test/catalog/1");
    let html = document(head);
    let (streamed, parses) = read_markup(&headers(header_pairs), &html, &at);
    let tree = {
        let work = CountedWork::default();
        let readers = UntouchedReaders::of(UntouchedDemand::default(), &work);
        let parsed = work.parse_html(Row::PageParses, &html);
        readers.use_signals(
            UseSignals::of(&headers(header_pairs)),
            (&html, &parsed),
            &at,
        )
    };
    assert_eq!((&streamed, parses), (&tree, 0));
    assert_eq!(
        refusals(|purpose| streamed.refusing_with(purpose, origin, &[])),
        [expected_refused; 3]
    );
}

#[rstest]
#[case::none("<p>tdm reservation, application/rsl xml</p>", false)]
#[case::a_reservation(r#"<meta name="tdm-reservation" content="1">"#, true)]
#[case::in_any_case(r#"<meta name="TDM-Reservation" content="1">"#, true)]
#[case::an_rsl_type(r#"<link rel="license" type="APPLICATION/RSL+XML">"#, true)]
#[case::at_the_very_end("<p>application/rsl+xml", true)]
#[case::at_the_very_start("tdm-reservation", true)]
fn a_signals_name_is_found_split_at_every_byte_as_whole(#[case] html: &str, #[case] named: bool) {
    assert_eq!(names_signals(html), named);
    for cut in 0..=html.len() {
        let mut names = SignalNames::default();
        names.read(&html.as_bytes()[..cut]);
        names.read(&html.as_bytes()[cut..]);
        assert_eq!(names.named(), named, "cut at {cut}");
    }
    let mut names = SignalNames::default();
    for byte in html.as_bytes() {
        names.read(std::slice::from_ref(byte));
    }
    assert_eq!(names.named(), named, "byte by byte");
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SignalFiles cache and cancel-safety checks"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses AtomicUsize to count fetch invocations"
)]
#[tokio::test]
async fn signal_files_caches_parsed_tdmrep_and_rsl_once_per_url_and_stays_cancel_safe() {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    let files = super::SignalFiles::default();
    let tdm_url = url(FILE);
    let rsl_url = url("https://example.test/license.xml");
    let limits = Limits::default();

    // Cancel safety: dropping a pending fetch keeps nothing so a later reader fetches and caches.
    {
        let mut pending = pin!(files.tdmrep(&tdm_url, &limits, std::future::pending()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));
    }
    {
        let mut pending = pin!(files.rsl(&rsl_url, std::future::pending()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));
    }

    let tdm_fetches = Arc::new(AtomicUsize::new(0));
    let first_tdm = files
        .tdmrep(&tdm_url, &limits, {
            let fetches = Arc::clone(&tdm_fetches);
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(CATALOG_RESERVED.as_bytes().to_vec())
            }
        })
        .await
        .unwrap()
        .unwrap();
    let second_tdm = files
        .tdmrep(&tdm_url, &limits, {
            let fetches = Arc::clone(&tdm_fetches);
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(CATALOG_RESERVED.as_bytes().to_vec())
            }
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tdm_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(
        first_tdm.reservation_for(&url("https://example.test/catalog/1")),
        Some(super::TdmReservation::Reserved)
    );
    assert_eq!(
        second_tdm.reservation_for(&url("https://example.test/catalog/1")),
        Some(super::TdmReservation::Reserved)
    );

    let rsl_fetches = Arc::new(AtomicUsize::new(0));
    let rsl_body = license(r#"<prohibits type="usage">ai-index</prohibits>"#);
    let first_rsl = files
        .rsl(&rsl_url, {
            let fetches = Arc::clone(&rsl_fetches);
            let body = rsl_body.clone();
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(body.into_bytes())
            }
        })
        .await
        .unwrap();
    let second_rsl = files
        .rsl(&rsl_url, {
            let fetches = Arc::clone(&rsl_fetches);
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(rsl_body.into_bytes())
            }
        })
        .await
        .unwrap();
    assert_eq!(rsl_fetches.load(Ordering::SeqCst), 1);
    assert!(first_rsl.refusing(Purpose::AiInput).is_some());
    assert!(second_rsl.refusing(Purpose::AiInput).is_some());
    assert!(second_rsl.refusing(Purpose::AiTrain).is_none());
}

#[rstest]
#[case::https_strips_path_query_fragment_and_userinfo(
    "https://alice:secret@example.test:8443/a/b?x=1#frag",
    Some("https://example.test:8443/.well-known/tdmrep.json")
)]
#[case::http_origin(
    "http://example.test/page",
    Some("http://example.test/.well-known/tdmrep.json")
)]
#[case::ftp_rejected("ftp://example.test/file", None)]
#[case::data_rejected("data:text/html,hello", None)]
#[case::file_rejected("file:///etc/hosts", None)]
fn tdmrep_location_normalizes_http_origins_and_rejects_other_schemes(
    #[case] input: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(
        tdmrep_location(&url(input)).as_ref().map(Url::as_str),
        expected
    );
}

#[rstest]
#[case::https_strips_userinfo_and_fragment_preserving_path_and_query(
    "https://alice:secret@example.test:8443/licenses/rsl.xml?v=1#frag",
    Some("https://example.test:8443/licenses/rsl.xml?v=1")
)]
#[case::http_strips_username_only_and_fragment(
    "http://user@example.test/license.xml#section",
    Some("http://example.test/license.xml")
)]
#[case::ftp_rejected("ftp://example.test/license.xml", None)]
#[case::data_rejected("data:application/rsl+xml,<rsl/>", None)]
#[case::file_rejected("file:///etc/hosts", None)]
fn rsl_location_normalizes_http_urls_and_rejects_other_schemes(
    #[case] input: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(
        rsl_location(&url(input)).as_ref().map(Url::as_str),
        expected
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SignalFiles fragment-stripping checks"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses AtomicUsize to count fetch invocations"
)]
#[tokio::test]
async fn signal_files_strips_rsl_fragments_and_userinfo_while_preserving_queries() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let files = SignalFiles::default();
    let rsl_body = license(r#"<prohibits type="usage">ai-train</prohibits>"#);

    // Non-HTTP(S) schemes are ignored without invoking `fetch`.
    for non_http in [
        "ftp://example.test/license.xml",
        "file:///etc/hosts",
        "data:application/rsl+xml,<rsl/>",
    ] {
        assert!(
            files
                .rsl(&url(non_http), async {
                    panic!("non-HTTP RSL URL must never be fetched: {non_http}");
                })
                .await
                .is_none()
        );
    }

    // `#fragment` and userinfo variations on the same RSL URL (with or without query) share one
    // cache entry, while distinct query strings stay separate.
    let frag_fetches = Arc::new(AtomicUsize::new(0));
    for candidate in [
        "https://alice:secret@example.test/license.xml#first",
        "https://bob:other@example.test/license.xml#second",
        "https://example.test/license.xml",
    ] {
        let fetched = files
            .rsl(&url(candidate), {
                let fetches = Arc::clone(&frag_fetches);
                let body = rsl_body.clone();
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    Some(body.into_bytes())
                }
            })
            .await
            .unwrap();
        assert!(fetched.refusing(Purpose::AiTrain).is_some());
    }
    assert_eq!(frag_fetches.load(Ordering::SeqCst), 1);

    let query_fetches = Arc::new(AtomicUsize::new(0));
    for candidate in [
        "https://user:pw@example.test/license.xml?v=1#a",
        "https://example.test/license.xml?v=1#b",
        "https://example.test/license.xml?v=2#a",
    ] {
        let _ = files
            .rsl(&url(candidate), {
                let fetches = Arc::clone(&query_fetches);
                let body = rsl_body.clone();
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    Some(body.into_bytes())
                }
            })
            .await;
    }
    assert_eq!(query_fetches.load(Ordering::SeqCst), 2);
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async SignalFiles LRU bound checks"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test uses AtomicUsize to count fetch invocations"
)]
#[tokio::test]
async fn signal_files_bounds_tdmrep_and_rsl_caches_by_lru() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rsl_body = license(r#"<prohibits type="usage">ai-train</prohibits>"#);
    let bounded = SignalFiles::default();
    let rsl_count = Arc::new(AtomicUsize::new(0));
    let tdm_count = Arc::new(AtomicUsize::new(0));
    let limits = Limits::default();

    for index in 0..MAX_SIGNAL_FILES {
        let rsl_u = url(&format!("https://o{index}.example.test/license.xml"));
        let _ = bounded
            .rsl(&rsl_u, {
                let fetches = Arc::clone(&rsl_count);
                let body = rsl_body.clone();
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    Some(body.into_bytes())
                }
            })
            .await;
        let tdm_u = url(&format!(
            "https://o{index}.example.test/.well-known/tdmrep.json"
        ));
        let _ = bounded
            .tdmrep(&tdm_u, &limits, {
                let fetches = Arc::clone(&tdm_count);
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    Some(CATALOG_RESERVED.as_bytes().to_vec())
                }
            })
            .await
            .unwrap();
    }
    assert_eq!(rsl_count.load(Ordering::SeqCst), MAX_SIGNAL_FILES);
    assert_eq!(tdm_count.load(Ordering::SeqCst), MAX_SIGNAL_FILES);

    // Touch entry 0 so entry 1 becomes LRU.
    let rsl_0 = url("https://o0.example.test/license.xml");
    let tdm_0 = url("https://o0.example.test/.well-known/tdmrep.json");
    let _ = bounded
        .rsl(&rsl_0, async { panic!("entry 0 should be cached") })
        .await;
    let _ = bounded
        .tdmrep(&tdm_0, &limits, async {
            panic!("entry 0 should be cached")
        })
        .await
        .unwrap();

    // Insert entry MAX_SIGNAL_FILES -> evicts entry 1 (LRU), keeps entry 0.
    let _ = bounded
        .rsl(&url("https://overflow.example.test/license.xml"), {
            let body = rsl_body.clone();
            async move { Some(body.into_bytes()) }
        })
        .await;
    let _ = bounded
        .tdmrep(
            &url("https://overflow.example.test/.well-known/tdmrep.json"),
            &limits,
            async { Some(CATALOG_RESERVED.as_bytes().to_vec()) },
        )
        .await
        .unwrap();

    let _ = bounded
        .rsl(&rsl_0, async { panic!("entry 0 must stay cached") })
        .await;
    let _ = bounded
        .tdmrep(&tdm_0, &limits, async {
            panic!("entry 0 must stay cached")
        })
        .await
        .unwrap();

    let rsl_1_refetched = Arc::new(AtomicUsize::new(0));
    let _ = bounded
        .rsl(&url("https://o1.example.test/license.xml"), {
            let fetches = Arc::clone(&rsl_1_refetched);
            let body = rsl_body.clone();
            async move {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(body.into_bytes())
            }
        })
        .await;
    assert_eq!(rsl_1_refetched.load(Ordering::SeqCst), 1);

    let tdm_1_refetched = Arc::new(AtomicUsize::new(0));
    let _ = bounded
        .tdmrep(
            &url("https://o1.example.test/.well-known/tdmrep.json"),
            &limits,
            {
                let fetches = Arc::clone(&tdm_1_refetched);
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    Some(CATALOG_RESERVED.as_bytes().to_vec())
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(tdm_1_refetched.load(Ordering::SeqCst), 1);
}

#[test]
fn response_site_preferences_matches_canonical_engine_parser_for_http_and_newline_headers() {
    use std::collections::BTreeMap;

    use goodfetch_engine::site_preferences::parse_response_headers;
    use goodfetch_protocol::site_preferences::ResponseSitePreferences;

    let repeated = [
        ("Content-Usage", "ai-use=n, train-ai=n"),
        ("content-usage", "train-ai=y"),
        ("CONTENT-USAGE", "Train-AI=n, search=y"),
        ("tdm-reservation", "1"),
        ("TDM-Reservation", "0"),
        ("tdm-reservation", "invalid"),
        (
            "Link",
            r#"<https://example.test/license.xml>; rel="license"; type="application/rsl+xml""#,
        ),
    ];
    let joined = [
        (
            "content-usage",
            "ai-use=n, train-ai=n\n train-ai=y\r\nTrain-AI=n, search=y",
        ),
        ("tdm-reservation", "1\n0\ninvalid"),
    ];

    let from_repeated = UseSignals::of(&headers(&repeated));
    let from_joined = UseSignals::of(&headers(&joined));
    let canonical = parse_response_headers(repeated);

    let expected = Some(ResponseSitePreferences {
        content_usage: BTreeMap::from([
            ("ai-use".to_owned(), false),
            ("search".to_owned(), true),
            ("train-ai".to_owned(), true),
        ]),
        tdm_reservation: Some(TdmReservation::NotReserved),
    });

    assert_eq!(from_repeated.response_site_preferences(), expected);
    assert_eq!(from_joined.response_site_preferences(), expected);
    assert_eq!(from_repeated.response_site_preferences(), canonical);
    assert_eq!(
        from_repeated.license().as_ref().map(Url::as_str),
        Some("https://example.test/license.xml")
    );
    // Refusal judgement uses the same parsed preferences (ai-use=n, train-ai=y, tdm-reservation=0).
    assert_eq!(
        refusals(|purpose| from_repeated.refusing_with(
            purpose,
            Some(TdmReservation::Reserved),
            &[]
        )),
        [true, false, false]
    );
    assert_eq!(
        refusals(|purpose| from_joined.refusing_with(purpose, Some(TdmReservation::Reserved), &[])),
        [true, false, false]
    );

    // Absent or invalid headers yield None without fabricating an empty struct.
    assert_eq!(
        UseSignals::of(&headers(&[
            ("content-type", "text/html"),
            ("content-usage", "Train-AI=n, ai-use=maybe"),
            ("tdm-reservation", "2"),
        ]))
        .response_site_preferences(),
        None
    );
}
