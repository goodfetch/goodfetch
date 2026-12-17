//! Document decoding, one-parse HTML analysis bridge, and served-page
//! outcome types (ADRs 0005, 0006, 0035, 0093, 0119, 0120, 0123, 0138, 0139
//! and 0147; issues 2187, 2188 and 2189).

use std::sync::Arc;

use bytestring::ByteString;
use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_encoding::Kind;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::{CallError, ParsedUrl};
use goodfetch_extractor::BuiltIn;
use goodfetch_extractor::fields::Found;
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::page_value::{
    BrowserPages, KeptFrom, KeptTree, RemovedFields, RemovedFieldsSlot, ServedDocument,
    ServedDocumentSlice, ServedFormatsAhead,
};
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::page::PageResponse;
use url::Url;

use super::provenance::{chosen_extractor, page_response};
use crate::chain::{HopRead, Reading, Redirected, Stop};
use crate::charset::{Read, Text};
use crate::choice::{ENCODING_CALL, TierChoice, undeclared};
use crate::content_types::{is_document, typed};
use crate::untouched::{self, Passed, UntouchedReaders};
use crate::use_signals::UseSignals;

/// What a served page holds of its crawl request's own document, read as
/// one value ([`super::FetchTiers::facts`] while it is open, and
/// [`super::FetchTiers::close`] as it closes): a run classifies its page and
/// records its tier from it, so no read can come after the page closed
/// and silently find nothing.
#[derive(Clone, Debug)]
pub struct PageFacts {
    /// The response of its crawl request's own document, whose body
    /// `response.body` reads under its `request_id`.
    pub response: Option<PageResponse>,
    /// The type of its response when that is no HTML document, the page
    /// then holding none (ADR 0119).
    pub not_document: Option<String>,
    /// The encoding its document was read in and where it came from, as
    /// Provenance records them (ADR 0119).
    pub encoding: Option<EncodingProvenance>,
    /// The invalid-certificate exception its document's host was reached
    /// through, as Provenance marks it (ADR 0042, pitfall H03); `None`
    /// when its certificate verified.
    pub certificate_exception: Option<CertificateExceptionMark>,
    /// The Response recording or Response cache that answered in place of
    /// the network, as Provenance marks it (ADRs 0046 and 0105, issue 802).
    pub origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// Whether an HTTP or HTTPS forward proxy forwarded its crawl request's
    /// own document itself (ADR 0053).
    pub forwarded: bool,
    /// The AI-use signals its response carried.
    pub use_signals: UseSignals,
    /// The call that escalated it to the browser, the first its tier could
    /// not serve exactly under `auto`, as of the read: a document only a
    /// guess could read is escalated as it is served (ADR 0119), and a
    /// handler's call while it runs.
    pub escalated: Option<&'static str>,
    /// The `page.formats` fields ADR 0047's extraction-side removal took
    /// elements out of across this served page's reads (issue 1637).
    pub removed_fields: RemovedFields,
    /// The Page signature computed during the single untouched Page analysis,
    /// when requested by `frontier.learning` or a Continuous crawl (ADR 0138,
    /// ADR 0139, ADR 0140).
    pub signature: Option<[u8; 32]>,
    /// RSS and Atom feed URLs discovered via `<link rel="alternate">` during
    /// the untouched Page analysis (`crawl.syndication.discover`, ADR 0139).
    pub discovered_feeds: Vec<Url>,
}

/// Deconstructed parts of an [`Opened`] document consumed by `served`.
pub(super) struct OpenedParts {
    pub(super) document: Arc<ServedDocument>,
    pub(super) not_document: Option<String>,
    pub(super) encoding: &'static Encoding,
    pub(super) read: Option<Read>,
    pub(super) links: crate::headers::Headers,
    pub(super) use_signals: UseSignals,
    pub(super) untouched: Arc<untouched::Read>,
    pub(super) classified: Classified,
    /// Pre-built [`PageResponse`] from read-ahead block classification,
    /// reused by `Served::open_served_page` to avoid rebuilding its header map.
    pub(super) response: Option<PageResponse>,
}

