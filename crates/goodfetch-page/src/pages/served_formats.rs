//! The formats a code-free crawl reads of a document a fetch tier served,
//! read in the document's one hand-off to the analysis pool, on a copy of
//! its tree, before its Page signature takes the tree as served (issue
//! 2189): `page.formats` then answers from them, with no read of its own.
//! The types behind [`ServedFormatsAhead`] and [`FormatsReadAhead`], the
//! seams `page_value` names.

use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, ParsedHtml};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_extractor::{BuiltIn, Chosen, Serialization};
use goodfetch_protocol::page::{FormatsRequest, PageFormats, PageId};
use serde_json::Value;

use super::clean_up::{self, FormatsRead, ReadRequest, ShareMeasure};
use crate::cdp::SerializedDocument;
use crate::extractor;
use crate::interception::Cosmetic;
use crate::page_value::{FormatsReadAhead, RemovedFields, ServedDocumentSlice, ServedFormatsAhead};

/// How the formats of a Run's served documents are read ahead, as
/// `page.formats` reads them: the request, the main-content step, the
/// share's measure (when `provenance.log` is on) and the cosmetic rules,
/// each made once for the Run.
pub(crate) struct ServedFormatsReader {
    request: FormatsRequest,
    extractor: Chosen,
    measure: Option<ShareMeasure>,
    cosmetic: Option<Cosmetic>,
}

/// The formats a [`ServedFormatsReader`] read of one served document, and
/// what its rules did, which `page.formats` answers a call asking for the
/// same request with.
pub(crate) struct ServedFormats {
    request: FormatsRequest,
    formats: PageFormats,
    read: Option<FormatsRead>,
}

impl ServedFormatsReader {
    /// The reader of the formats `request` names of `run`'s served
    /// documents, read with `label`, their Label's `content.extractor`, and
    /// `cosmetic`, the Run's cosmetic rules for them. When `logs_provenance`
    /// is false, share measurement and Provenance capture are skipped while
    /// cosmetic removal and `removed_fields` tracking stay active.
    pub(crate) fn of(
        run: &RunIdentity,
        logs_provenance: bool,
        request: FormatsRequest,
        label: Option<BuiltIn>,
        cosmetic: Option<Cosmetic>,
    ) -> Self {
        let resolved = run.settings().map(RunSettings::resolved);
        Self {
            request,
            extractor: extractor::served(resolved, label),
            measure: logs_provenance.then(|| ShareMeasure::of(resolved)),
            cosmetic,
        }
    }
}

impl ServedFormatsAhead for ServedFormatsReader {
    fn read(
        &self,
        slice: ServedDocumentSlice<'_>,
        kept: Option<&ParsedHtml>,
        work: &CountedWork,
    ) -> Arc<dyn FormatsReadAhead> {
        let document = SerializedDocument {
            html: slice.html.clone(),
            url: slice.url.as_str().to_owned(),
            base_url: slice.base_url.as_str().to_owned(),
        };
        let (formats, read) = clean_up::read(ReadRequest {
            document: &document,
            kept,
            serialization: Serialization::Served,
            request: self.request,
            extractor: self.extractor.extractor(),
            measure: self.measure,
            cosmetic: self.cosmetic.as_ref(),
            hidden: &[],
            work,
        });
        Arc::new(ServedFormats {
            request: self.request,
            formats,
            read,
        })
    }
}

impl FormatsReadAhead for ServedFormats {
    fn answers(&self, request: FormatsRequest) -> Option<&PageFormats> {
        (self.request == request).then_some(&self.formats)
    }

    fn entry(&self, page_id: &PageId) -> Option<Value> {
        self.read
            .as_ref()
            .and_then(|read| read.entry(page_id, None))
    }

    fn removed_fields(&self) -> RemovedFields {
        self.read
            .as_ref()
            .map_or(RemovedFields::EMPTY, FormatsRead::removed_fields)
    }
}
