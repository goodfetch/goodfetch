//! The extraction corpus (#4168) on `corpus.localhost`: five page families
//! generated from the seed, each a template whose main content a selector
//! as plain as `main`'s text gets wrong in its own way, beside the article
//! site's single template, which such a selector reads perfectly. Every word
//! of every page comes from this file's word lists and the seed, so no page
//! holds a third party's text, and each page's right answer
//! ([`answers`]) comes from the same values the page is written from, never
//! from what any extractor read.
//!
//! The families, at `/corpus/<template>/<n>` (`n` from 1 to [`MAX_PAGES`]):
//!
//! - `editorial`: a multi-column article whose `<main>` also holds promos
//!   between its paragraphs, a byline and a related-stories rail;
//! - `product`: a product page whose `<main>` holds its description and spec
//!   table beside a variant picker, customer reviews and cross-sells;
//! - `docs`: a documentation page whose `<main>` holds a table of contents,
//!   prose, nested lists, code blocks and a table, and a feedback widget;
//! - `forum`: a thread of nested replies, each post with an author card and
//!   a long signature, and pagination, all inside `<main>`;
//! - `adversarial`: boilerplate-heavy, malformed markup with no `<main>` or
//!   `<article>` at all, one page in four a stub of a single short paragraph.
//!
//! `/corpus/index/<pages>` links the first `pages` pages of each family and
//! `/corpus/private`, which the host's `/robots.txt` disallows.

use std::fmt::Write as _;

use super::super::{Page, document};
use crate::generator;
use crate::interface::{CorpusAnswer, CorpusAnswers, CorpusBlock, CorpusBlockKind};

/// The corpus's host.
pub(super) const HOST: &str = "corpus.localhost";

/// The generator place of the corpus's values.
const PLACE: u64 = 47;

/// The most pages of each family, and of each family's answers.
pub(super) const MAX_PAGES: u64 = 1000;

/// The corpus's robots.txt: everything allowed but the private page the
/// index links.
const ROBOTS: &str = "User-agent: *\nDisallow: /corpus/private\n";

/// The families, in the order answers list them.
pub(super) const TEMPLATES: [Template; 5] = [
    Template::Editorial,
    Template::Product,
    Template::Docs,
    Template::Forum,
    Template::Adversarial,
];

/// One page family of the corpus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Template {
    Editorial,
    Product,
    Docs,
    Forum,
    Adversarial,
}

impl Template {
    /// Its name, as its paths and answers write it.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Editorial => "editorial",
            Self::Product => "product",
            Self::Docs => "docs",
            Self::Forum => "forum",
            Self::Adversarial => "adversarial",
        }
    }

    fn named(name: &str) -> Option<Self> {
        TEMPLATES
            .into_iter()
            .find(|template| template.name() == name)
    }

    /// Its own generator place, below [`PLACE`].
    const fn place(self) -> u64 {
        match self {
            Self::Editorial => 1,
            Self::Product => 2,
            Self::Docs => 3,
            Self::Forum => 4,
            Self::Adversarial => 5,
        }
    }
}

/// The words of main content: no boilerplate holds any of them.
const ADJECTIVES: [&str; 16] = [
    "coastal", "granite", "patient", "amber", "northern", "quiet", "layered", "brittle",
    "seasonal", "hollow", "copper", "humid", "steady", "woven", "distant", "tidal",
];
const NOUNS: [&str; 16] = [
    "orchard",
    "harbour",
    "glacier",
    "lantern",
    "meadow",
    "quarry",
    "aqueduct",
    "festival",
    "workshop",
    "estuary",
    "vineyard",
    "observatory",
    "terrace",
    "foundry",
    "canal",
    "archive",
];
const VERBS: [&str; 16] = [
    "shelters", "outlasts", "reshapes", "measures", "follows", "restores", "connects", "survives",
    "frames", "feeds", "records", "crosses", "warms", "anchors", "divides", "mirrors",
];
const ENDINGS: [&str; 16] = [
    "after the spring thaw",
    "through every winter",
    "along the old towpath",
    "beneath the eastern ridge",
    "within a single generation",
    "despite the shifting tides",
    "beside the market square",
    "across three valleys",
    "under a pale morning sky",
    "since the first survey",
    "near the river mouth",
    "between two harvests",
    "around the lower basin",
    "beyond the stone bridge",
    "during the long dry season",
    "over many patient decades",
];