/// A document a fetch answered, read as a served page holds it: its text,
/// its encoding, its `Link` header fields, its AI-use signals and what the
/// readers of its untouched page read of it.
pub(in crate::tiers) struct Opened {
    document: Arc<ServedDocument>,
    /// The response's type when it is no HTML or XHTML document, its page
    /// then holding none (ADR 0119).
    not_document: Option<String>,
    encoding: &'static Encoding,
    /// The encoding ADR 0119's order found, and where; `None` when only a
    /// guess could read the document, its text then read as UTF-8 and
    /// never served.
    read: Option<Read>,
    links: crate::headers::Headers,
    use_signals: UseSignals,
    /// What the readers of the untouched page read of a crawl request's
    /// own document; nothing of a handler's own navigation's.
    untouched: Arc<untouched::Read>,
    /// The Block cause its hand-off to the CPU pool classified.
    classified: Classified,
    /// The [`PageResponse`] constructed for read-ahead block classification,
    /// if read-ahead classification ran, carried forward to avoid rebuilding
    /// its header map in `Served::open_served_page`.
    response: Option<PageResponse>,
}

/// What a served document's hand-off to the CPU pool read of its Block
/// cause (issue 2189).
#[derive(Clone, Debug)]
pub(super) enum Classified {
    /// The hand-off did not classify it: Block classification reads it in a
    /// hand-off of its own when asked.
    NotRead,
    /// The hand-off classified it: its Block cause, none for a document no
    /// rule classifies.
    Read(Option<Block>),
}

/// What a crawl request's own document's one hand-off to the CPU pool
/// reads beside its untouched readers (issue 2189): its formats, ahead of
/// the code-free crawl's `page.formats`, and its Block cause. Neither
/// takes a hand-off of its own when the document has one.
#[derive(Clone, Default)]
pub(super) struct ReadAhead {
    /// The reader of the formats a code-free crawl reads of each page.
    formats: Option<Arc<dyn ServedFormatsAhead>>,
    /// The Block classification of the engine's pages, under
    /// `fetch.block_classification`.
    blocks: Option<Arc<dyn BrowserPages>>,
}

impl ReadAhead {
    pub(super) fn new(
        formats: Option<Arc<dyn ServedFormatsAhead>>,
        blocks: Option<Arc<dyn BrowserPages>>,
    ) -> Self {
        Self { formats, blocks }
    }
}

/// A document a fetch answered, decoded, and read by the readers of its
/// untouched page in one streaming pass when they can, on the page's own
/// task (issue 2189): what its hand-off to the CPU pool, when it takes
/// one, reads on.
pub(super) struct Decoding {
    /// The response's type when it is no HTML or XHTML document.
    not_document: Option<String>,
    encoding: &'static Encoding,
    read: Option<Read>,
    /// Its text: empty for a response holding no document; a UTF-8 body
    /// read in place, the bytes the fetch kept (issue 2187).
    html: ByteString,
    /// What the readers of its untouched page read of it in one streaming
    /// pass; none when they read its tree.
    streamed: Option<untouched::StreamRead>,
}

/// A document a fetch answered, decoded and parsed once, before the
/// readers of its untouched page read its tree (ADR 0138).
struct Decoded {
    /// The response's type when it is no HTML or XHTML document.
    not_document: Option<String>,
    encoding: &'static Encoding,
    read: Option<Read>,
    /// Its text: empty for a response holding no document; a UTF-8 body
    /// read in place, the bytes the fetch kept (issue 2187).
    html: ByteString,
    /// What the readers of its untouched page read it on.
    untouched: Untouched,
}

/// What the readers of a document's untouched page read it on.
enum Untouched {
    /// The tree of its text, the one parse of the document.
    Tree(goodfetch_counted_work::ParsedHtml),
    /// What they read of it in one streaming pass, with no tree.
    Streamed(untouched::StreamRead),
    /// Non-HTML response holding no HTML document (zero HTML parses, ADR 0119).
    NotDocument,
}

