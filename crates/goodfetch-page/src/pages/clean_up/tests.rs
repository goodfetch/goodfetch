//! A page's formats read with the Clean-up rules: what the main-content
//! step costs a call whose rules removed an element.

use std::sync::mpsc::{self, Sender};

use goodfetch_counted_work::ParsedHtml;
use goodfetch_extractor::{Chosen, Extractor, Found, Serialization};
use goodfetch_protocol::page::{FormatsRequest, PageId};
use rstest::rstest;
use serde_json::{Value, json};

use super::{FormatsRead, ReadRequest, ShareMeasure, read_with_options};
use crate::cdp::SerializedDocument;

fn read(req: ReadRequest<'_>) -> (goodfetch_protocol::page::PageFormats, Option<FormatsRead>) {
    read_with_options(req, None, None)
        .expect("invariant: read without resolve cannot fail passage resolution")
}

/// An article with an ad the Consent prompt runner's selector hides.
const ARTICLE: &str = "<!doctype html><html><head><title>Lines</title></head><body><article>\
    <h1>Choosing a kite line</h1>\
    <p>A kite line has to be strong enough for the pull of the kite in the strongest wind you fly in, and light enough that it does not sag between your hand and the kite on a calm day.</p>\
    <div class=\"ad-slot\"><p>Buy a reel today, at half its price, for one week only.</p></div>\
    <p>Braided polyester is the usual choice for single-line kites: it stretches a little, which softens gusts, and it is cheap enough to replace when it frays on a rough reel.</p>\
    </article></body></html>";

/// A main-content step that reports each of its runs.
struct Counted {
    runs: Sender<()>,
}

impl Extractor for Counted {
    fn main_content(&self, document: ParsedHtml, url: &str) -> Option<Found> {
        self.runs.send(()).unwrap();
        Chosen::default().extractor().main_content(document, url)
    }
}

/// The main-content step's runs and the Provenance entry of one call
/// asking `request` of [`ARTICLE`], its ad hidden, its share measured as
/// `measure` says; none when the call ran no rule.
fn read_measured(request: Value, measure: ShareMeasure) -> (usize, Option<Value>) {
    let (runs, reported) = mpsc::channel();
    let counted = Counted { runs };
    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(request).unwrap();
    let hidden = [".ad-slot".to_owned()];

    let (_, done) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: &counted,
        measure: Some(measure),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });

    (
        reported.try_iter().count(),
        done.and_then(|done| done.entry(&PageId("page-1".to_owned()), None)),
    )
}

/// [`read_measured`] with the default measure, the estimate.
fn read_with_the_ad_hidden(request: Value) -> (usize, Option<Value>) {
    read_measured(request, ShareMeasure::default())
}

/// By default the cleaned document's main content is read once, by the
/// formats, and the share the rules took is estimated from it: the text
/// they removed counts as what the main content lost, so the main content
/// before is the text left and the text removed (ADR 0138).
/// Covers: story:6-10
#[test]
fn by_default_a_call_whose_rules_removed_an_element_reads_its_main_content_once_and_estimates_the_share()
 {
    let (runs, entry) = read_with_the_ad_hidden(json!({ "markdown": true }));
    let entry = entry.unwrap();

    let main_content = &entry["main_content"];
    assert_eq!(
        (
            runs,
            &entry["share_measure"],
            main_content["before"].as_u64()
        ),
        (
            1,
            &json!("estimate"),
            main_content["after"]
                .as_u64()
                .zip(entry["removed_text"].as_u64())
                .map(|(after, removed)| after + removed)
        ),
        "{entry}"
    );
}

/// Under `extraction.removal_share: exact` the cleaned document's main
/// content is read once, by the formats, and the document as served once
/// more, for the share the rules took.
/// Covers: story:6-10
#[test]
fn under_an_exact_share_a_call_whose_rules_removed_an_element_reads_each_documents_main_content_once()
 {
    let (runs, entry) = read_measured(json!({ "markdown": true }), ShareMeasure::Exact);
    let entry = entry.unwrap();

    assert_eq!((runs, &entry["share_measure"]), (2, &json!("exact")));
    assert!(
        entry["main_content"]["before"].as_u64() > entry["main_content"]["after"].as_u64(),
        "{entry}"
    );
}

/// A call that reads nothing from the main content measures no share, so
/// its rules' removal costs it no main-content step.
/// Covers: story:6-10
#[test]
fn a_call_with_no_format_of_the_main_content_reads_no_main_content_for_its_share() {
    let (runs, entry) = read_with_the_ad_hidden(json!({ "html": { "kind": "cleaned" } }));
    let entry = entry.unwrap();

    assert_eq!(
        (
            runs,
            &entry["main_content"],
            entry["removed"].as_array().map(Vec::len)
        ),
        (0, &Value::Null, Some(1))
    );
}

