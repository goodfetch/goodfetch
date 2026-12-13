//! Deterministic benchmark scenarios for `goodfetch-clean-up-rules` (ADR 0071):
//! multi-engine `adblock` request matching ([`matching::judge`]) and
//! extraction-side cosmetic element removal ([`removal::remove`]).
#![expect(
    clippy::disallowed_methods,
    reason = "benchmark setup parses fixture HTML outside any page's Shared path (ADR 0138)"
)]

use std::fmt::Write as _;
use std::sync::LazyLock;

use goodfetch_clean_up_rules::matching::{Choices, Request, ResourceKind, Verdict, judge};
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_clean_up_rules::removal::{HostCache, Rules, remove};
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};

const PAGE_URL: &str = "https://news.example/world/2026/benchmark-story";
const RULES_VERSION: &str = "bench-embedded-v1";

static EMBEDDED: LazyLock<FilterLists> =
    LazyLock::new(|| FilterLists::embedded().expect("invariant: embedded FilterLists deserialize"));

static NEVER_BLOCK: LazyLock<NeverBlock> = LazyLock::new(NeverBlock::new);

/// Owned request tuple for deterministic multi-engine matching benchmarks.
struct OwnedRequest {
    url: String,
    source_url: String,
    kind: ResourceKind,
    method: &'static str,
}

/// Preloaded multi-engine matching fixture built outside the measured region.
pub(crate) struct MatchFixture {
    choices: Choices,
    requests: Vec<OwnedRequest>,
}

/// Preloaded element-removal fixture with pre-warmed host rules and a freshly
/// parsed DOM tree ready for in-place removal.
pub(crate) struct RemovalFixture {
    choices: Choices,
    hosts: HostCache,
    work: CountedWork,
    document: ParsedHtml,
}

fn all_lists_choices() -> Choices {
    Choices {
        ads: true,
        trackers: true,
        annoyances: true,
        extra: false,
        first_party_scripts: true,
        block_resources: vec![ResourceKind::Font],
    }
}

/// Builds a deterministic batch of `count` requests spanning ad networks,
/// trackers, annoyances, first-party scripts, regular assets, and blocked fonts.
pub(crate) fn match_fixture(count: usize) -> MatchFixture {
    // Force one-time deserialization of the embedded multi-engine lists during
    // setup so the measured region measures matching alone.
    let _ = &*EMBEDDED;
    let _ = &*NEVER_BLOCK;

    let templates: [(&str, ResourceKind); 10] = [
        (
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            ResourceKind::Script,
        ),
        (
            "https://www.google-analytics.com/analytics.js",
            ResourceKind::Script,
        ),
        (
            "https://securepubads.g.doubleclick.net/gampad/ads?sz=300x250",
            ResourceKind::Xhr,
        ),
        (
            "https://connect.facebook.net/en_US/fbevents.js",
            ResourceKind::Script,
        ),
        (
            "https://news.example/static/app.bundle.js",
            ResourceKind::Script,
        ),
        (
            "https://news.example/static/article.css",
            ResourceKind::Stylesheet,
        ),
        (
            "https://cdn.news.example/images/hero.webp",
            ResourceKind::Image,
        ),
        (
            "https://cdn.news.example/fonts/serif.woff2",
            ResourceKind::Font,
        ),
        (
            "https://news.example/api/comments?page=1",
            ResourceKind::Xhr,
        ),
        (
            "https://cdn.cookielaw.org/scripttemplates/otSDKStub.js",
            ResourceKind::Script,
        ),
    ];

    let mut requests = Vec::with_capacity(count);
    for index in 0..count {
        let (base_url, kind) = templates[index % templates.len()];
        let sep = if base_url.contains('?') { '&' } else { '?' };
        requests.push(OwnedRequest {
            url: format!("{base_url}{sep}req={index}"),
            source_url: PAGE_URL.to_owned(),
            kind,
            method: "GET",
        });
    }

    MatchFixture {
        choices: all_lists_choices(),
        requests,
    }
}