impl Decoding {
    /// The document `fetched` answered for `run`, decoded in the encoding
    /// ADR 0119's order finds, `forced` being `fetch.encoding`'s: a
    /// response with no `Content-Type` is typed as Chromium's MIME sniffer
    /// types it, and one of a type that is no HTML or XHTML holds no
    /// document. `readers` read it in one streaming pass when they can:
    /// `passed`, the pass the fetch read its text in as it arrived, when
    /// that text is the one read here and `readers` read it (issue 2188),
    /// else a pass over the whole text.
    pub(super) fn of(
        run: &RunIdentity,
        fetched: &crate::driver::Fetched,
        (forced, readers, passed): (Option<&'static Encoding>, &UntouchedReaders, Option<Passed>),
    ) -> Self {
        let url = fetched.url.as_str();
        let header = fetched.headers.get("content-type");
        let (essence, charset) = typed(header, &fetched.body, fetched.url.path());
        let not_document = (!is_document(&essence)).then_some(essence.clone());
        // The fetch read the text of a document its `Content-Type` typed as
        // its bytes arrived, under the same `fetch.encoding` unless a
        // coalesced fetch read it for another request.
        let text = not_document.is_none().then(|| match &fetched.text {
            Some(streamed) if streamed.read_under(forced) => streamed.text(&fetched.body),
            _ => (
                Text::of(
                    &fetched.body,
                    Kind::of(&essence),
                    charset.as_deref(),
                    forced,
                ),
                false,
            ),
        });
        // The pass read the text as it was handed out: it reads this text
        // only when this is the text handed out.
        let passed = passed
            .filter(|_| text.as_ref().is_some_and(|(_, as_handed)| *as_handed))
            .and_then(|passed| passed.by(readers));
        let (html, read) = text.map_or_else(Default::default, |(text, _)| (text.html, text.read));
        let encoding = read.map_or(encoding_rs::UTF_8, |read| {
            tracing::debug!(run_id = %run.id(), url, encoding = read.encoding.name(), source = read.source.as_str(), "a document's encoding was found");
            read.encoding
        });
        let streamed = passed.map_or_else(|| readers.stream(&html), Passed::read);
        Self {
            not_document,
            encoding,
            read,
            html,
            streamed,
        }
    }

    /// Whether reading it further needs the CPU pool, its one hand-off
    /// (issue 2189): its readers need its tree, or `ahead` reads its
    /// formats, which a document only a guess could read never has.
    pub(super) fn on_pool(&self, ahead: &ReadAhead) -> bool {
        self.not_document.is_none()
            && (self.streamed.is_none() || (ahead.formats.is_some() && self.read.is_some()))
    }

    /// Parses (if needed) and opens a crawl request's own fetched document.
    pub(super) fn finish_for_serve(
        self,
        run: &Arc<BrowserRun>,
        fetched: &mut crate::driver::Fetched,
        extractor: Option<BuiltIn>,
        readers: &UntouchedReaders,
        ahead: Option<&ReadAhead>,
    ) -> Opened {
        self.parsed(&run.identity)
            .opened(run, fetched, (extractor, readers, true), ahead)
    }

    /// Whether reading it further in a redirect chain needs the CPU pool:
    /// its readers need its tree, `ahead` reads its formats, or its body,
    /// sniffed as `text/plain`, is checked for an untyped refresh directive.
    fn on_pool_for_chain(&self, ahead: &ReadAhead) -> bool {
        self.not_document.as_deref() == Some("text/plain") || self.on_pool(ahead)
    }

    /// It, parsed once when its streaming pass did not read it.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0138: a fetched document's one parse, for its untouched readers, when their streaming pass cannot vouch for it"
    )]
    fn parsed(self, run: &RunIdentity) -> Decoded {
        let Self {
            not_document,
            encoding,
            read,
            html,
            streamed,
        } = self;
        let untouched = if not_document.is_some() {
            Untouched::NotDocument
        } else {
            match streamed {
                Some(streamed) => Untouched::Streamed(streamed),
                None => Untouched::Tree(
                    run.metrics()
                        .counted_work()
                        .parse_html(Row::PageParses, &html),
                ),
            }
        };
        Decoded {
            not_document,
            encoding,
            read,
            html,
            untouched,
        }
    }
}

impl Decoded {
    /// The refresh directive the markup of the HTML hop `fetched` holds,
    /// read on its tree with `readers`: an untyped body that sniffs as
    /// `text/plain` is still checked for an HTML `<meta http-equiv="refresh">`
    /// stub, whereas binary MIME types such as `application/pdf` are never
    /// parsed as HTML (zero `Row::PageParses`, ADR 0119).
    fn refresh(
        &self,
        fetched: &crate::driver::Fetched,
        readers: &UntouchedReaders,
        work: &CountedWork,
    ) -> Option<crate::refresh::Refresh> {
        if self.not_document.is_some() {
            if self.not_document.as_deref() == Some("text/plain") {
                return crate::refresh::in_markup(&fetched.url, &fetched.body, work);
            }
            return None;
        }
        match &self.untouched {
            Untouched::Tree(tree) => readers.refresh(&fetched.url, tree),
            Untouched::Streamed(streamed) => streamed.refresh(&fetched.url),
            Untouched::NotDocument => None,
        }
    }