/// A call that reads nothing of the cleaned page, its links alone, runs
/// no rule and leaves Provenance no line of it (ADR 0138's demand plan).
/// Covers: story:6-10
#[test]
fn a_call_reading_nothing_of_the_cleaned_page_runs_no_rule_and_records_none() {
    let (runs, entry) = read_with_the_ad_hidden(json!({ "links": true }));

    assert_eq!((runs, entry), (0, None));
}

/// A browser page's formats read takes one serialization of its DOM and
/// parses it once, whatever it asks for: every format, the runner's hidden
/// selector removed in place on that one tree, with no serialization handed
/// between modules but the cleaned HTML it asks for (ADR 0138).
#[test]
fn a_browser_pages_formats_read_parses_its_serialization_once_with_every_format() {
    let work = goodfetch_counted_work::CountedWork::default();
    let document = SerializedDocument {
        html: ARTICLE
            .replace(
                "</article>",
                "<table><tr><th>Line</th></tr><tr><td>Polyester</td></tr></table>\
                 <a href=\"mailto:kites@kites.test\">Write</a><img src=\"/reel.png\" alt=\"A reel\"></article>",
            )
            .into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(json!({
        "markdown": true,
        "html": { "kind": "cleaned" },
        "text": true,
        "links": true,
        "images": true,
        "media": true,
        "tables": true,
        "metadata": true,
        "contacts": true,
    }))
    .unwrap();
    let hidden = [".ad-slot".to_owned()];

    let (formats, done) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Dom,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &hidden,
        work: &work,
    });

    assert_eq!(work.read(goodfetch_counted_work::Row::PageParses), 1);
    assert!(!formats.html.unwrap().contains("ad-slot"));
    let done = done.unwrap();
    let entry = done.entry(&PageId("page-all".to_owned()), None).unwrap();
    assert_eq!(entry["removed"].as_array().map(Vec::len), Some(1));
    let removed_fields: Vec<&str> = done.removed_fields().names().collect();
    assert_eq!(
        removed_fields,
        vec![
            "main_content",
            "markdown",
            "html",
            "text",
            "images",
            "media",
            "tables",
            "metadata",
            "contacts"
        ]
    );
}

/// Extraction's removal report lists only the cleaned fields requested when
/// removal took elements out, never `links` or `html.raw`, and is empty when
/// nothing was removed (issue 1637).
#[test]
fn removal_report_lists_cleaned_fields_only_when_elements_were_removed() {
    let work = goodfetch_counted_work::CountedWork::default();
    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let request: FormatsRequest =
        serde_json::from_value(json!({ "text": true, "html": { "kind": "raw" }, "links": true }))
            .unwrap();
    let hidden = [".ad-slot".to_owned()];

    let (_, removed) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Dom,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &hidden,
        work: &work,
    });
    let removed_names: Vec<&str> = removed.unwrap().removed_fields().names().collect();
    assert_eq!(removed_names, vec!["main_content", "text"]);

    let (_, untouched) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Dom,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &[],
        work: &work,
    });
    assert!(untouched.unwrap().removed_fields().is_empty());
}

/// An article projected through an open shadow `<slot class="ad-slot">`:
/// removing the empty `<slot>` removes zero text directly (`removed_text == 0`)
/// yet hides the entire slotted article once shadow roots compose.
const SHADOW_SLOT_ARTICLE: &str = "<!doctype html><html><head><title>Slotted</title></head><body>\
    <div id=\"host\"><template shadowrootmode=\"open\"><slot class=\"ad-slot\"></slot></template>\
    <article><h1>Slotted article heading</h1>\
    <p>This article lives in the host light DOM and is projected through the shadow slot so readers see every paragraph of the story when the slot stays intact.</p>\
    <p>Removing the empty shadow slot removes zero characters directly, yet composing the cleaned shadow root excludes the entire article from Main content.</p>\
    </article></div></body></html>";

/// An article with an unrelated promotional banner outside Main content:
/// removing the banner removes substantial text while leaving Main content intact.
const UNRELATED_BANNER_ARTICLE: &str = "<!doctype html><html><head><title>Banner</title></head><body>\
    <nav class=\"ad-slot\"><a href=\"/sale\">Seasonal sale announcement with lengthy promotional copy and discounts across every category in our store today</a> \
    <a href=\"/coupons\">Subscribe now for daily coupons and special seasonal newsletters</a></nav>\
    <main><article><h1>Trimming a kite bridle</h1>\
    <p>Set the tow point slightly forward in stronger wind so the kite climbs cleanly without spinning across the window and holds steady through sharp gusts along the ridge.</p>\
    <p>Move the knot back a few millimeters in light air so the sail catches enough breeze to stay aloft when the evening thermal fades across the open meadow.</p>\
    <p>Check both legs of the bridle for equal tension before launching, because a stretched cord pulls the nose to one side and makes the tail flutter unpredictably.</p>\
    </article></main></body></html>";

