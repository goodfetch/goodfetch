//! A page's formats read with the Clean-up rules (ADR 0047): the extractor
//! reads its serialized document, shadow roots included, and applies,
//! through its `Context`, the cosmetic matcher this module makes of the
//! page's Session's cosmetic rules and of the prompts the Consent prompt
//! runner hid (ADR 0048), before the main-content step and the Markdown
//! converter only. With `provenance.log` enabled, each cleaned-page read
//! emits one `formats` Provenance entry (even when nothing was removed),
//! recording the rules version, what was removed, and when Main content was
//! read after a removal, the share of its text removed, flagged strictly
//! above 20% (G6): `estimate` by default, an approximate ratio read from
//! what removal took (which can miss loss when a removed shadow slot hides
//! an article or overstate loss when an unrelated banner is removed), or
//! `exact` under `extraction.removal_share: exact`, which compares the
//! selected Extractor's Main content lengths before and after removal at the
//! cost of an extra untouched-page read (length-only; different words of
//! equal length yield zero loss). Empty, links-only, and raw-only requests
//! emit no `formats` entry, and with `provenance.log` off cleaned output is
//! still delivered with no log entry, so an absent entry cannot establish
//! that no call occurred (ADR 0047, ADR 0138).

use std::cell::RefCell;

use goodfetch_clean_up_rules::removal::{self, Removed, Rules, Share};
use goodfetch_counted_work::{CountedWork, ParsedHtml};
use goodfetch_engine::settings::Resolved;
use goodfetch_extractor::{
    CleanUp, Context, Demand, Document, Extractor, Measured, Plan, Reader, Serialization,
};
use goodfetch_protocol::page::{
    EXTRACTION_REMOVAL_SHARE, FormatsRequest, PageFormats, PageId, SessionId,
};
use serde_json::{Value, json};

use crate::cdp::SerializedDocument;
use crate::interception::Cosmetic;
use crate::page_value::RemovedFields;

/// What one `page.formats` call's rules did, as Provenance records it.
pub(super) struct FormatsRead {
    url: String,
    /// The digest of the Clean-up rules' version applied; none when no
    /// Filter list of the page's Session is on.
    version: Option<String>,
    removed: Vec<Removed>,
    removed_text: usize,
    /// The `PageFormats` fields affected when `removed` is non-empty
    /// (issue 1637).
    removed_fields: RemovedFields,
    /// What the removal took of the main content's text; none when it took
    /// nothing.
    share: Option<Share>,
    /// How the share was measured.
    measure: ShareMeasure,
}

/// How a call measures ADR 0047's share, as `extraction.removal_share`
/// chooses (ADR 0138).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ShareMeasure {
    /// Approximate share (`removed_text / (removed_text + after)`), run with
    /// no second Main content read; can understate loss (e.g., removing a
    /// shadow slot that hides an article) or overstate loss (e.g., removing an
    /// unrelated banner outside Main content).
    #[default]
    Estimate,
    /// Compares the selected Extractor's Main content lengths (white space
    /// aside) on the untouched and cleaned documents at the cost of an extra
    /// untouched-page read; measures length loss only (equal-length word
    /// changes yield zero loss).
    Exact,
}

impl ShareMeasure {
    /// The measure the Run's resolved settings `run` choose; the estimate
    /// without any.
    pub(super) fn of(run: Option<&Resolved>) -> Self {
        match run.map(|run| run.get::<&str>(&EXTRACTION_REMOVAL_SHARE)) {
            Some("exact") => Self::Exact,
            _ => Self::Estimate,
        }
    }

    /// Its name, as the setting and Provenance write it.
    fn name(self) -> &'static str {
        match self {
            Self::Estimate => "estimate",
            Self::Exact => "exact",
        }
    }
}

impl FormatsRead {
    /// The `PageFormats` fields ADR 0047's removal took elements out of.
    pub(super) fn removed_fields(&self) -> RemovedFields {
        self.removed_fields
    }

    /// Its Provenance entry, for the page `page_id` of the Session
    /// `session_id`, when it has one.
    pub(super) fn entry(&self, page_id: &PageId, session_id: Option<&SessionId>) -> Value {
        let share = self.share.unwrap_or(Share::of(0, 0));
        json!({
            "action": "formats",
            "page_id": page_id,
            "session_id": session_id,
            "url": self.url,
            "clean_up_rules": self.version,
            "removed": self.removed.iter().map(|element| json!({
                "rule": element.rule,
                // A prompt the Consent prompt runner hid names no list.
                "list": element.list.map_or("consent", |list| list.name()),
                "in_shadow_root": element.in_shadow_root,
                "text": element.text,
                "links": element.links,
            })).collect::<Vec<_>>(),
            "removed_text": self.removed_text,
            "main_content": self.share.map(|share| json!({ "before": share.before, "after": share.after })),
            "share": share.taken(),
            "share_measure": self.measure.name(),
            "flagged": share.flagged(),
        })
    }
}

