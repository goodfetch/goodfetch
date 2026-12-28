//! The extractor's benchmark scenarios (ADR 0071; spec #580's performance
//! budgets; spec #4662): `formats` over a pinned page of at least 1 MiB,
//! with separate multi-format, Markdown-only, and per-stage (`parse`,
//! `clean`, `extract`, `format`) entry points.
//!
//! Results are summarized by a non-allocating length digest rather than
//! `{read:?}` debug formatting so instruction and heap measurements reflect
//! extraction itself.

use dom_query::Matcher;
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_extractor::{
    Chosen, CleanUp, Context, Document, Serialization, formats, measured_formats_of,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
    PageFormats, TablesFormat,
};

/// The page's URL, its base URL too.
const URL: &str = "https://kites.test/journal/bridle";

/// The size the page reaches at least, in bytes.
const SIZE: usize = 1 << 20;

/// The page's head.
const HEAD: &str = r#"<!doctype html>
<html lang="en-GB">
<head>
<meta charset="utf-8">
<title>The bridle journal | Northwind</title>
<meta name="description" content="Every bridle we rigged, measured and flew.">
<link rel="canonical" href="/journal/bridle">
<meta property="og:title" content="The bridle journal">
<meta property="og:image" content="https://cdn.kites.test/bridle.jpg">
<meta name="twitter:card" content="summary_large_image">
<script type="application/ld+json">{"@context": "https://schema.org", "@type": "Blog", "name": "The bridle journal"}</script>
</head>
<body>
<nav><ul><li><a href="/">Home</a></li><li><a href="/kites">Kites</a></li><li><a href="/journal">Journal</a></li></ul></nav>
<main>
"#;

/// One article, `{n}` its number.
const ARTICLE: &str = r#"<article itemscope itemtype="https://schema.org/BlogPosting">
<h2 itemprop="headline">Bridle {n}: a three-leg rig</h2>
<p>We rigged bridle {n} with <a href="/lines/{n}">a polyester line</a> and flew it in a <em>steady</em> wind of 12 knots; read <a href="https://elsewhere.test/wind?day={n}">the forecast</a> we followed.</p>
<p>Questions go to <a href="mailto:bridles@kites.test">our riggers</a> or rigger{n}@kites.test, and the workshop answers on 020 7031 3000 and +33 1 42 68 53 00.</p>
<img src="/images/bridle-{n}.jpg" alt="Bridle {n} at rest">
<table><caption>Bridle {n}'s legs</caption><thead><tr><th>Leg</th><th>cm</th></tr></thead><tbody><tr><th>Front</th><td>42</td></tr><tr><th>Back</th><td>57</td></tr></tbody></table>
<p>Follow the build on <a href="https://github.com/northwind">GitHub</a> and <a href="https://x.com/northwind">X</a>.</p>
</article>
"#;

/// The page's tail.
const TAIL: &str = "</main>\n<footer><p>Northwind, 2026</p></footer>\n</body>\n</html>\n";

/// The pinned page: [`ARTICLE`] repeated after [`HEAD`] until the page
/// holds at least [`SIZE`] bytes.
pub(crate) fn page() -> String {
    let mut html = String::from(HEAD);
    let mut number = 0;
    while html.len() < SIZE {
        number += 1;
        html.push_str(&ARTICLE.replace("{n}", &number.to_string()));
    }
    html.push_str(TAIL);
    html
}

/// Pre-parsed benchmark input for per-stage measurements outside the
/// timed/counted region.
pub(crate) struct StageInput {
    pub(crate) html: String,
    pub(crate) parsed: ParsedHtml,
    pub(crate) clean_matcher: Matcher,
}

/// Builds the 1 MiB page, parses it once, and pre-compiles cosmetic clean-up
/// selectors during benchmark setup.
#[expect(
    clippy::disallowed_methods,
    reason = "benchmark setup preparing a ParsedHtml fixture outside the measured region (ADR 0071)"
)]
pub(crate) fn stage_input() -> StageInput {
    let html = page();
    let work = CountedWork::default();
    let parsed = work.parse_html(Row::PageParses, &html);
    let clean_matcher = work.literal_selector(Row::PageSelectorCompilations, "nav, footer");
    StageInput {
        html,
        parsed,
        clean_matcher,
    }
}