/// A deterministic Extractor that returns configured untouched vs cleaned HTML
/// based on whether the `.ad-slot` marker is still in the document, proving
/// `exact` compares the selected Extractor's own Main content lengths.
struct SelectedExtractor {
    untouched: Option<String>,
    cleaned: Option<String>,
    runs: Sender<()>,
}

impl Extractor for SelectedExtractor {
    fn main_content(&self, document: ParsedHtml, _url: &str) -> Option<Found> {
        self.runs.send(()).unwrap();
        let html = if document.html().contains("ad-slot") {
            self.untouched.as_ref()
        } else {
            self.cleaned.as_ref()
        };
        html.cloned().map(Found::of_html)
    }
}

/// An Extractor that always yields `None`, exercising landmark fallback.
struct NoMainContent;

impl Extractor for NoMainContent {
    fn main_content(&self, _document: ParsedHtml, _url: &str) -> Option<Found> {
        None
    }
}

/// `estimate` stays the default and can miss 100% Main content loss when a
/// removed empty shadow `<slot>` hides a slotted article (`removed_text == 0`),
/// while `exact` detects the full loss via its extra untouched-page read.
#[test]
fn estimate_default_misses_loss_from_removed_shadow_slot_hiding_article() {
    assert_eq!(ShareMeasure::default(), ShareMeasure::Estimate);
    let document = SerializedDocument {
        html: SHADOW_SLOT_ARTICLE.into(),
        url: "https://kites.test/slotted".to_owned(),
        base_url: "https://kites.test/slotted".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let hidden = [".ad-slot".to_owned()];

    let est_work = goodfetch_counted_work::CountedWork::default();
    let (est_runs_tx, est_runs_rx) = mpsc::channel();
    let est_extractor = Counted { runs: est_runs_tx };
    let (est_formats, est_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Dom,
        request,
        extractor: &est_extractor,
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &hidden,
        work: &est_work,
    });
    let est_entry = est_read
        .unwrap()
        .entry(&PageId("page-slot-est".to_owned()), None)
        .unwrap();

    assert_eq!(est_formats.markdown.as_deref(), Some(""));
    assert_eq!(est_runs_rx.try_iter().count(), 0);
    assert_eq!(
        est_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        0
    );
    assert_eq!(
        (
            &est_entry["share_measure"],
            &est_entry["removed_text"],
            &est_entry["main_content"],
            &est_entry["share"],
            &est_entry["flagged"],
        ),
        (
            &json!("estimate"),
            &json!(0),
            &json!({ "before": 0, "after": 0 }),
            &json!(0.0),
            &json!(false),
        ),
        "estimate must miss 100% loss when empty shadow slot hides article: {est_entry}"
    );

    let exact_work = goodfetch_counted_work::CountedWork::default();
    let (exact_runs_tx, exact_runs_rx) = mpsc::channel();
    let exact_extractor = Counted {
        runs: exact_runs_tx,
    };
    let (_, exact_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Dom,
        request,
        extractor: &exact_extractor,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &exact_work,
    });
    let exact_entry = exact_read
        .unwrap()
        .entry(&PageId("page-slot-exact".to_owned()), None)
        .unwrap();

    assert_eq!(exact_runs_rx.try_iter().count(), 1);
    assert_eq!(
        exact_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        1
    );
    assert!(
        exact_entry["main_content"]["before"].as_u64() > Some(100),
        "exact must measure the slotted article before slot removal: {exact_entry}"
    );
    assert_eq!(
        (
            &exact_entry["share_measure"],
            &exact_entry["main_content"]["after"],
            &exact_entry["share"],
            &exact_entry["flagged"],
        ),
        (&json!("exact"), &json!(0), &json!(1.0), &json!(true)),
        "{exact_entry}"
    );
}