    /// The served page's read of this document, which `fetched` answered
    /// for `run`, its formats read with `extractor`, its Label's
    /// `content.extractor`: its `<base>` and AI-use signals, then, for a
    /// crawl request's `own` document, what `ahead` reads of it on the
    /// CPU pool, its formats on a copy of its tree, and what `readers`
    /// read of it, its Page signature last, which consumes the tree.
    fn opened(
        self,
        run: &Arc<BrowserRun>,
        fetched: &mut crate::driver::Fetched,
        (extractor, readers, own): (Option<BuiltIn>, &UntouchedReaders, bool),
        ahead: Option<&ReadAhead>,
    ) -> Opened {
        let Self {
            not_document,
            encoding,
            read,
            html,
            untouched,
        } = self;
        let url = ParsedUrl::from_url(fetched.url.clone());
        let base_url = resolved_base_url(&url, &untouched, readers);
        let signals = UseSignals::of(&fetched.headers);
        let work = run.identity.metrics().counted_work();
        // What the hand-off reads ahead, of a crawl request's own document.
        let ahead = ahead.filter(|_| own && not_document.is_none());
        let formats_of = |tree: Option<&goodfetch_counted_work::ParsedHtml>| {
            let reader = ahead?.formats.as_ref().filter(|_| read.is_some())?;
            Some(reader.read(
                ServedDocumentSlice {
                    html: &html,
                    url: &url,
                    base_url: &base_url,
                },
                tree,
                work,
            ))
        };
        let (use_signals, untouched, kept, formats) = match untouched {
            Untouched::Tree(tree) => {
                let use_signals = readers.use_signals(signals, (&html, &tree), &fetched.url);
                // The formats read a copy of the tree, before the Page
                // signature takes it as served.
                let formats = formats_of(Some(&tree));
                let (untouched, kept) = read_untouched_tree(
                    tree,
                    own,
                    &UntouchedTreeContext {
                        html: &html,
                        url: &url,
                        base_url: &base_url,
                        run,
                        extractor,
                        readers,
                        work,
                    },
                );
                (use_signals, untouched, kept.map(KeptFrom::Tree), formats)
            }
            Untouched::Streamed(streamed) => (
                UntouchedReaders::streamed_use_signals(signals, &fetched.url),
                if own {
                    readers.read_streamed(streamed, &url, &base_url)
                } else {
                    untouched::Read::default()
                },
                None,
                formats_of(None),
            ),
            Untouched::NotDocument => (
                UntouchedReaders::streamed_use_signals(signals, &fetched.url),
                untouched::Read::default(),
                None,
                None,
            ),
        };
        let links = fetched
            .headers
            .all("link")
            .map(|value| ("link", value))
            .collect();
        let (classified, response) = classify_ahead(ahead, fetched, &html, work);
        // A handler's reads keep the page's untouched tree, or its HTML,
        // which the first read that needs a tree parses (ADR 0138).
        let tree = (readers.keeps() && not_document.is_none()).then(|| {
            KeptTree::keep(
                &run.identity,
                kept.unwrap_or_else(|| KeptFrom::Html(html.clone())),
            )
        });
        Opened {
            document: Arc::new(ServedDocument {
                run: Arc::clone(run),
                url,
                base_url,
                html,
                extractor,
                tree,
                formats,
                removed_fields: Arc::new(RemovedFieldsSlot::new()),
            }),
            not_document,
            encoding,
            read,
            links,
            use_signals,
            untouched: Arc::new(untouched),
            classified,
            response,
        }
    }
}

struct UntouchedTreeContext<'a> {
    html: &'a str,
    url: &'a ParsedUrl,
    base_url: &'a ParsedUrl,
    run: &'a Arc<BrowserRun>,
    extractor: Option<BuiltIn>,
    readers: &'a UntouchedReaders,
    work: &'a CountedWork,
}

fn read_untouched_tree(
    tree: goodfetch_counted_work::ParsedHtml,
    own: bool,
    ctx: &UntouchedTreeContext<'_>,
) -> (untouched::Read, Option<goodfetch_counted_work::ParsedHtml>) {
    if !own {
        return (untouched::Read::default(), Some(tree));
    }
    let signed = |tree| {
        goodfetch_extractor::page_signature_of(
            tree,
            &goodfetch_extractor::Document {
                html: ctx.html,
                url: ctx.url.as_str(),
                base_url: ctx.base_url.as_str(),
                serialization: goodfetch_extractor::Serialization::Served,
            },
            chosen_extractor(&ctx.run.identity, ctx.extractor).extractor(),
            ctx.work,
        )
    };
    ctx.readers
        .read(tree, (ctx.url, ctx.base_url), (signed, ctx.work))
}