/// The words of boilerplate: no main content holds any of them.
const CHROME: [&str; 24] = [
    "Subscribe to our newsletter for weekly updates",
    "Sign in or create an account to continue",
    "Accept all cookies to personalise your experience",
    "Share this on social media with your friends",
    "Sponsored content from our trusted partners",
    "Download our mobile app for exclusive deals",
    "Free shipping on orders above fifty dollars",
    "Customers who viewed this item also viewed",
    "Was this page helpful to you today",
    "Report abuse or flag inappropriate content",
    "Terms of service and privacy policy apply",
    "Follow us for more trending stories",
    "Limited time offer ends at midnight tonight",
    "Join thousands of members in our community",
    "Advertisement continues below this banner",
    "Click here to read most popular articles",
    "Rated five stars by verified buyers everywhere",
    "Posted from my phone so please excuse typos",
    "Edit this page on our documentation repository",
    "Back to top of page navigation menu",
    "Copyright all rights reserved worldwide",
    "Contact support for billing and account help",
    "Previous page next page jump to last page",
    "Recommended for you based on browsing history",
];

/// What a page's markup holds and its right answer reads.
struct Built {
    title: String,
    body: String,
    blocks: Vec<CorpusBlock>,
    boilerplate: Vec<String>,
}

/// The page's builder: its blocks in reading order and its boilerplate,
/// written into its markup as they are recorded.
struct Builder {
    seed: u64,
    template: Template,
    page: u64,
    body: String,
    blocks: Vec<CorpusBlock>,
    boilerplate: Vec<String>,
}

impl Builder {
    fn new(seed: u64, template: Template, page: u64) -> Self {
        Self {
            seed,
            template,
            page,
            body: String::with_capacity(16 * 1024),
            blocks: Vec::new(),
            boilerplate: Vec::new(),
        }
    }

    /// The value below `bound` at `place`, under this page's own place.
    fn below(&self, place: &[u64], bound: u64) -> u64 {
        let mut at = vec![PLACE, self.template.place(), self.page];
        at.extend_from_slice(place);
        generator::below(self.seed, &at, bound)
    }