/// `estimate` can overstate Main content loss (and flag > 20%) when an
/// unrelated banner outside Main content is removed, while `exact` reports
/// zero loss and stays unflagged.
#[test]
fn estimate_default_overstates_loss_when_unrelated_banner_is_removed() {
    let document = SerializedDocument {
        html: UNRELATED_BANNER_ARTICLE.into(),
        url: "https://kites.test/banner".to_owned(),
        base_url: "https://kites.test/banner".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let hidden = [".ad-slot".to_owned()];

    let (_, est_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let est_entry = est_read
        .unwrap()
        .entry(&PageId("page-banner-est".to_owned()), None)
        .unwrap();
    assert_eq!(est_entry["share_measure"], json!("estimate"));
    assert!(
        est_entry["share"].as_f64() > Some(0.20),
        "expected estimate to overstate unrelated banner removal above 20%: {est_entry}"
    );
    assert_eq!(est_entry["flagged"], json!(true), "{est_entry}");

    let (_, exact_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let exact_entry = exact_read
        .unwrap()
        .entry(&PageId("page-banner-exact".to_owned()), None)
        .unwrap();
    assert_eq!(exact_entry["share_measure"], json!("exact"));
    assert!(
        exact_entry["main_content"]["before"].as_u64() > Some(100),
        "{exact_entry}"
    );
    assert_eq!(
        exact_entry["main_content"]["before"], exact_entry["main_content"]["after"],
        "unrelated banner removal must not reduce Main content: {exact_entry}"
    );
    assert_eq!(
        (&exact_entry["share"], &exact_entry["flagged"]),
        (&json!(0.0), &json!(false)),
        "{exact_entry}"
    );
}

/// Under `exact`, the selected Extractor's Main content lengths are compared
/// before and after removal: exact 20% stays unflagged and just over 20% is
/// flagged.
#[test]
fn exact_compares_selected_extractor_lengths_at_the_twenty_percent_boundary() {
    let page = SerializedDocument {
        html: "<!doctype html><html><head><title>Boundary</title></head><body>\
               <div class=\"ad-slot\">ad</div><p>body</p></body></html>"
            .into(),
        url: "https://kites.test/boundary".to_owned(),
        base_url: "https://kites.test/boundary".to_owned(),
    };
    let hidden = [".ad-slot".to_owned()];
    let text_req: FormatsRequest = serde_json::from_value(json!({ "text": true })).unwrap();

    // 1) Exactly 20% (100 -> 80): unflagged.
    let (tx, rx) = mpsc::channel();
    let exact_20 = SelectedExtractor {
        untouched: Some(format!("<p>{}</p>", "a".repeat(100))),
        cleaned: Some(format!("<p>{}</p>", "a".repeat(80))),
        runs: tx,
    };
    let (_, read_20) = read(ReadRequest {
        document: &page,
        kept: None,
        serialization: Serialization::Served,
        request: text_req,
        extractor: &exact_20,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry_20 = read_20
        .unwrap()
        .entry(&PageId("p-20".to_owned()), None)
        .unwrap();
    assert_eq!(rx.try_iter().count(), 2);
    assert_eq!(
        (
            &entry_20["main_content"],
            &entry_20["share"],
            &entry_20["flagged"],
        ),
        (
            &json!({ "before": 100, "after": 80 }),
            &json!(0.2),
            &json!(false),
        ),
        "exact 20% loss must not be flagged: {entry_20}"
    );

    // 2) Just over 20% (500 -> 399): flagged.
    let (tx, rx) = mpsc::channel();
    let over_20 = SelectedExtractor {
        untouched: Some(format!("<p>{}</p>", "b".repeat(500))),
        cleaned: Some(format!("<p>{}</p>", "b".repeat(399))),
        runs: tx,
    };
    let (_, read_over) = read(ReadRequest {
        document: &page,
        kept: None,
        serialization: Serialization::Served,
        request: text_req,
        extractor: &over_20,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry_over = read_over
        .unwrap()
        .entry(&PageId("p-over".to_owned()), None)
        .unwrap();
    assert_eq!(rx.try_iter().count(), 2);
    assert_eq!(
        entry_over["main_content"],
        json!({ "before": 500, "after": 399 })
    );
    assert!(entry_over["share"].as_f64() > Some(0.20));
    assert_eq!(entry_over["flagged"], json!(true), "{entry_over}");
}

/// Under `exact`, missing measurements stay unflagged, with no extra untouched
/// read when nothing was removed and zero measured loss when neither document
/// yields Main content.
#[test]
fn exact_keeps_no_removal_and_missing_main_content_unflagged() {
    let page = SerializedDocument {
        html: "<!doctype html><html><head><title>Boundary</title></head><body>\
               <div class=\"ad-slot\">ad</div><p>body</p></body></html>"
            .into(),
        url: "https://kites.test/boundary".to_owned(),
        base_url: "https://kites.test/boundary".to_owned(),
    };
    let hidden = [".ad-slot".to_owned()];
    let text_req: FormatsRequest = serde_json::from_value(json!({ "text": true })).unwrap();

    // Nothing removed -> no share, no second read.
    let (tx, rx) = mpsc::channel();
    let no_removal = SelectedExtractor {
        untouched: Some("<p>untouched</p>".to_owned()),
        cleaned: Some("<p>cleaned</p>".to_owned()),
        runs: tx,
    };
    let (_, read_none) = read(ReadRequest {
        document: &page,
        kept: None,
        serialization: Serialization::Served,
        request: text_req,
        extractor: &no_removal,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &[],
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry_none = read_none
        .unwrap()
        .entry(&PageId("p-none".to_owned()), None)
        .unwrap();
    assert_eq!(rx.try_iter().count(), 1);
    assert_eq!(
        (
            &entry_none["main_content"],
            &entry_none["share"],
            &entry_none["flagged"]
        ),
        (&Value::Null, &json!(0.0), &json!(false)),
        "{entry_none}"
    );

    // Untouched and cleaned both yield no Main content (landmark-only doc) -> before=0, unflagged.
    let empty_doc = SerializedDocument {
        html: "<!doctype html><html><head><title>Empty</title></head><body>\
               <nav><div class=\"ad-slot\">ad</div></nav></body></html>"
            .into(),
        url: "https://kites.test/empty".to_owned(),
        base_url: "https://kites.test/empty".to_owned(),
    };
    let (tx, _rx) = mpsc::channel();
    let missing_mc = SelectedExtractor {
        untouched: None,
        cleaned: None,
        runs: tx,
    };
    let (_, read_missing) = read(ReadRequest {
        document: &empty_doc,
        kept: None,
        serialization: Serialization::Served,
        request: text_req,
        extractor: &missing_mc,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry_missing = read_missing
        .unwrap()
        .entry(&PageId("p-missing".to_owned()), None)
        .unwrap();
    assert_eq!(
        (
            &entry_missing["main_content"],
            &entry_missing["share"],
            &entry_missing["flagged"],
        ),
        (
            &json!({ "before": 0, "after": 0 }),
            &json!(0.0),
            &json!(false),
        ),
        "{entry_missing}"
    );
}

/// Under `exact`, different words of equal non-whitespace length yield zero
/// measured loss because `exact` compares Main content lengths, not word
/// identity.
#[test]
fn exact_equal_length_different_words_measures_zero_loss() {
    let page = SerializedDocument {
        html: "<!doctype html><html><head><title>Boundary</title></head><body>\
               <div class=\"ad-slot\">ad</div><p>body</p></body></html>"
            .into(),
        url: "https://kites.test/boundary".to_owned(),
        base_url: "https://kites.test/boundary".to_owned(),
    };
    let hidden = [".ad-slot".to_owned()];
    let text_req: FormatsRequest = serde_json::from_value(json!({ "text": true })).unwrap();
    let (tx, rx) = mpsc::channel();
    let equal_len = SelectedExtractor {
        untouched: Some("<p>alpha beta gamma</p>".to_owned()),
        cleaned: Some("<p>delta epsil zeta</p>".to_owned()),
        runs: tx,
    };
    let (formats_eq, read_eq) = read(ReadRequest {
        document: &page,
        kept: None,
        serialization: Serialization::Served,
        request: text_req,
        extractor: &equal_len,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry_eq = read_eq
        .unwrap()
        .entry(&PageId("p-eq".to_owned()), None)
        .unwrap();
    assert_eq!(rx.try_iter().count(), 2);
    assert_eq!(formats_eq.text.as_deref(), Some("delta epsil zeta"));
    assert_eq!(
        (
            &entry_eq["main_content"],
            &entry_eq["share"],
            &entry_eq["flagged"]
        ),
        (
            &json!({ "before": 14, "after": 14 }),
            &json!(0.0),
            &json!(false),
        ),
        "equal-length different words must measure 0% length loss: {entry_eq}"
    );
}

/// With logging on, cleaned-page reads emit one `formats` entry even when
/// nothing was removed.
#[rstest]
#[case::markdown(json!({ "markdown": true }))]
#[case::text(json!({ "text": true }))]
#[case::cleaned_html(json!({ "html": { "kind": "cleaned" } }))]
fn cleaned_reads_emit_formats_entry_even_without_removal(#[case] req_json: Value) {
    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(req_json.clone()).unwrap();
    let (_, done) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::default()),
        cosmetic: None,
        hidden: &[],
        work: &goodfetch_counted_work::CountedWork::default(),
    });
    let entry = done
        .unwrap_or_else(|| panic!("expected formats entry for {req_json}"))
        .entry(&PageId("p-clean".to_owned()), None)
        .unwrap();
    assert_eq!(
        (
            &entry["action"],
            &entry["removed"],
            &entry["removed_text"],
            &entry["main_content"],
            &entry["share"],
            &entry["flagged"],
        ),
        (
            &json!("formats"),
            &json!([]),
            &json!(0),
            &Value::Null,
            &json!(0.0),
            &json!(false),
        ),
        "{req_json}: {entry}"
    );
}

/// With logging on, empty, links-only, and raw-only requests emit no `formats`
/// entry and skip page parse and share-readability work.
#[rstest]
#[case::empty(json!({}))]
#[case::links_only(json!({ "links": true }))]
#[case::raw_html(json!({ "html": { "kind": "raw" } }))]
fn uncleaned_reads_emit_no_formats_entry(#[case] req_json: Value) {
    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let hidden = [".ad-slot".to_owned()];
    let request: FormatsRequest = serde_json::from_value(req_json.clone()).unwrap();
    let work = goodfetch_counted_work::CountedWork::default();
    let (_, done) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: Chosen::default().extractor(),
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &work,
    });
    assert!(done.is_none(), "expected no formats entry for {req_json}");
    assert_eq!(work.read(goodfetch_counted_work::Row::PageParses), 0);
    assert_eq!(
        work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        0
    );
}

/// Preserves reader order (`html.raw` sees untouched markup before `CleanUp`),
/// landmark fallback when the Extractor returns `None`, and F1 counts
/// (`F1.parses`, `F1.selector_compilations`, `F1.tree_copies`) across three
/// pages.
#[test]
fn preserves_reader_order_landmark_fallback_and_f1_counts_over_three_units() {
    let work = goodfetch_counted_work::CountedWork::default();
    let hidden = [".ad-slot".to_owned()];
    let request: FormatsRequest =
        serde_json::from_value(json!({ "text": true, "html": { "kind": "raw" } })).unwrap();
    let mut compilations_after_first = 0;

    for index in 0..3 {
        let html = format!(
            "<!doctype html><html><head><title>Page {index}</title></head><body>\
             <nav>Site menu navigation</nav>\
             <div class=\"ad-slot\">Ad banner {index}</div>\
             <p>Primary fallback body paragraph {index}.</p>\
             <footer>Copyright notice</footer></body></html>"
        );
        let document = SerializedDocument {
            html: html.into(),
            url: format!("https://kites.test/page/{index}"),
            base_url: format!("https://kites.test/page/{index}"),
        };
        let (formats, done) = read(ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request,
            extractor: &NoMainContent,
            measure: Some(ShareMeasure::default()),
            cosmetic: None,
            hidden: &hidden,
            work: &work,
        });
        assert!(done.is_some());
        // Reader order: raw HTML sees untouched ad; cleaned text removes ad and landmarks.
        assert!(formats.html.as_deref().unwrap().contains("Ad banner"));
        let text = formats.text.as_deref().unwrap();
        assert!(text.contains(&format!("Primary fallback body paragraph {index}.")));
        assert!(!text.contains("Ad banner"));
        assert!(!text.contains("Site menu navigation"));
        assert!(!text.contains("Copyright notice"));
        if index == 0 {
            compilations_after_first =
                work.read(goodfetch_counted_work::Row::PageSelectorCompilations);
        }
    }

    assert_eq!(work.read(goodfetch_counted_work::Row::PageParses), 3);
    assert_eq!(
        work.read(goodfetch_counted_work::Row::PageSelectorCompilations),
        compilations_after_first,
        "marginal F1.selector_compilations after first unit must be 0"
    );
    assert!(work.read(goodfetch_counted_work::Row::PageTreeCopies) <= 3);
}

/// With `provenance.log` off (`measure = None`), cosmetic removal still cleans
/// the requested formats and reports `removed_fields` for sample comparison,
/// while skipping `ShareMeasure::Exact`'s extra untouched-page read
/// (`F1.share_readability_runs == 0`, no second parse/tree copy) and returning
/// `None` from `FormatsRead::entry` (#4887).
#[test]
fn logging_off_delivers_cleaned_formats_and_removed_fields_without_exact_share_or_trace_entry() {
    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/journal/lines".to_owned(),
        base_url: "https://kites.test/journal/lines".to_owned(),
    };
    let request: FormatsRequest = serde_json::from_value(
        json!({ "markdown": true, "html": { "kind": "cleaned" }, "text": true }),
    )
    .unwrap();
    let hidden = [".ad-slot".to_owned()];

    let on_work = goodfetch_counted_work::CountedWork::default();
    let (on_tx, on_rx) = mpsc::channel();
    let on_extractor = Counted { runs: on_tx };
    let (on_formats, on_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: &on_extractor,
        measure: Some(ShareMeasure::Exact),
        cosmetic: None,
        hidden: &hidden,
        work: &on_work,
    });
    let on_read = on_read.unwrap();
    let on_entry = on_read
        .entry(&PageId("p-on".to_owned()), None)
        .expect("logging on must emit formats entry");

    let off_work = goodfetch_counted_work::CountedWork::default();
    let (off_tx, off_rx) = mpsc::channel();
    let off_extractor = Counted { runs: off_tx };
    let (off_formats, off_read) = read(ReadRequest {
        document: &document,
        kept: None,
        serialization: Serialization::Served,
        request,
        extractor: &off_extractor,
        measure: None,
        cosmetic: None,
        hidden: &hidden,
        work: &off_work,
    });
    let off_read = off_read.unwrap();

    assert_eq!(off_formats, on_formats);
    assert!(
        !off_formats
            .markdown
            .as_deref()
            .unwrap()
            .contains("Buy a reel today")
    );
    assert!(!off_formats.html.as_deref().unwrap().contains("ad-slot"));
    assert_eq!(
        off_read.removed_fields().names().collect::<Vec<_>>(),
        on_read.removed_fields().names().collect::<Vec<_>>(),
    );
    assert_eq!(
        off_read.removed_fields().names().collect::<Vec<_>>(),
        vec!["main_content", "markdown", "html", "text"]
    );
    assert_eq!(on_entry["share_measure"], json!("exact"));
    assert!(
        off_read.entry(&PageId("p-off".to_owned()), None).is_none(),
        "logging off must assemble no formats Provenance entry"
    );
    assert_eq!(on_rx.try_iter().count(), 2);
    assert_eq!(
        on_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        1
    );
    assert_eq!(on_work.read(goodfetch_counted_work::Row::PageParses), 2);
    assert_eq!(off_rx.try_iter().count(), 1);
    assert_eq!(
        off_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        0
    );
    assert_eq!(off_work.read(goodfetch_counted_work::Row::PageParses), 1);
}

/// On a served document with a kept tree, logging off (`measure = None`) copies
/// the tree once for cleaned formatting and skips the extra tree copy and
/// `F1.share_readability_runs` read that `ShareMeasure::Exact` takes, across
/// three pages (#4887).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test parses each page once to construct the kept tree handed to clean_up::read (ADR 0138)"
)]
fn logging_off_with_kept_tree_skips_exact_share_tree_copy_over_three_units() {
    let hidden = [".ad-slot".to_owned()];
    let request: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();

    let on_work = goodfetch_counted_work::CountedWork::default();
    let off_work = goodfetch_counted_work::CountedWork::default();
    let mut off_compilations_after_first = 0;

    for index in 0..3 {
        let html = ARTICLE.replace(
            "Choosing a kite line",
            &format!("Choosing kite line {index}"),
        );
        let document = SerializedDocument {
            html: html.into(),
            url: format!("https://kites.test/kept/{index}"),
            base_url: format!("https://kites.test/kept/{index}"),
        };
        let on_kept = on_work.parse_html(goodfetch_counted_work::Row::PageParses, &document.html);
        let off_kept = off_work.parse_html(goodfetch_counted_work::Row::PageParses, &document.html);

        let (on_formats, on_read) = read(ReadRequest {
            document: &document,
            kept: Some(&on_kept),
            serialization: Serialization::Served,
            request,
            extractor: Chosen::default().extractor(),
            measure: Some(ShareMeasure::Exact),
            cosmetic: None,
            hidden: &hidden,
            work: &on_work,
        });
        let (off_formats, off_read) = read(ReadRequest {
            document: &document,
            kept: Some(&off_kept),
            serialization: Serialization::Served,
            request,
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &hidden,
            work: &off_work,
        });
        let on_read = on_read.unwrap();
        let off_read = off_read.unwrap();
        assert_eq!(off_formats, on_formats);
        assert_eq!(
            off_read.removed_fields().names().collect::<Vec<_>>(),
            vec!["main_content", "markdown"]
        );
        assert!(
            on_read
                .entry(&PageId(format!("on-{index}")), None)
                .is_some()
        );
        assert!(
            off_read
                .entry(&PageId(format!("off-{index}")), None)
                .is_none()
        );
        if index == 0 {
            off_compilations_after_first =
                off_work.read(goodfetch_counted_work::Row::PageSelectorCompilations);
        }
    }

    assert_eq!(on_work.read(goodfetch_counted_work::Row::PageParses), 3);
    assert_eq!(on_work.read(goodfetch_counted_work::Row::PageTreeCopies), 6);
    assert_eq!(
        on_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        3
    );

    assert_eq!(off_work.read(goodfetch_counted_work::Row::PageParses), 3);
    assert_eq!(
        off_work.read(goodfetch_counted_work::Row::PageTreeCopies),
        3
    );
    assert_eq!(
        off_work.read(goodfetch_counted_work::Row::PageShareReadabilityRuns),
        0
    );
    assert_eq!(
        off_work.read(goodfetch_counted_work::Row::PageSelectorCompilations),
        off_compilations_after_first,
        "marginal F1.selector_compilations after first unit must be 0"
    );
}

/// `clean_up::read_with_options` extracts cited passages in one pass, resolves
/// exact citations against the observed source and effective Extractor, and
/// rejects source changes, mismatched extractors, and invalid UTF-8 ranges with
/// typed `PassageInvalidDetails` (#4864).
///
/// Covers: `error:passage_invalid`
#[test]
fn read_with_resolve_verifies_citations_and_rejects_mismatches() {
    use goodfetch_protocol::page::PassageRejectionReason;

    let html = ARTICLE.replace("Choosing a kite line", "Choosing a résumé kite line");
    let document = SerializedDocument {
        html: html.clone().into(),
        url: "https://kites.test/passages".to_owned(),
        base_url: "https://kites.test/passages".to_owned(),
    };
    let request: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let work = goodfetch_counted_work::CountedWork::default();

    let (formats, _) = read_with_options(
        ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request,
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &[],
            work: &work,
        },
        None,
        None,
    )
    .expect("passages extraction succeeds");
    assert_eq!(work.read(goodfetch_counted_work::Row::PageParses), 1);
    assert_eq!(work.read(goodfetch_counted_work::Row::PageTreeCopies), 0);

    let passages = formats.passages.as_ref().expect("passages populated");
    assert_ne!(passages.passages.len(), 0);
    let citation = passages.passages[0].citation.clone();

    let (resolved_formats, _) = read_with_options(
        ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request: FormatsRequest::default(),
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &[],
            work: &work,
        },
        Some(&citation),
        None,
    )
    .expect("valid citation resolves");
    let resolved = resolved_formats.resolved.expect("resolved passage present");
    assert_eq!(resolved.excerpt, passages.passages[0].excerpt);
    assert_eq!(resolved.heading_path, passages.passages[0].heading_path);
    assert_eq!(resolved.source_sha256, passages.source_sha256);

    // Changed source document is rejected.
    let changed_doc = SerializedDocument {
        html: html.replace("résumé", "resume").into(),
        url: document.url.clone(),
        base_url: document.base_url.clone(),
    };
    let err = read_with_options(
        ReadRequest {
            document: &changed_doc,
            kept: None,
            serialization: Serialization::Served,
            request: FormatsRequest::default(),
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &[],
            work: &work,
        },
        Some(&citation),
        None,
    )
    .err()
    .expect("changed source must be rejected");
    assert_eq!(err.reason, PassageRejectionReason::SourceChanged);

    // Mismatched Extractor is rejected.
    let other_extractor = Chosen {
        built_in: goodfetch_extractor::BuiltIn::Trafilatura,
        attempts: goodfetch_extractor::Attempts::default(),
    };
    let err = read_with_options(
        ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request: FormatsRequest::default(),
            extractor: other_extractor.extractor(),
            measure: None,
            cosmetic: None,
            hidden: &[],
            work: &work,
        },
        Some(&citation),
        None,
    )
    .err()
    .expect("mismatched extractor must be rejected");
    assert_eq!(err.reason, PassageRejectionReason::ExtractionMismatch);
}