/// Resolves the document's `<base href>` against `url` without re-parsing `url`
/// when no `<base>` element is present (#5017).
fn resolved_base_url(
    url: &ParsedUrl,
    untouched: &Untouched,
    readers: &UntouchedReaders,
) -> ParsedUrl {
    let base_href = match untouched {
        Untouched::Tree(tree) => readers.base_href(tree),
        Untouched::Streamed(streamed) => streamed.base_href(),
        Untouched::NotDocument => None,
    };
    match base_href.as_deref() {
        Some(href) => ParsedUrl::from_url(goodfetch_frontier::document_base_url(
            url.as_url(),
            Some(href),
        )),
        None => url.clone(),
    }
}

/// Runs read-ahead Block classification when `ahead` provides a classifier,
/// moving `fetched.headers` into a [`PageResponse`] that `Served::open_served_page`
/// reuses instead of building a second header map.
fn classify_ahead(
    ahead: Option<&ReadAhead>,
    fetched: &mut crate::driver::Fetched,
    html: &str,
    work: &CountedWork,
) -> (Classified, Option<PageResponse>) {
    ahead
        .and_then(|ahead| ahead.blocks.as_ref())
        .map_or((Classified::NotRead, None), |pages| {
            work.count(Row::PageBlockClassifications);
            let response = page_response(
                &fetched.url,
                fetched.status,
                std::mem::take(&mut fetched.headers),
                String::new(),
            );
            let verdict = pages.classify(&response, html);
            (Classified::Read(verdict), Some(response))
        })
}

impl Opened {
    /// The document `fetched` answered a handler's own navigation of
    /// `run`, as [`Decoding::of`] reads it with the pass it holds, and
    /// [`Decoded::opened`] with `extractor` and `readers`, on the CPU pool.
    pub(in crate::tiers) fn navigated(
        run: &Arc<BrowserRun>,
        mut fetched: crate::driver::Fetched,
        extractor: Option<BuiltIn>,
        readers: &UntouchedReaders,
    ) -> Self {
        let passed = fetched.pass.take();
        let identity = &run.identity;
        Decoding::of(identity, &fetched, (None, readers, passed))
            .parsed(identity)
            .opened(run, &mut fetched, (extractor, readers, false), None)
    }

    /// Checks whether a document whose encoding could only be guessed must
    /// fail under a forced tier or escalate under `auto` (ADR 0119).
    pub(super) fn check_escalation(
        &self,
        choice: &TierChoice,
    ) -> Result<Option<&'static str>, Stop> {
        match (&self.read, &choice.forced) {
            _ if self.not_document.is_some() => Ok(None),
            (Some(_), _) => Ok(None),
            (None, Some(forced)) => Err(Stop::failed(undeclared(
                choice.tier.clone(),
                forced,
                self.document.url.as_str(),
            ))),
            (None, None) => Ok(Some(ENCODING_CALL)),
        }
    }

    /// Whether this response is an HTML/XHTML document whose encoding could
    /// only be guessed (ADR 0119).
    pub(in crate::tiers) fn is_guess_only(&self) -> bool {
        self.read.is_none() && self.not_document.is_none()
    }

    /// Returns the opened [`ServedDocument`] when this response holds an
    /// HTML/XHTML document, or `None` for non-document responses.
    pub(in crate::tiers) fn document_if_html(&self) -> Option<Arc<ServedDocument>> {
        self.not_document
            .is_none()
            .then(|| Arc::clone(&self.document))
    }

    /// The WHATWG encoding name found for this document, if any.
    pub(in crate::tiers) fn encoding_name(&self) -> Option<String> {
        self.read.map(|read| read.encoding.name().to_owned())
    }

    /// Consumes this [`Opened`] into its constituent parts for storage in
    /// `served`.
    pub(super) fn into_parts(self) -> OpenedParts {
        OpenedParts {
            document: self.document,
            not_document: self.not_document,
            encoding: self.encoding,
            read: self.read,
            links: self.links,
            use_signals: self.use_signals,
            untouched: self.untouched,
            classified: self.classified,
            response: self.response,
        }
    }
}

