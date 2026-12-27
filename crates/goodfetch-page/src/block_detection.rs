//! Plan the document read from the navigation response and keep the
//! same proxy attribution through classification, including on Wall refetches.

use goodfetch_protocol::page::PageResponse;

use crate::blocks::{self, Block, BlockClassifier, NoBlocks, Party};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::PageDriver;
use crate::proxy::party;

pub(crate) struct BlockPlan<'a> {
    classifier: &'a dyn BlockClassifier,
    pub(crate) party: Party,
    pub(crate) markers: &'static [&'static str],
}

impl<'a> BlockPlan<'a> {
    pub(crate) fn new(
        run: &BrowserRun,
        driver: &PageDriver,
        classifier: &'a dyn BlockClassifier,
        response: &PageResponse,
    ) -> Self {
        if !blocks::enabled(&run.identity) {
            return Self {
                classifier: &NoBlocks,
                party: Party::Site,
                markers: &[],
            };
        }
        let party = driver
            .proxy()
            .map_or(Party::Site, |proxy| party(proxy.page_response(response)));
        // A proxy's own refusal is never a site's Block cause (ADR 0053).
        let markers = match party {
            Party::Proxy => &[][..],
            Party::Site => classifier.markers(response.status),
        };
        Self {
            classifier,
            party,
            markers,
        }
    }

    /// The classifier accepts one marker per line in place of full
    /// markup, so no page has to send its entire document (ADR 0140, C4).
    pub(crate) fn classify(&self, response: &PageResponse, holding: &[String]) -> Option<Block> {
        if holding.is_empty() {
            return self.classifier.classify(response, self.party, "");
        }
        self.classifier
            .classify(response, self.party, &holding.join("\n"))
    }
}