/// Representative cosmetic clean-up pass removing navigation and footer
/// boilerplate selectors on the benchmark page using a pre-compiled matcher.
struct BenchCleanUp<'a>(&'a Matcher);

impl CleanUp for BenchCleanUp<'_> {
    fn remove(&self, document: &ParsedHtml, _url: &str) -> bool {
        let matched = document.select_matcher(self.0);
        let removed = matched.length() > 0;
        matched.remove();
        removed
    }
}

/// What the request asks: every format, Markdown's `fit` content and the
/// main content's HTML.
fn every_format() -> FormatsRequest {
    FormatsRequest {
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
            numbered_links: false,
        })),
        html: Some(HtmlFormat::Asked(Asked)),
        text: Some(Asked),
        links: Some(Asked),
        images: Some(Asked),
        media: Some(Asked),
        tables: Some(TablesFormat::Asked(Asked)),
        metadata: Some(Asked),
        contacts: Some(Asked),
        passages: None,
        ..FormatsRequest::default()
    }
}

fn markdown_only(content: MarkdownContent) -> FormatsRequest {
    FormatsRequest {
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content,
            numbered_links: false,
        })),
        ..FormatsRequest::default()
    }
}

/// Non-allocating digest over `PageFormats` so results cannot be optimized
/// away without paying `Debug` formatting allocations inside the benchmark.
fn formats_digest(read: &PageFormats) -> usize {
    let mut total = read.url.len() + read.base_url.len();
    if let Some(md) = &read.markdown {
        total += md.len();
    }
    if let Some(html) = &read.html {
        total += html.len();
    }
    if let Some(text) = &read.text {
        total += text.len();
    }
    if let Some(links) = &read.links {
        total += links.len();
    }
    if let Some(images) = &read.images {
        total += images.len();
    }
    if let Some(media) = &read.media {
        total += media.len();
    }
    if let Some(tables) = &read.tables {
        total += tables.len();
    }
    if let Some(metadata) = &read.metadata {
        total += metadata.title.as_ref().map_or(0, String::len)
            + metadata.json_ld.len()
            + metadata.microdata.len();
    }
    if let Some(contacts) = &read.contacts {
        total += contacts.emails.len() + contacts.phones.len() + contacts.social.len();
    }
    total
}

/// Reads every format of `html`; returns a non-allocating digest of the
/// result so nothing is optimized away.
pub(crate) fn read_every_format(html: &str) -> usize {
    let document = Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Dom,
    };
    let read = formats(&document, &every_format(), &Context::default());
    formats_digest(&read)
}

/// Reads only full-body Markdown of `html`, isolating the Markdown
/// conversion path from other formats and readability.
pub(crate) fn read_markdown_full(html: &str) -> usize {
    let document = Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Dom,
    };
    let read = formats(
        &document,
        &markdown_only(MarkdownContent::Full),
        &Context::default(),
    );
    formats_digest(&read)
}

/// Stage 1 (`parse`): parses the 1 MiB HTML page into a `ParsedHtml` tree.
#[expect(
    clippy::disallowed_methods,
    reason = "measuring the HTML parse stage in isolation (ADR 0071)"
)]
pub(crate) fn stage_parse(html: &str) -> usize {
    let parsed = CountedWork::default().parse_html(Row::PageParses, html);
    usize::from(parsed.body().is_some())
}

/// Stage 2 (`clean`): applies cosmetic removal to a pre-parsed DOM tree.
pub(crate) fn stage_clean(input: &StageInput) -> usize {
    usize::from(BenchCleanUp(&input.clean_matcher).remove(&input.parsed, URL))
}

/// Stage 3 (`extract`): runs the built-in main-content extractor on a
/// pre-parsed DOM tree.
pub(crate) fn stage_extract(input: StageInput) -> usize {
    Chosen::default()
        .extractor()
        .main_content(input.parsed, URL)
        .map_or(0, |found| found.text().len())
}

/// Stage 4 (`format`): converts a pre-parsed DOM tree into Markdown without
/// re-parsing HTML or running main-content extraction.
pub(crate) fn stage_format(input: &StageInput) -> usize {
    let document = Document {
        html: &input.html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Dom,
    };
    let measured = measured_formats_of(
        &document,
        &input.parsed,
        &markdown_only(MarkdownContent::Full),
        &Context::default(),
    );
    formats_digest(&measured.formats)
}