/// How a crawl request's chain reads each HTML hop's document: decoded and
/// streamed on the page's own task, then its refresh directive on its one
/// tree, and the document the chain ends on whole, on the same tree, with
/// what `ahead` reads of it, in one hand-off to the CPU pool when it needs
/// one (ADR 0138; issue 2189).
pub(super) struct OpenedReading {
    run: Arc<BrowserRun>,
    forced: Option<&'static Encoding>,
    extractor: Option<BuiltIn>,
    readers: Arc<UntouchedReaders>,
    ahead: ReadAhead,
}

impl OpenedReading {
    pub(super) fn new(
        run: Arc<BrowserRun>,
        forced: Option<&'static Encoding>,
        extractor: Option<BuiltIn>,
        readers: Arc<UntouchedReaders>,
        ahead: ReadAhead,
    ) -> Self {
        Self {
            run,
            forced,
            extractor,
            readers,
            ahead,
        }
    }

    /// Whether reading `decoding`, the document `fetched` answered, needs
    /// the CPU pool: its readers need its tree, `ahead` reads its formats,
    /// or its body, typed as no document, is parsed for a refresh
    /// directive.
    fn pooled(&self, decoding: &Decoding) -> bool {
        decoding.on_pool_for_chain(&self.ahead)
    }
}

impl Reading for OpenedReading {
    type Read = Opened;
    type Decoded = (crate::driver::Fetched, Decoding);

    fn decode(&self, mut fetched: crate::driver::Fetched) -> Self::Decoded {
        let passed = fetched.pass.take();
        let decoding = Decoding::of(
            &self.run.identity,
            &fetched,
            (self.forced, &self.readers, passed),
        );
        (fetched, decoding)
    }

    fn on_pool(&self, (_, decoding): &Self::Decoded) -> bool {
        self.pooled(decoding)
    }

    fn read(
        &self,
        (mut fetched, decoding): Self::Decoded,
        follows: &dyn Fn(&crate::refresh::Refresh) -> bool,
    ) -> HopRead<Opened> {
        // `ahead` reads only in a hand-off the document takes anyway.
        let ahead = self.pooled(&decoding).then_some(&self.ahead);
        let decoded = decoding.parsed(&self.run.identity);
        let work = self.work();
        if let Some(refresh) = decoded
            .refresh(&fetched, &self.readers, work)
            .filter(|refresh| follows(refresh))
        {
            return HopRead::Refresh(refresh);
        }
        HopRead::Document(decoded.opened(
            &self.run,
            &mut fetched,
            (self.extractor, &self.readers, true),
            ahead,
        ))
    }

    fn work(&self) -> &CountedWork {
        self.run.identity.metrics().counted_work()
    }
}

/// How a served page fared against its Label's Page check.
#[derive(Debug)]
pub enum Judged {
    /// It is the expected page: its handler is given it.
    Passed,
    /// Under `auto`, it failed its expected page, or its markup cannot
    /// judge it: its request runs in the browser instead.
    Escalated,
    /// It fails with this error, its handler never given it.
    Failed(CallError),
}

/// What Provenance names as the cause of an escalation by the Page check,
/// in place of a call: the setting.
pub const PAGE_CHECK_CALL: &str = "session.page_check";

/// What each of a code-free crawl's fields found in a page, in the order of
/// their names, with the document's base URL and original observation time
/// (ADRs 0123 and 0147).
#[derive(Clone, Debug)]
pub struct FieldsFound {
    /// The document's base URL.
    pub base_url: String,
    /// What each field found.
    pub found: Vec<Found>,
    /// When the document was originally observed, if known.
    pub observed_at: Option<std::time::SystemTime>,
}

/// What the Frontier learns from a served page (ADRs 0005 and 0120): the
/// redirect hops its crawl request's chain followed, and its document.
#[derive(Clone, Debug)]
pub struct Lesson {
    /// Each redirect hop its chain followed to its document, in order.
    pub redirects: Arc<[Redirected]>,
    /// Its document's URL, page signature and `rel=canonical`; `None` for
    /// a page holding no document, which teaches nothing more.
    pub signed: Option<Signed>,
}

/// What the Frontier learns from a served page's document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    /// The URL it was fetched at.
    pub url: ParsedUrl,
    /// Its page signature.
    pub signature: [u8; 32],
    /// The URL its `rel=canonical` names, resolved, when it names one.
    pub canonical: Option<Url>,
}
