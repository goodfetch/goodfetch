//! Document inspection and judgement on [`super::FetchTiers`]: Frontier
//! lessons, link/field extraction, click-based link discovery, Page checks,
//! and Block classification (ADRs 0005, 0006, 0035, 0093, 0120, 0123, 0147).

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use encoding_rs::Encoding;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::{CallContext, CallError, ParsedUrl};
use goodfetch_extractor::fields::Found;
use goodfetch_page::blocks::Block;
use goodfetch_page::page_value::{CosmeticSelectors, DiscoveredByClicking};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::foxhound::crawl::CRAWL_START;
use goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_LINKS;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::read::PageField;
use goodfetch_protocol::settings::page_check::PageCheck;

use super::FetchTiers;
use super::calls;
use super::decoding::{Classified, FieldsFound, Judged, Lesson, PAGE_CHECK_CALL, Signed};
use super::provenance::{blocked, chosen_extractor, classifies_blocks};
use super::served::{LinksUnread, ServedLinks, ServedPage};
use crate::canonical::canonical;
use crate::choice::{Unserved, unserved};
use crate::document::{self, matched};
use crate::expected_page::{self, Verdict};

/// Validates `locator` and rejects frame locators for main-document-only
/// crawl operations (`links`, `browser_links`, `discover_links_by_clicking`).
fn validate_main_document_locator(
    locator: &goodfetch_protocol::page::Locator,
    operation: &'static str,
) -> Result<(), CallError> {
    goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))?;
    if !locator.frames.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`{operation}` does not support frame locators; target elements in the page's main document",
            ),
        ));
    }
    Ok(())
}