/// The cosmetic matcher of one call: the rules of `cosmetic`, then the
/// runner's of the selectors `hidden`, both removing in place on the page's
/// one tree, their selectors from the engine's cache on `work`; it keeps
/// what it removed.
struct Matcher<'a> {
    cosmetic: Option<&'a Cosmetic>,
    hidden: &'a [String],
    work: &'a CountedWork,
    removal: RefCell<Option<removal::Removal>>,
}

impl CleanUp for Matcher<'_> {
    fn remove(&self, document: &ParsedHtml, url: &str) -> bool {
        let mut removal = self
            .cosmetic
            .map(|cosmetic| {
                removal::remove(
                    document,
                    url,
                    Rules {
                        lists: &cosmetic.lists,
                        version: &cosmetic.version,
                        choices: &cosmetic.choices,
                        hosts: &cosmetic.hosts,
                    },
                    self.work,
                )
            })
            .unwrap_or_default();
        removal::remove_selected(document, &mut removal, self.hidden, self.work);
        let took = !removal.removed.is_empty();
        *self.removal.borrow_mut() = Some(removal);
        took
    }
}

/// The formats `request` names, read from `document`, serialized as
/// `serialization` says, its main content found by `extractor`, the
/// cosmetic rules `cosmetic` holds and the runner's rules of the selectors
/// `hidden` applied before its main content, and what they did, its share
/// measured as `measure` says; none when the request reads nothing of the
/// cleaned page, so that no rule ran and Provenance has no line of it
/// (ADR 0138). A served page whose handler's reads keep its untouched
/// tree, `kept`, reads a copy of it, never a parse of its HTML, and leaves
/// it as it was.
pub(super) fn read(
    (document, kept): (&SerializedDocument, Option<&ParsedHtml>),
    serialization: Serialization,
    request: FormatsRequest,
    (extractor, measure): (&dyn Extractor, ShareMeasure),
    (cosmetic, hidden): (Option<&Cosmetic>, &[String]),
    work: &CountedWork,
) -> (PageFormats, Option<FormatsRead>) {
    let of = |html| Document {
        html,
        url: &document.url,
        base_url: &document.base_url,
        serialization,
    };
    let matcher = Matcher {
        cosmetic,
        hidden,
        work,
        removal: RefCell::new(None),
    };
    let context = Context {
        clean_up: (cosmetic.is_some() || !hidden.is_empty()).then_some(&matcher as &dyn CleanUp),
        extractor,
        work: work.clone(),
    };
    let Measured {
        formats,
        main_content_length,
    } = match kept {
        Some(kept) => {
            goodfetch_extractor::measured_formats_of(&of(&document.html), kept, &request, &context)
        }
        None => goodfetch_extractor::measured_formats(&of(&document.html), &request, &context),
    };
    let removal = matcher.removal.into_inner();
    let (removed, removed_text, share) = match removal {
        Some(removal) if !removal.removed.is_empty() => {
            // The formats read the main content of the document the rules
            // left. The estimate takes the text they removed as what the
            // main content lost; the exact share reads the served
            // document's main content too. A call that read no main content
            // measures no share (story 8).
            let share = main_content_length.map(|after| {
                let before = match measure {
                    ShareMeasure::Estimate => removal.removed_text + after,
                    ShareMeasure::Exact => match kept {
                        Some(kept) => goodfetch_extractor::main_content_length_of(
                            &of(&document.html),
                            kept,
                            extractor,
                            work,
                        ),
                        None => goodfetch_extractor::main_content_length(
                            &of(&document.html),
                            extractor,
                            work,
                        ),
                    },
                };
                Share::of(before, after)
            });
            (removal.removed, removal.removed_text, share)
        }
        Some(_) | None => (Vec::new(), 0, None),
    };
    let cleaned_up = Plan::of(&Demand {
        formats: &request,
        learning: false,
    })
    .runs(Reader::CleanUp);
    let removed_fields = if removed.is_empty() {
        RemovedFields::EMPTY
    } else {
        RemovedFields::of_request(&request)
    };
    let read = cleaned_up.then(|| FormatsRead {
        url: document.url.clone(),
        version: cosmetic.map(|cosmetic| cosmetic.version.clone()),
        removed,
        removed_text,
        removed_fields,
        share,
        measure,
    });
    (formats, read)
}

/// Whether `request` reads nothing of the page, so that reading it needs
/// neither a tree nor a blocking thread (issue 2189).
pub(super) fn reads_nothing(request: &FormatsRequest) -> bool {
    Plan::of(&Demand {
        formats: request,
        learning: false,
    })
    .readers()
    .next()
    .is_none()
}

#[cfg(test)]
mod tests;
