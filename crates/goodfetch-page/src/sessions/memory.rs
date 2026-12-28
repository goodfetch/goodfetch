//! A page past its memory cap (ADR 0040's shedding ladder): at each sample
//! that finds the Resource governor's memory critical, each open page of a
//! Run is measured, its JavaScript heap and the buffers it holds as its
//! renderer reports them, and one past `governor.browser.page_memory_cap`
//! ends at its safe point, once no call on it is in flight: it closes,
//! emits `close`, and its later calls raise `page_memory_exceeded`, which
//! is retryable, as a crashed page's raise `page_crashed`.

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{catalog_value, value_as};
use goodfetch_protocol::governor::{BROWSER_PAGE_MEMORY_CAP, GovernorLevel};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};

use super::life::Ending;
use super::lifecycle::PageEffect;
use super::{OpenPage, Sessions};
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;

impl Sessions {
    /// Ends each page of `run` past its memory cap at every sample that
    /// finds memory critical, until the Run stops.
    pub(super) fn end_pages_past_their_cap(&self, run: &BrowserRun) {
        let sessions = self.clone();
        let mut samples = run.governor.share().samples();
        let stopping = run.identity.owner().child_token();
        let limit = page_memory_cap(&run.identity);
        let run_id = run.identity.id().clone();
        run.identity.spawn(async move {
            loop {
                tokio::select! {
                    () = stopping.cancelled() => return,
                    changed = samples.changed() => if changed.is_err() { return },
                }
                if *samples.borrow_and_update() != GovernorLevel::Critical {
                    continue;
                }
                for (page_id, page) in sessions.index.pages_of(&run_id) {
                    if page.in_browser.is_held_by_person() {
                        continue;
                    }
                    let Ok(memory) = CdpPage::of(&page.driver).memory_held().await else {
                        continue;
                    };
                    let cap: u64 = value_as(&BROWSER_PAGE_MEMORY_CAP, &limit.value);
                    if memory > cap && !page.in_browser.is_held_by_person() && page.life.past_cap()
                    {
                        let ending = sessions.clone();
                        let limit = limit.clone();
                        page.run.identity.clone().spawn(async move {
                            ending.end_past_cap(page_id, page, memory, limit).await;
                        });
                    }
                }
            }
        });
    }

    /// Ends `page`, which held `memory` past `limit`, once no call on it is
    /// in flight.
    async fn end_past_cap(
        &self,
        page_id: PageId,
        page: OpenPage,
        memory: u64,
        limit: SettingLimit,
    ) {
        page.life.idle().await;
        tracing::warn!(
            page_id = %page_id.0,
            memory,
            cap = %limit.value,
            "memory is critical: a page past `governor.browser.page_memory_cap` ends"
        );
        match page.life.end(&Ending::MemoryExceeded { memory, limit }) {
            Ok(PageEffect::Close) => {
                page.driver.close().await;
                // The close the engine sent is confirmed (P29), unless the
                // page's watch saw its target's end first. Whichever acts
                // on the end, the page leaves for the ended pages, whose
                // later calls raise `page_memory_exceeded` again.
                match page.life.end(&Ending::Destroyed) {
                    Ok(effect) => {
                        self.page_ended(&page.run, &page.life, effect).await;
                    }
                    Err(error) => tracing::error!(%error, "a page's end was refused"),
                }
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "a page past its memory cap did not end"),
        }
    }
}

/// `governor.browser.page_memory_cap` as the settings of the Run
/// `identity` names set it, with its layer.
fn page_memory_cap(identity: &RunIdentity) -> SettingLimit {
    identity
        .settings()
        .and_then(|settings| settings.resolved().effective(&BROWSER_PAGE_MEMORY_CAP))
        .map_or_else(
            || SettingLimit {
                key: BROWSER_PAGE_MEMORY_CAP.name.to_owned(),
                value: catalog_value(&BROWSER_PAGE_MEMORY_CAP).clone(),
                layer: SettingsLayer::Default,
                origin: None,
            },
            |effective| SettingLimit {
                key: BROWSER_PAGE_MEMORY_CAP.name.to_owned(),
                value: effective.value.clone(),
                layer: effective.layer,
                origin: effective.origin,
            },
        )
}