impl FetchTiers {
    /// What the served page `page_id` teaches the Frontier (ADRs 0005 and
    /// 0120): the redirect hops its chain followed, and its document's URL,
    /// page signature and `rel=canonical`, read on its Run's blocking
    /// owner; `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn lesson(&self, page_id: &PageId) -> Option<Lesson> {
        let page = self.served_page(page_id)?;
        Some(Lesson {
            redirects: Arc::clone(page.redirects()),
            signed: self.signed(page_id, &page).await,
        })
    }

    /// The URL, the page signature and the `rel=canonical` of `page`, the
    /// served page `page_id`, read on its Run's blocking owner; `None` for
    /// a page holding no document.
    async fn signed(&self, page_id: &PageId, page: &ServedPage) -> Option<Signed> {
        if page.not_document().is_some() {
            return None;
        }
        let served = Arc::clone(page.document());
        let links = self.served.page_links(page_id);
        // The readers of its untouched page signed it as they read it.
        if let Some((signature, in_head)) = page.untouched().signed() {
            let canonical = in_head
                .cloned()
                .or_else(|| crate::canonical::in_headers(&links, served.url.as_url()));
            return Some(Signed {
                url: served.url.clone(),
                signature,
                canonical,
            });
        }
        let run = served.run.identity.clone();
        let work = run.metrics().counted_work().clone();
        let extractor = chosen_extractor(&run, served.extractor);
        let signed = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                let signature = goodfetch_extractor::page_signature(
                    &goodfetch_extractor::Document {
                        html: &served.html,
                        url: served.url.as_str(),
                        base_url: served.base_url.as_str(),
                        serialization: goodfetch_extractor::Serialization::Served,
                    },
                    extractor.extractor(),
                    &work,
                );
                let canonical = canonical(
                    &served.html,
                    &links,
                    served.base_url.as_url(),
                    served.url.as_url(),
                    &work,
                );
                Signed {
                    url: served.url.clone(),
                    signature,
                    canonical,
                }
            })
            .await;
        Some(signed)
    }

    /// The elements the CSS selector `selector` matches in the page
    /// `page_id`'s document: a served page's, read on its Run's blocking
    /// owner; a browser page's, read by the page itself in the guard's
    /// isolated world with what a person sees of each element (the
    /// Frontier's `trap_links`, ADR 0035); `None` when no tier serves that
    /// page, as a closed one.
    ///
    /// # Errors
    ///
    /// When `selector` is no CSS selector, or the browser page's read
    /// failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        let Some((served, encoding, untouched)) = self.served.open_for_links(&locator.page_id)
        else {
            return self.browser_links(locator, operation, work).await;
        };
        if let Err(error) = validate_main_document_locator(locator, operation) {
            return Some(Err(LinksUnread::Page(error)));
        }
        if locator.by.is_some()
            || !locator.steps.is_empty()
            || goodfetch_page::locator::is_xpath(&locator.selector)
        {
            return Some(Err(LinksUnread::Page(self.served.unserved(
                &locator.page_id,
                operation,
                false,
            ))));
        }
        // The readers of its untouched page read the links the Run asked
        // for as they read it.
        if let Some(read) = untouched.links(&locator.selector) {
            return Some(
                read.map(|elements| ServedLinks {
                    url: served.url.as_str().to_owned(),
                    base_url: served.base_url.as_str().to_owned(),
                    parsed_base_url: Some(served.base_url.clone()),
                    encoding,
                    elements,
                })
                .map_err(LinksUnread::Selector),
            );
        }
        // Any other selector reads the page's kept tree while a handler
        // reads it, else a parse of its document (ADR 0138).
        let selector = locator.selector.clone();
        let work = served.run.identity.metrics().counted_work().clone();
        let document = Arc::clone(&served);
        let read = calls::on_tree(&served, move |tree| {
            matched(tree, &selector, &work).map(|elements| ServedLinks {
                url: document.url.as_str().to_owned(),
                base_url: document.base_url.as_str().to_owned(),
                parsed_base_url: Some(document.base_url.clone()),
                encoding,
                elements,
            })
        })
        .await?;
        Some(read.map_err(LinksUnread::Selector))
    }

    /// The base URL of the page `page_id`'s document, against which a
    /// handler's relative `enqueue` resolves (ADR 0120): a served page's,
    /// held as its document was read; a browser page's, read by the page
    /// itself from the document it shows now, as [`FetchTiers::links`]
    /// reads it. `None` when no tier serves that page, as a closed one.
    ///
    /// # Errors
    ///
    /// When the browser page's read failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn base_url(
        &self,
        page_id: &PageId,
        work: &CountedWork,
    ) -> Option<Result<ParsedUrl, CallError>> {
        if let Some(page) = self.served_page(page_id) {
            return Some(Ok(page.document().base_url.clone()));
        }
        // A selector that matches nothing reads the document's base URL
        // alone.
        let read = self
            .browser_links(
                &goodfetch_protocol::page::Locator::new(page_id.clone(), ":not(*)"),
                CRAWL_REQUEST_LINKS.name,
                work,
            )
            .await?;
        Some(
            read.map_err(|unread| match unread {
                LinksUnread::Page(error) => error,
                LinksUnread::Selector(invalid) => CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("the engine's own selector of no element did not parse: {invalid}"),
                ),
            })
            .and_then(|read| {
                if let Some(parsed) = read.parsed_base_url {
                    return Ok(parsed);
                }
                ParsedUrl::parse_counted(work, &read.base_url).map_err(|_| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!(
                            "The page's base URL `{}` is no absolute URL.",
                            read.base_url
                        ),
                    )
                })
            }),
        )
    }

    /// What each of `fields` finds in the page `page_id`'s document, in
    /// the order of their names: a served page's, read on its Run's
    /// blocking owner, by CSS selectors and `XPath` 1.0 expressions alike,
    /// as a browser reads them; a browser page's, read by the page itself
    /// in one engine read (ADRs 0123 and 0147). `None` when no tier serves
    /// that page, as a closed one.
    ///
    /// # Errors
    ///
    /// `invalid_params` for a CSS selector or an `XPath` expression the
    /// engine does not read, and those of the browser page's read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let Some((served, untouched, observed_at)) = self.served.open_for_fields(page_id) else {
            return self.browser_field_elements(page_id, fields).await;
        };
        let invalid =
            |sentence: String| CallError::protocol(ProtocolFailure::InvalidParams, sentence);
        // The readers of its untouched page read the value fields the Run
        // asked for as they read it.
        if let Some(locators) = document::value_locators(fields)
            && let Some(read) = untouched.fields(&locators)
        {
            return Some(
                read.map(|elements| FieldsFound {
                    base_url: served.base_url.as_str().to_owned(),
                    found: elements.into_iter().map(Found::One).collect(),
                    observed_at,
                })
                .map_err(|refused| invalid(refused.to_string())),
            );
        }
        let fields = fields.clone();
        let work = served.run.identity.metrics().counted_work().clone();
        let base_url = served.base_url.as_str().to_owned();
        let read = calls::on_tree(&served, move |tree| {
            document::found(tree, &fields, &work).map(|found| FieldsFound {
                base_url,
                found,
                observed_at,
            })
        })
        .await?;
        Some(read.map_err(invalid))
    }

    /// What each of `fields` finds in the browser page `page_id`'s
    /// document, as [`FetchTiers::field_elements`] reads them; `None` for a
    /// page no browser holds.
    async fn browser_field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let pages = self.served.browser()?;
        let answer = match pages
            .read(
                page_id,
                goodfetch_page::fields::READ,
                goodfetch_page::fields::argument(fields),
                CosmeticSelectors::Omit,
                CRAWL_START.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(error)),
        };
        let observed_at = pages.observed_at(page_id).await;
        Some(
            goodfetch_page::fields::answered(&answer, fields, CRAWL_START.name).map(|answered| {
                FieldsFound {
                    base_url: answered.base_url,
                    found: answered.found,
                    observed_at,
                }
            }),
        )
    }

    /// The elements `locator` matches in its browser page's document, as
    /// [`FetchTiers::links`] reads them; `None` for a page no browser holds.
    async fn browser_links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        static READ_SCRIPT: LazyLock<String> = LazyLock::new(|| {
            goodfetch_page::locator::wrap_call_function(goodfetch_frontier::trap_links::READ)
        });
        let pages = self.served.browser()?;
        if let Err(error) = validate_main_document_locator(locator, operation) {
            return Some(Err(LinksUnread::Page(error)));
        }
        // Checked through the engine's cache for plain CSS selectors, so a Run's
        // pages compile the selector once between them (#1884's C2-3). `getBy*`
        // constructors and XPath expressions resolve directly in `resolve.js`.
        if locator.by.is_none()
            && !goodfetch_page::locator::is_xpath(&locator.selector)
            && let Err(invalid) = document::matcher(&locator.selector, work)
        {
            return Some(Err(LinksUnread::Selector(invalid)));
        }
        let answer = match pages
            .read(
                &locator.page_id,
                &READ_SCRIPT,
                goodfetch_frontier::trap_links::read_params(
                    &locator.selector,
                    locator.by.as_ref(),
                    &locator.steps,
                    None,
                ),
                CosmeticSelectors::Include,
                CRAWL_REQUEST_LINKS.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(LinksUnread::Page(error))),
        };
        if let Some(invalid) = answer.get("invalid") {
            let selector = invalid.get("selector").and_then(serde_json::Value::as_str);
            let message = invalid
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("invalid locator");
            return Some(Err(LinksUnread::Page(goodfetch_page::locator::unparsed(
                selector, message,
            ))));
        }
        let Some((url, base_url, encoding, elements)) = document::browser_matched(&answer) else {
            return Some(Err(LinksUnread::Page(CallError::protocol(
                ProtocolFailure::InternalError,
                "the browser page's read of its links answered no list of elements",
            ))));
        };
        Some(Ok(ServedLinks {
            url,
            base_url,
            parsed_base_url: None,
            encoding: Encoding::for_label(encoding.as_bytes()).unwrap_or(encoding_rs::UTF_8),
            elements,
        }))
    }

    /// Judges the served page `page_id`'s document against `check`, its
    /// Label's Page check, before its handler is given it (ADRs 0006 and
    /// 0093), read on its Run's blocking owner: a page failing its expected
    /// page, or one its markup cannot judge, escalates under `auto` and
    /// fails under a forced tier, with `page_check_failed` or, unjudged,
    /// `browser_required`; a login page fails with `logged_out` on every
    /// tier. A page holding no document has no markup to judge: it passes.
    /// `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn judge(&self, page_id: &PageId, check: &PageCheck) -> Option<Judged> {
        let page = self.served_page(page_id)?;
        if page.not_document().is_some() {
            return Some(Judged::Passed);
        }
        let document = Arc::clone(page.document());
        let status = page.status();
        let choice = page.choice();
        let run = Arc::clone(&document.run);
        let url = document.url.clone();
        let headers = page
            .own_response()
            .map(|response| response.headers.clone())
            .unwrap_or_default();
        // The readers of its untouched page judged it as they read it.
        let (verdict, noindex) = if let Some((verdict, robots)) = page.untouched().judged(check) {
            let noindex = verdict == Verdict::NotExpected
                && goodfetch_page::noindex::marked(&headers, robots);
            (verdict, noindex)
        } else {
            let check = check.clone();
            let identity = &run.identity;
            let work = identity.metrics().counted_work().clone();
            identity
                .owner()
                .analysis(identity.metrics().counted_work(), move || {
                    expected_page::judge(
                        &check,
                        document.url.as_str(),
                        &document.html,
                        &headers,
                        &work,
                    )
                })
                .await
        };
        if !matches!(verdict, Verdict::Expected) {
            page.pending_cache().keep_out();
        }
        Some(match verdict {
            Verdict::Expected => Judged::Passed,
            Verdict::LoginPage => Judged::Failed(expected_page::logged_out(url.as_str(), status)),
            Verdict::NotExpected | Verdict::Unjudged if choice.forced.is_none() => {
                Judged::Escalated
            }
            Verdict::NotExpected => {
                Judged::Failed(expected_page::failed(url.as_str(), status, noindex))
            }
            Verdict::Unjudged => match unserved(choice, PAGE_CHECK_CALL, false) {
                Unserved::Escalated(_) => Judged::Escalated,
                Unserved::Refused(error) => Judged::Failed(error),
            },
        })
    }

    /// Whether the served page `page_id` is an HTML document on a non-login
    /// path containing an `<input type="password">` without
    /// `autocomplete="new-password"` (ADR 0006, #2393). Invoked only when a
    /// resumed pool Session's first page (`revalidate: true`) has no declared
    /// `session.page_check`.
    pub async fn has_login_password_input(&self, page_id: &PageId) -> bool {
        let Some(page) = self.served_page(page_id) else {
            return false;
        };
        if page.not_document().is_some() {
            return false;
        }
        let document = Arc::clone(page.document());
        let run = Arc::clone(&document.run);
        let identity = &run.identity;
        let work = identity.metrics().counted_work().clone();
        identity
            .owner()
            .analysis(identity.metrics().counted_work(), move || {
                expected_page::has_login_password_input(
                    document.url.as_str(),
                    &document.html,
                    &work,
                )
            })
            .await
    }

    /// The Block cause of the served page `page_id`'s document, as the
    /// Product's Block classification tells it (ADR 0035), with the
    /// `blocked` its crawl request ends with when nothing moves it: the
    /// rules a browser page's navigation is judged by, so a crawl's HTTP
    /// tiers meet the blocks its browser does (spec #600). `None` for a
    /// document no rule classifies, a page holding no document, one closed,
    /// or before the engine's pages were handed over.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn block(&self, page_id: &PageId) -> Option<(Block, CallError)> {
        let page = self.served_page(page_id)?;
        if page.not_document().is_some() {
            return None;
        }
        let response = page.own_response()?;
        let found = match page.classified() {
            Classified::Read(classified) => classified.as_ref().map(|block| {
                let received = page.document().run.identity.clock().wall();
                (block.clone(), blocked(block.clone(), response, received))
            }),
            Classified::NotRead => {
                let run = Arc::clone(&page.document().run);
                if classifies_blocks(&run.identity) && self.served.browser().is_some() {
                    self.served
                        .classified(&run.identity, response.clone(), Arc::clone(page.document()))
                        .await
                } else {
                    None
                }
            }
        };
        if found.is_some() {
            page.pending_cache().keep_out();
        }
        found
    }

    /// Clicks every element matching `locator` on its page in document order
    /// through the guard to discover script-only links (issue 1087): on a
    /// non-browser tier it escalates under `fetch.tier: auto` and fails with
    /// `browser_required` under a forced tier.
    ///
    /// # Errors
    ///
    /// `attempt_ended` (escalated) or `browser_required` on a non-browser tier,
    /// `invalid_params` for an invalid CSS selector, `closed` when the page is
    /// closed, or the browser's error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once a click has been dispatched: dropping the future
    /// disarms discovery interception via RAII drop guard, though already-sent
    /// click inputs on the page remain applied.
    pub async fn discover_links_by_clicking(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        context: &CallContext,
    ) -> Result<DiscoveredByClicking, CallError> {
        const OPERATION: &str =
            goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS
                .name;
        if !locator.frames.is_empty() {
            validate_main_document_locator(locator, OPERATION)?;
        }
        if self.served.is_served_page(&locator.page_id) {
            return Err(self.served.unserved(&locator.page_id, OPERATION, false));
        }
        if self.served.is_light_page(&locator.page_id) {
            return Err(self.served.unserved_light(&locator.page_id, OPERATION));
        }
        let Some(pages) = self.served.browser() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        pages.discover_links_by_clicking(locator, context).await
    }
}