/// `clean_up::read_with_options` applies local passage ranking and exact token
/// budgeting in one single pass without extra F1 parses or tree copies (#4866).
#[test]
fn read_with_options_ranks_and_budgets_passages_in_one_pass() {
    use goodfetch_protocol::page::{PassageRankMode, PassageSelection, TokenCountMode};

    let document = SerializedDocument {
        html: ARTICLE.into(),
        url: "https://kites.test/selection".to_owned(),
        base_url: "https://kites.test/selection".to_owned(),
    };
    let selection = PassageSelection {
        query: Some("braided polyester gusts".to_owned()),
        rank: Some(PassageRankMode::Keyword),
        max_tokens: Some(64),
        token_count: Some(TokenCountMode::Exact),
        numbered_links: false,
    };
    let work = goodfetch_counted_work::CountedWork::default();
    let (formats, _) = read_with_options(
        ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request: FormatsRequest::default(),
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &[],
            work: &work,
        },
        None,
        Some(&selection),
    )
    .expect("passage selection succeeds");

    assert_eq!(work.read(goodfetch_counted_work::Row::PageParses), 1);
    assert_eq!(work.read(goodfetch_counted_work::Row::PageTreeCopies), 0);
    let passages = formats.passages.expect("passages present");
    assert!(passages.passages[0].excerpt.contains("Braided polyester"));
    let budget = passages.budget.expect("budget present");
    assert_eq!(budget.used.mode, TokenCountMode::Exact);
    assert!(budget.used.tokens <= 64);
    assert_ne!(passages.chunks.len(), 0);

    // Selection-only cleaned read reports both `main_content` and `passages` in `RemovedFields`.
    let hidden = [".ad-slot".to_owned()];
    let (_, cleaned_read) = read_with_options(
        ReadRequest {
            document: &document,
            kept: None,
            serialization: Serialization::Served,
            request: FormatsRequest::default(),
            extractor: Chosen::default().extractor(),
            measure: None,
            cosmetic: None,
            hidden: &hidden,
            work: &work,
        },
        None,
        Some(&selection),
    )
    .expect("cleaned selection read succeeds");
    let fields: Vec<&str> = cleaned_read
        .expect("cleaned read present")
        .removed_fields()
        .names()
        .collect();
    assert_eq!(fields, vec!["main_content", "passages"]);
}