    fn pick<'a>(&self, list: &[&'a str], place: &[u64]) -> &'a str {
        let index = usize::try_from(self.below(place, list.len() as u64))
            .expect("invariant: an index below a list's length fits a usize");
        list[index]
    }

    /// A sentence of main content drawn at `place`.
    fn sentence(&self, place: &[u64]) -> String {
        let at = |part: u64| {
            let mut position = place.to_vec();
            position.push(part);
            position
        };
        format!(
            "The {} {} {} the {} {} {}.",
            self.pick(&ADJECTIVES, &at(0)),
            self.pick(&NOUNS, &at(1)),
            self.pick(&VERBS, &at(2)),
            self.pick(&ADJECTIVES, &at(3)),
            self.pick(&NOUNS, &at(4)),
            self.pick(&ENDINGS, &at(5)),
        )
    }

    /// A paragraph of `count` sentences drawn at `place`.
    fn prose(&self, place: &[u64], count: u64) -> String {
        (0..count)
            .map(|sentence| {
                let mut position = place.to_vec();
                position.push(sentence);
                self.sentence(&position)
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A headline drawn at `place`: four title-cased content words.
    fn headline(&self, place: &[u64]) -> String {
        let at = |part: u64| {
            let mut position = place.to_vec();
            position.push(part);
            position
        };
        let words = [
            self.pick(&ADJECTIVES, &at(0)),
            self.pick(&NOUNS, &at(1)),
            self.pick(&VERBS, &at(2)),
            self.pick(&NOUNS, &at(3)),
        ];
        words.map(title_case).join(" ")
    }

    fn raw(&mut self, markup: std::fmt::Arguments<'_>) {
        self.body
            .write_fmt(markup)
            .expect("invariant: writing to a String succeeds");
        self.body.push('\n');
    }

    /// Main content of `kind` with `text`, written in `open` and `close`.
    fn main(&mut self, kind: CorpusBlockKind, open: &str, text: &str, close: &str) {
        self.raw(format_args!("{open}{text}{close}"));
        self.blocks.push(CorpusBlock {
            kind,
            text: text.to_owned(),
        });
    }

    /// Boilerplate drawn at `place`, written in `open` and `close`.
    fn chrome(&mut self, open: &str, place: &[u64], close: &str) {
        let text = self.pick(&CHROME, place).to_owned();
        self.raw(format_args!("{open}{text}{close}"));
        self.boilerplate.push(text);
    }

    /// Boilerplate with fixed `text`, written in `open` and `close`.
    fn boilerplate(&mut self, open: &str, text: &str, close: &str) {
        self.raw(format_args!("{open}{text}{close}"));
        self.boilerplate.push(text.to_owned());
    }

    fn finish(self, title: String) -> Built {
        Built {
            title,
            body: self.body,
            blocks: self.blocks,
            boilerplate: self.boilerplate,
        }
    }
}

fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The site name every page's `<title>` ends with, after its headline.
const SITE: &str = "Fieldnotes Gazette";

pub(super) fn respond(seed: u64, path: &str) -> Page {
    if path == "/robots.txt" {
        return Page::text("text/plain; charset=utf-8", ROBOTS.to_owned());
    }
    if path == "/corpus/private" {
        return Page::ok(document("Private", "<main>\n<h1>Private</h1>\n</main>\n"));
    }
    let Some(rest) = path.strip_prefix("/corpus/") else {
        return Page::not_found();
    };
    let Some((first, second)) = rest.split_once('/') else {
        return Page::not_found();
    };
    if first == "index" {
        return match pages_of(second) {
            Some(pages) => Page::ok(index(pages)),
            None => Page::not_found(),
        };
    }
    match (Template::named(first), pages_of(second)) {
        (Some(template), Some(page)) => Page::ok(page_html(seed, template, page)),
        _ => Page::not_found(),
    }
}

/// A page number or a count written in a path: from 1 to [`MAX_PAGES`],
/// with no leading zero.
fn pages_of(text: &str) -> Option<u64> {
    let number: u64 = text.parse().ok()?;
    (number.to_string() == text && (1..=MAX_PAGES).contains(&number)).then_some(number)
}

/// The index of the first `pages` pages of each family.
fn index(pages: u64) -> String {
    let mut body = String::from("<main>\n<h1>Corpus index</h1>\n<ul>\n");
    for template in TEMPLATES {
        for page in 1..=pages {
            let name = template.name();
            writeln!(
                body,
                "<li><a href=\"/corpus/{name}/{page}\">{name} {page}</a></li>"
            )
            .expect("invariant: writing to a String succeeds");
        }
    }
    body.push_str("<li><a href=\"/corpus/private\">Private</a></li>\n</ul>\n</main>\n");
    document("Corpus index", &body)
}

/// The markup of page `page` of `template`.
pub(super) fn page_html(seed: u64, template: Template, page: u64) -> String {
    let built = build(seed, template, page);
    let title = format!("{} - {SITE}", built.title);
    match template {
        // Malformed on purpose: no closing tags for its soup of divs.
        Template::Adversarial => format!(
            "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{title}</title>\n<body>\n{}",
            built.body
        ),
        _ => document(&title, &built.body),
    }
}

fn build(seed: u64, template: Template, page: u64) -> Built {
    let builder = Builder::new(seed, template, page);
    match template {
        Template::Editorial => editorial(builder),
        Template::Product => product(builder),
        Template::Docs => docs(builder),
        Template::Forum => forum(builder),
        Template::Adversarial => adversarial(builder),
    }
}

fn editorial(mut b: Builder) -> Built {
    let title = b.headline(&[0]);
    b.raw(format_args!("<header class=\"masthead\">"));
    b.chrome("<p class=\"tagline\">", &[1], "</p>");
    b.chrome("<nav><a href=\"/\">", &[2], "</a></nav>");
    b.raw(format_args!(
        "</header>\n<main>\n<div class=\"columns\">\n<article class=\"story\">"
    ));
    b.main(CorpusBlockKind::Heading, "<h1>", &title, "</h1>");
    b.chrome("<p class=\"byline\">", &[3], "</p>");
    let sections = 2 + b.below(&[4], 3);
    for section in 0..sections {
        if section > 0 {
            let heading = b.headline(&[5, section]);
            b.main(CorpusBlockKind::Heading, "<h2>", &heading, "</h2>");
        }
        let paragraphs = 2 + b.below(&[6, section], 3);
        for paragraph in 0..paragraphs {
            let text = b.prose(
                &[7, section, paragraph],
                3 + b.below(&[8, section, paragraph], 3),
            );
            b.main(CorpusBlockKind::Paragraph, "<p>", &text, "</p>");
            if paragraph == 0 {
                b.raw(format_args!("<aside class=\"promo\">"));
                b.chrome("<p>", &[9, section, 0], "</p>");
                b.chrome("<p>", &[9, section, 1], "</p>");
                b.raw(format_args!("</aside>"));
            }
        }
    }
    let quote = b.prose(&[10], 1);
    b.main(
        CorpusBlockKind::Quote,
        "<blockquote>",
        &quote,
        "</blockquote>",
    );
    b.raw(format_args!(
        "</article>\n<div class=\"rail\">\n<h3>Related stories</h3>\n<ul>"
    ));
    for related in 0..6 {
        b.chrome("<li><a href=\"/\">", &[11, related], "</a></li>");
    }
    b.raw(format_args!("</ul>\n</div>\n</div>\n</main>\n<footer>"));
    b.chrome("<p>", &[12], "</p>");
    b.raw(format_args!("</footer>"));
    b.finish(title)
}

fn product(mut b: Builder) -> Built {
    let title = b.headline(&[0]);
    b.raw(format_args!("<header>"));
    b.chrome("<div class=\"promo-bar\">", &[1], "</div>");
    b.raw(format_args!("</header>\n<main>\n<div class=\"product\">"));
    b.main(
        CorpusBlockKind::Heading,
        "<h1 class=\"product-name\">",
        &title,
        "</h1>",
    );
    b.raw(format_args!(
        "<form class=\"variants\"><label>Select a variant</label><select>"
    ));
    for variant in 0..4 {
        b.chrome("<option>", &[2, variant], "</option>");
    }
    b.raw(format_args!(
        "</select></form>\n<div class=\"description\">"
    ));
    for paragraph in 0..2 + b.below(&[3], 2) {
        let text = b.prose(&[4, paragraph], 2 + b.below(&[5, paragraph], 3));
        b.main(CorpusBlockKind::Paragraph, "<p>", &text, "</p>");
    }
    b.raw(format_args!("</div>\n<table class=\"specs\">"));
    for row in 0..3 + b.below(&[6], 4) {
        let key = title_case(b.pick(&NOUNS, &[7, row]));
        let value = format!(
            "{} {}",
            b.pick(&ADJECTIVES, &[8, row]),
            b.pick(&NOUNS, &[9, row])
        );
        b.raw(format_args!("<tr>"));
        b.main(CorpusBlockKind::TableCell, "<th>", &key, "</th>");
        b.main(CorpusBlockKind::TableCell, "<td>", &value, "</td>");
        b.raw(format_args!("</tr>"));
    }
    b.raw(format_args!(
        "</table>\n</div>\n<section class=\"reviews\">\n<h2>Customer reviews</h2>"
    ));
    for review in 0..4 + b.below(&[10], 4) {
        b.raw(format_args!("<div class=\"review\">"));
        b.chrome("<p class=\"stars\">", &[11, review, 0], "</p>");
        b.chrome("<p>", &[11, review, 1], "</p>");
        b.chrome("<p>", &[11, review, 2], "</p>");
        b.raw(format_args!("</div>"));
    }
    b.raw(format_args!("</section>\n<section class=\"cross-sell\">"));
    for item in 0..4 {
        b.chrome("<a href=\"/\">", &[12, item], "</a>");
    }
    b.raw(format_args!("</section>\n</main>\n<footer>"));
    b.chrome("<p>", &[13], "</p>");
    b.raw(format_args!("</footer>"));
    b.finish(title)
}

fn docs(mut b: Builder) -> Built {
    let title = b.headline(&[0]);
    let sections = 3 + b.below(&[1], 3);
    let headings: Vec<String> = (0..sections).map(|s| b.headline(&[2, s])).collect();
    b.raw(format_args!("<div class=\"sidebar\"><ul>"));
    for item in 0..5 {
        b.chrome("<li><a href=\"/\">", &[3, item], "</a></li>");
    }
    b.raw(format_args!(
        "</ul></div>\n<main>\n<nav class=\"toc\"><p>On this page</p><ol>"
    ));
    // The table of contents repeats every section heading: a reader of
    // the page reads them once, in the article.
    for heading in &headings {
        b.boilerplate("<li><a href=\"#\">", heading, "</a></li>");
    }
    b.raw(format_args!("</ol></nav>\n<article class=\"doc\">"));
    b.main(CorpusBlockKind::Heading, "<h1>", &title, "</h1>");
    for (section, heading) in (0_u64..).zip(&headings) {
        b.main(CorpusBlockKind::Heading, "<h2>", heading, "</h2>");
        let text = b.prose(&[4, section], 2 + b.below(&[5, section], 3));
        b.main(CorpusBlockKind::Paragraph, "<p>", &text, "</p>");
        match section % 3 {
            0 => {
                let lines: Vec<String> = (0..3 + b.below(&[6, section], 3))
                    .map(|line| {
                        format!(
                            "let {} = {}({});",
                            b.pick(&NOUNS, &[7, section, line]),
                            b.pick(&VERBS, &[8, section, line]),
                            b.pick(&ADJECTIVES, &[9, section, line])
                        )
                    })
                    .collect();
                b.main(
                    CorpusBlockKind::Code,
                    "<pre><code>",
                    &lines.join("\n"),
                    "</code></pre>",
                );
            }
            1 => {
                b.raw(format_args!("<ul>"));
                for item in 0..3 {
                    let text = b.sentence(&[10, section, item]);
                    b.raw(format_args!("<li>"));
                    b.main(CorpusBlockKind::ListItem, "", &text, "");
                    if item == 1 {
                        b.raw(format_args!("<ul>"));
                        let nested = b.sentence(&[11, section]);
                        b.main(CorpusBlockKind::ListItem, "<li>", &nested, "</li>");
                        b.raw(format_args!("</ul>"));
                    }
                    b.raw(format_args!("</li>"));
                }
                b.raw(format_args!("</ul>"));
            }
            _ => {
                b.raw(format_args!("<table>"));
                for row in 0..3 {
                    let key = title_case(b.pick(&NOUNS, &[12, section, row]));
                    let value = b.pick(&ENDINGS, &[13, section, row]).to_owned();
                    b.raw(format_args!("<tr>"));
                    b.main(CorpusBlockKind::TableCell, "<td>", &key, "</td>");
                    b.main(CorpusBlockKind::TableCell, "<td>", &value, "</td>");
                    b.raw(format_args!("</tr>"));
                }
                b.raw(format_args!("</table>"));
            }
        }
    }
    b.raw(format_args!("</article>\n<div class=\"feedback\">"));
    b.chrome("<p>", &[14, 0], "</p>");
    b.chrome("<p>", &[14, 1], "</p>");
    b.chrome("<p>", &[14, 2], "</p>");
    b.raw(format_args!("</div>\n</main>\n<footer>"));
    b.chrome("<p>", &[15], "</p>");
    b.raw(format_args!("</footer>"));
    b.finish(title)
}

/// The deepest a forum reply nests.
const FORUM_DEPTH: u64 = 4;

fn forum(mut b: Builder) -> Built {
    let title = b.headline(&[0]);
    b.raw(format_args!("<header>"));
    b.chrome("<p>", &[1], "</p>");
    b.raw(format_args!("</header>\n<main>\n<div class=\"thread\">"));
    b.main(
        CorpusBlockKind::Heading,
        "<h1 class=\"thread-title\">",
        &title,
        "</h1>",
    );
    let posts = 3 + b.below(&[2], 4);
    for post in 0..posts {
        let depth = b.below(&[3, post], FORUM_DEPTH);
        for _ in 0..depth {
            b.raw(format_args!("<div class=\"replies\">"));
        }
        b.raw(format_args!(
            "<div class=\"post\">\n<div class=\"author-card\">"
        ));
        b.chrome("<span>", &[4, post, 0], "</span>");
        b.chrome("<span>", &[4, post, 1], "</span>");
        b.raw(format_args!("</div>\n<div class=\"post-body\">"));
        if post > 0 && b.below(&[5, post], 2) == 0 {
            let quoted = b.sentence(&[6, post]);
            b.main(
                CorpusBlockKind::Quote,
                "<blockquote>",
                &quoted,
                "</blockquote>",
            );
        }
        let text = b.prose(&[7, post], 1 + b.below(&[8, post], 3));
        b.main(CorpusBlockKind::Paragraph, "<p>", &text, "</p>");
        b.raw(format_args!("</div>\n<div class=\"signature\">"));
        b.chrome("<p>", &[9, post, 0], "</p>");
        b.chrome("<p>", &[9, post, 1], "</p>");
        b.chrome("<p>", &[9, post, 2], "</p>");
        b.raw(format_args!("</div>\n</div>"));
        for _ in 0..depth {
            b.raw(format_args!("</div>"));
        }
    }
    b.raw(format_args!("</div>\n<nav class=\"pagination\">"));
    b.chrome("<a href=\"/\">", &[10, 0], "</a>");
    b.chrome("<a href=\"/\">", &[10, 1], "</a>");
    b.raw(format_args!("</nav>\n</main>\n<footer>"));
    b.chrome("<p>", &[11], "</p>");
    b.raw(format_args!("</footer>"));
    b.finish(title)
}

fn adversarial(mut b: Builder) -> Built {
    let title = b.headline(&[0]);
    let stub = b.page.is_multiple_of(4);
    b.raw(format_args!("<div id=\"cookie-wall\"><div class=\"x\">"));
    b.chrome("<p>", &[1, 0], "</p>");
    b.chrome("<p>", &[1, 1], "</p>");
    b.raw(format_args!("<div class=\"top\"><div class=\"menu\">"));
    for item in 0..8 {
        b.chrome("<div class=\"i\"><a href=\"/\">", &[2, item], "</a>");
    }
    b.raw(format_args!("<div class=\"c\"><div class=\"h\">"));
    b.main(CorpusBlockKind::Heading, "<b class=\"t\">", &title, "</b>");
    let paragraphs = if stub { 1 } else { 2 + b.below(&[3], 3) };
    for paragraph in 0..paragraphs {
        let sentences = if stub {
            1
        } else {
            2 + b.below(&[4, paragraph], 3)
        };
        let text = b.prose(&[5, paragraph], sentences);
        // Unclosed `<p>`s and `<div>`s, as a careless template writes them.
        b.main(
            CorpusBlockKind::Paragraph,
            "<div class=\"p\"><p>",
            &text,
            "",
        );
        b.chrome("<div class=\"ad\"><span>", &[6, paragraph], "</span>");
    }
    for widget in 0..10 {
        b.chrome("<div class=\"w\"><p>", &[7, widget], "");
    }
    b.finish(title)
}

/// The right answers of the first `pages` pages of each family, as `pages`
/// is written in a path; none for a count that is no page number.
pub(super) fn answers(seed: u64, pages: &str) -> Option<CorpusAnswers> {
    let pages = pages_of(pages)?;
    Some(CorpusAnswers {
        pages: TEMPLATES
            .into_iter()
            .flat_map(|template| (1..=pages).map(move |page| answer(seed, template, page)))
            .collect(),
    })
}

fn answer(seed: u64, template: Template, page: u64) -> CorpusAnswer {
    let built = build(seed, template, page);
    CorpusAnswer {
        path: format!("/corpus/{}/{page}", template.name()),
        template: template.name().to_owned(),
        title: built.title,
        blocks: built.blocks,
        boilerplate: built.boilerplate,
    }
}

#[cfg(test)]
mod tests;
