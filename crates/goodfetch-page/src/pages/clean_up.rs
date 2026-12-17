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
    EXTRACTION_REMOVAL_SHARE, FormatsRequest, PageFormats, PageId, PassageInvalidDetails,
    PassageRef, PassageSelection, SessionId,
};
use serde_json::{Value, json};

use crate::cdp::SerializedDocument;
use crate::interception::Cosmetic;
use crate::page_value::RemovedFields;

/// Provenance details captured for a cleaned-page `page.formats` call when
/// `provenance.log` is enabled.
struct FormatsProvenance {
    url: String,
    /// The digest of the Clean-up rules' version applied; none when no
    /// Filter list of the page's Session is on.
    version: Option<String>,
    removed: Vec<Removed>,
    removed_text: usize,
    /// What the removal took of the main content's text; none when it took
    /// nothing.
    share: Option<Share>,
    /// How the share was measured.
    measure: ShareMeasure,
}

/// What one `page.formats` call's rules did: the `PageFormats` fields
/// affected by removal (always tracked for sample comparison) and, when
/// `provenance.log` is on, the details for its `formats` Provenance entry.
pub(super) struct FormatsRead {
    /// The `PageFormats` fields affected when `removed` is non-empty
    /// (issue 1637).
    removed_fields: RemovedFields,
    /// Provenance payload captured when logging is enabled; `None` when
    /// `provenance.log` is off so no share measurement, string cloning, or
    /// trace JSON assembly runs.
    provenance: Option<FormatsProvenance>,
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
    /// `session_id`, when Provenance logging was enabled for the read.
    pub(super) fn entry(&self, page_id: &PageId, session_id: Option<&SessionId>) -> Option<Value> {
        let provenance = self.provenance.as_ref()?;
        let share = provenance.share.unwrap_or(Share::of(0, 0));
        Some(json!({
            "action": "formats",
            "page_id": page_id,
            "session_id": session_id,
            "url": provenance.url,
            "clean_up_rules": provenance.version,
            "removed": provenance.removed.iter().map(|element| json!({
                "rule": element.rule,
                // A prompt the Consent prompt runner hid names no list.
                "list": element.list.map_or("consent", |list| list.name()),
                "in_shadow_root": element.in_shadow_root,
                "text": element.text,
                "links": element.links,
            })).collect::<Vec<_>>(),
            "removed_text": provenance.removed_text,
            "main_content": provenance.share.map(|share| json!({ "before": share.before, "after": share.after })),
            "share": share.taken(),
            "share_measure": provenance.measure.name(),
            "flagged": share.flagged(),
        }))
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

    fn version(&self) -> Option<&str> {
        self.cosmetic.map(|cosmetic| cosmetic.version.as_str())
    }
}

/// The formats `request` names, read from `document`, serialized as
/// `serialization` says, its main content found by `extractor`, the
/// Parameters for reading and cleaning a page's formats via [`read`].
#[derive(Clone, Copy)]
pub(super) struct ReadRequest<'a> {
    pub(super) document: &'a SerializedDocument,
    pub(super) kept: Option<&'a ParsedHtml>,
    pub(super) serialization: Serialization,
    pub(super) request: FormatsRequest,
    pub(super) extractor: &'a dyn Extractor,
    pub(super) measure: Option<ShareMeasure>,
    pub(super) cosmetic: Option<&'a Cosmetic>,
    pub(super) hidden: &'a [String],
    pub(super) work: &'a CountedWork,
}

/// The formats `req.request` asks of `req.document` (parsed in
/// `req.serialization`), with the cosmetic rules `req.cosmetic` holds and the
/// runner's rules of the selectors `req.hidden` applied before its main
/// content, and what they did; when `req.measure` is `Some`, its share is
/// measured as `req.measure` says and Provenance details are kept; when
/// `req.measure` is `None` (`provenance.log` off), cosmetic removal still runs
/// and `removed_fields` is still tracked while share measurement (including
/// `ShareMeasure::Exact`'s extra untouched-page read) and Provenance capture
/// are skipped. Returns `None` for the [`FormatsRead`] when the request reads
/// nothing of the cleaned page, so that no rule ran and Provenance has no line
/// of it (ADR 0138). A served page whose handler's reads keep its untouched
/// tree, `req.kept`, reads a copy of it, never a parse of its HTML, and leaves
/// it as it was.
pub(super) fn read(req: ReadRequest<'_>) -> (PageFormats, Option<FormatsRead>) {
    read_with_options(req, None, None)
        .expect("invariant: read without resolve cannot fail passage resolution")
}

/// Like [`read`], also resolving an optional [`PassageRef`] (`#4864`) and
/// applying optional [`PassageSelection`] ranking/budgeting (`#4866`).
///
/// # Errors
///
/// Returns [`PassageInvalidDetails`] when `resolve` fails verification.
pub(super) fn read_with_options(
    req: ReadRequest<'_>,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
) -> Result<(PageFormats, Option<FormatsRead>), PassageInvalidDetails> {
    let ReadRequest {
        document,
        kept,
        serialization,
        request,
        extractor,
        measure,
        cosmetic,
        hidden,
        work,
    } = req;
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
        Some(kept) => goodfetch_extractor::measured_formats_of_with_options(
            &of(&document.html),
            kept,
            &request,
            resolve,
            selection,
            &context,
        )?,
        None => goodfetch_extractor::measured_formats_with_options(
            &of(&document.html),
            &request,
            resolve,
            selection,
            &context,
        )?,
    };
    let removal = matcher.removal.into_inner();
    let took_any = removal
        .as_ref()
        .is_some_and(|removal| !removal.removed.is_empty());
    let mut effective = request;
    if selection.is_some() && effective.passages.is_none() {
        effective.passages = Some(goodfetch_protocol::page::Asked);
    }
    let cleaned_up = Plan::of(&Demand {
        formats: &effective,
        learning: false,
    })
    .runs(Reader::CleanUp)
        || resolve.is_some();
    let removed_fields = if took_any {
        RemovedFields::of_request(&effective)
    } else {
        RemovedFields::EMPTY
    };
    let read = cleaned_up.then(|| FormatsRead {
        removed_fields,
        provenance: measure.map(|measure| {
            build_provenance(
                document,
                kept,
                serialization,
                extractor,
                cosmetic,
                work,
                removal,
                main_content_length,
                measure,
            )
        }),
    });
    Ok((formats, read))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal provenance helper keeping read_with_resolve below clippy's line limit"
)]
fn build_provenance(
    document: &SerializedDocument,
    kept: Option<&ParsedHtml>,
    serialization: Serialization,
    extractor: &dyn Extractor,
    cosmetic: Option<&Cosmetic>,
    work: &CountedWork,
    removal: Option<goodfetch_clean_up_rules::removal::Removal>,
    main_content_length: Option<usize>,
    measure: ShareMeasure,
) -> FormatsProvenance {
    let of = |html| Document {
        html,
        url: &document.url,
        base_url: &document.base_url,
        serialization,
    };
    let (removed, removed_text, share) = match removal {
        Some(removal) if !removal.removed.is_empty() => {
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
    FormatsProvenance {
        url: document.url.clone(),
        version: cosmetic.map(|cosmetic| cosmetic.version.clone()),
        removed,
        removed_text,
        share,
        measure,
    }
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