/// Evaluates `matching::judge` across every request in `fixture`, returning a
/// checksum of blocked/stand-in/allowed outcomes.
pub(crate) fn match_requests(fixture: &MatchFixture) -> usize {
    let mut blocked = 0usize;
    let mut allowed = 0usize;
    for item in &fixture.requests {
        let req = Request {
            url: &item.url,
            source_url: &item.source_url,
            kind: item.kind,
            method: item.method,
        };
        match judge(&req, &NEVER_BLOCK, Some(&EMBEDDED), &fixture.choices) {
            Verdict::Blocked(_) | Verdict::StandIn { .. } | Verdict::ResourceBlocked => {
                blocked += 1;
            }
            _ => allowed += 1,
        }
    }
    assert!(
        blocked > 0 && allowed > 0,
        "fixture must exercise both blocked ({blocked}) and allowed ({allowed}) paths"
    );
    blocked * 1_000 + allowed
}

/// Generates a deterministic article HTML page populated with realistic ad,
/// cookie-banner, newsletter-modal, and shadow-root clutter elements.
fn benchmark_html(sections: usize) -> String {
    let mut html = String::with_capacity(sections * 1_024 + 4_096);
    html.push_str(
        "<!doctype html><html lang=\"en\"><head><title>Benchmark Story</title></head><body>",
    );
    html.push_str("<div id=\"cookie-banner\" class=\"cookie-notice cookie-banner\">Accept cookies <a href=\"/privacy\">Policy</a></div>");
    html.push_str("<div class=\"ad-banner ad-container sponsored-content\" data-ad-slot=\"top\">Sponsored Top Banner</div>");
    html.push_str("<main><article><h1>Performance Engineering in Practice</h1>");
    for idx in 0..sections {
        let _ = write!(
            html,
            "<section id=\"sec-{idx}\"><h2>Section {idx}</h2>\
             <p>Deterministic measurement isolates algorithmic allocation and matching cost from host noise in section {idx}. \
             <a href=\"https://news.example/ref/{idx}\">Reference {idx}</a></p>\
             <div class=\"ad-slot adsbox google-ad\" id=\"ad-slot-{idx}\">Promoted Widget {idx} <a href=\"https://ads.example/click/{idx}\">Buy</a></div>\
             <aside class=\"newsletter-popup social-share-bar\">Subscribe for updates {idx}</aside>\
             </section>"
        );
    }
    html.push_str("<div id=\"shadow-host\"><template shadowrootmode=\"open\"><div class=\"ad-banner\">Shadow Ad</div><p>Visible shadow text</p></template></div>");
    html.push_str(
        "</article></main><footer><p>Copyright 2026 News Example</p></footer></body></html>",
    );
    html
}

/// Builds a [`RemovalFixture`] with embedded lists loaded, `HostCache` warmed
/// once for [`PAGE_URL`], and a freshly parsed HTML tree for the measured pass.
pub(crate) fn removal_fixture(sections: usize) -> RemovalFixture {
    let choices = all_lists_choices();
    let hosts = HostCache::new(64);
    let work = CountedWork::default();
    let html = benchmark_html(sections);

    // Warm the host cache and removal-only engines once during setup so the
    // measured region captures steady-state extraction-side element removal.
    let warm_doc = work.parse_html(Row::PageParses, &html);
    let _ = remove(
        &warm_doc,
        PAGE_URL,
        Rules {
            lists: &EMBEDDED,
            version: RULES_VERSION,
            choices: &choices,
            hosts: &hosts,
        },
        &work,
    );

    let document = work.parse_html(Row::PageParses, &html);
    RemovalFixture {
        choices,
        hosts,
        work,
        document,
    }
}

/// Runs [`removal::remove`] in place on `fixture.document` and returns the
/// combined count of removed elements and removed visible text length.
pub(crate) fn remove_elements(fixture: &RemovalFixture) -> usize {
    let removal = remove(
        &fixture.document,
        PAGE_URL,
        Rules {
            lists: &EMBEDDED,
            version: RULES_VERSION,
            choices: &fixture.choices,
            hosts: &fixture.hosts,
        },
        &fixture.work,
    );
    assert!(
        !removal.removed.is_empty(),
        "fixture must match and remove at least one cosmetic element"
    );
    removal.removed.len() + removal.removed_text
}
