//! The browsers the governor counts and sheds (ADR 0040): each browser a
//! Run's pool launched joins through the Run's share with its process,
//! and reports how many pages it holds open and whether one is held. At
//! each sample the governor measures every one, the process and its
//! descendants as it counts the engine's (PSS on Linux); at critical it
//! sheds them by the shedding ladder's rule (`ladder`), and the pool closes
//! or recycles each browser shed. A Run's footprint, which the last resort
//! weighs, is its browsers', since Runs never share a browser process. A
//! Borrowed browser never joins, so it is neither shed nor counted.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use tokio::sync::watch;

use super::ladder::{self, Candidate, Weight};

/// Whether a browser holds a page that keeps it from being shed, and who
/// holds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageHold {
    /// None of its pages is held.
    #[default]
    None,
    /// A page in a Human pause or under a raw CDP attach bound to its work
    /// item's lease: the browser is never shed while it holds one.
    Held,
    /// A page under a person's control in the Live view: the browser is
    /// never shed, and its Run is stopped last, only once the person hands
    /// back or leaves.
    Person,
}

/// What a browser reports of its use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserUse {
    /// The pages it holds open.
    pub open_pages: usize,
    /// Whether one of them is held.
    pub held: PageHold,
}

/// One governor sample's measured memory footprint of a browser and its
/// descendants (ADRs 0040 and 0143).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserFootprint {
    /// The browser sample number that measured `bytes`, from 1 for the first.
    pub sample: u64,
    /// What the browser and its descendants used at `sample`, in bytes.
    pub bytes: u64,
}

/// Every browser that joined, which clones share.
#[derive(Clone, Debug)]
pub(crate) struct Browsers {
    table: Arc<Mutex<Table>>,
    /// Incremented whenever any browser enters or leaves `PageHold::Person`
    /// (or drops while holding one), so storage safe-point stops can wait for
    /// handback without polling (ADRs 0040 and 0122).
    person_hold_changes: Arc<watch::Sender<u64>>,
}

impl Default for Browsers {
    fn default() -> Self {
        Self {
            table: Arc::new(Mutex::new(Table::default())),
            person_hold_changes: Arc::new(watch::Sender::new(0)),
        }
    }
}

#[derive(Debug, Default)]
struct Table {
    next: u64,
    /// How many browser footprint samples the governor has begun.
    samples_begun: u64,
    list: BTreeMap<u64, Entry>,
}

#[derive(Debug)]
struct Entry {
    /// The Run's share it joined through.
    run: u64,
    process: u32,
    usage: BrowserUse,
    /// What it used at the last sample, once measured.
    footprint: Option<BrowserFootprint>,
    /// Whether the governor shed it.
    shed: watch::Sender<bool>,
}

/// A browser of a Run's pool, as the governor counts and sheds it, until
/// the value drops.
#[derive(Debug)]
pub struct GovernedBrowser {
    browsers: Browsers,
    id: u64,
    shed: watch::Receiver<bool>,
}

impl Browsers {
    pub(crate) fn owned(owner: crate::sync::StateOwner) -> Self {
        Self {
            table: Arc::new(Mutex::owned(Table::default(), owner)),
            person_hold_changes: Arc::new(watch::Sender::new(0)),
        }
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock()
    }

    /// Subscribes to changes in whether any browser holds a `PageHold::Person`
    /// page (ADRs 0040 and 0122).
    pub(crate) fn subscribe_person_holds(&self) -> watch::Receiver<u64> {
        self.person_hold_changes.subscribe()
    }

    /// The browser running as `process` joins for the Run `run`.
    pub(crate) fn join(&self, run: u64, process: u32) -> GovernedBrowser {
        let (sender, shed) = watch::channel(false);
        let mut table = self.table();
        table.next += 1;
        let id = table.next;
        table.list.insert(
            id,
            Entry {
                run,
                process,
                usage: BrowserUse::default(),
                footprint: None,
                shed: sender,
            },
        );
        GovernedBrowser {
            browsers: self.clone(),
            id,
            shed,
        }
    }

    /// Begins a browser footprint sample, returning its sample number and
    /// every browser's process, by its number, to measure.
    pub(crate) fn begin_sample(&self) -> (u64, Vec<(u64, u32)>) {
        let mut table = self.table();
        table.samples_begun += 1;
        let sample = table.samples_begun;
        let processes = table
            .list
            .iter()
            .map(|(id, entry)| (*id, entry.process))
            .collect();
        (sample, processes)
    }

    /// How many browser footprint samples the governor has begun: a sample
    /// numbered up to it began reading process memory no later than work done
    /// after this answer (mirrors ADR 0122's `storage_samples_begun`).
    pub(crate) fn samples_begun(&self) -> u64 {
        self.table().samples_begun
    }

    /// Keeps what each browser, by its number, used at `sample`.
    pub(crate) fn measured(&self, sample: u64, footprints: &[(u64, u64)]) {
        let mut table = self.table();
        for (id, bytes) in footprints {
            if let Some(entry) = table.list.get_mut(id) {
                entry.footprint = Some(BrowserFootprint {
                    sample,
                    bytes: *bytes,
                });
            }
        }
    }

    /// Sheds the browsers the ladder names at critical, telling each, and
    /// answers their processes.
    pub(crate) fn shed_at_critical(&self) -> Vec<u32> {
        let table = self.table();
        let candidates: Vec<Candidate> = table
            .list
            .iter()
            .map(|(id, entry)| Candidate {
                id: *id,
                open_pages: entry.usage.open_pages,
                held: entry.usage.held != PageHold::None,
                footprint: entry.footprint.map_or(0, |footprint| footprint.bytes),
                shed: *entry.shed.borrow(),
            })
            .collect();
        ladder::browsers_to_shed(&candidates)
            .into_iter()
            .filter_map(|id| {
                let entry = table.list.get(&id)?;
                entry.shed.send_replace(true);
                Some(entry.process)
            })
            .collect()
    }

    /// The Run `run`'s weight: its browsers' footprint, and whether a
    /// person holds a page of one.
    pub(crate) fn weight(&self, run: u64) -> Weight {
        let table = self.table();
        let of_run = table.list.values().filter(|entry| entry.run == run);
        Weight {
            footprint: of_run
                .clone()
                .map(|entry| entry.footprint.map_or(0, |footprint| footprint.bytes))
                .sum(),
            held_by_person: of_run
                .clone()
                .any(|entry| entry.usage.held == PageHold::Person),
        }
    }
}

impl GovernedBrowser {
    /// Reports how many pages it holds open and whether one is held.
    pub fn report(&self, usage: BrowserUse) {
        let person_changed = {
            let mut table = self.browsers.table();
            if let Some(entry) = table.list.get_mut(&self.id) {
                let was = entry.usage.held == PageHold::Person;
                let now = usage.held == PageHold::Person;
                entry.usage = usage;
                was != now
            } else {
                false
            }
        };
        if person_changed {
            self.browsers
                .person_hold_changes
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
    }

    /// What the browser and its descendants used at the governor's last
    /// sample, in bytes, once measured.
    pub fn footprint(&self) -> Option<u64> {
        self.measured_footprint().map(|footprint| footprint.bytes)
    }

    /// What the browser and its descendants used at the governor's last
    /// sample, paired with that sample's number, once measured.
    pub fn measured_footprint(&self) -> Option<BrowserFootprint> {
        self.browsers
            .table()
            .list
            .get(&self.id)
            .and_then(|entry| entry.footprint)
    }

    /// As [`Self::measured_footprint`], using [`Mutex::lock_on_drop`] so
    /// `Drop` clean-up never double-panics while unwinding (ADR 0148).
    pub fn measured_footprint_on_drop(&self) -> Option<BrowserFootprint> {
        self.browsers
            .table
            .lock_on_drop()?
            .list
            .get(&self.id)
            .and_then(|entry| entry.footprint)
    }

    /// Answers once the governor shed it: the pool closes it when it holds
    /// no open page, and recycles it otherwise. The future holds no borrow
    /// of the browser, so a task may wait on it while the pool keeps it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: a later call answers at once.
    pub fn shed(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut shed = self.shed.clone();
        async move {
            let _ = shed.wait_for(|shed| *shed).await;
        }
    }
}

impl Drop for GovernedBrowser {
    fn drop(&mut self) {
        let was_person = self
            .browsers
            .table
            .lock_on_drop()
            .and_then(|mut table| table.list.remove(&self.id))
            .is_some_and(|entry| entry.usage.held == PageHold::Person);
        if was_person {
            self.browsers
                .person_hold_changes
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_to_back_person_releases_are_never_dropped() {
        goodfetch_test_support::runtime().block_on(async {
            let browsers = Browsers::default();
            let mut rx = browsers.subscribe_person_holds();
            let b1 = browsers.join(1, 1001);
            let b2 = browsers.join(2, 1002);
            b1.report(BrowserUse {
                open_pages: 1,
                held: PageHold::Person,
            });
            b2.report(BrowserUse {
                open_pages: 1,
                held: PageHold::Person,
            });
            let before_release = *rx.borrow_and_update();

            // First release advances generation; simulate receiver busy while
            // second release happens before receiver polls `changed()`.
            b1.report(BrowserUse {
                open_pages: 1,
                held: PageHold::None,
            });
            rx.changed().await.unwrap();
            assert_eq!(*rx.borrow_and_update(), before_release + 1);

            // Second release while receiver is busy (before awaiting `changed()`).
            b2.report(BrowserUse {
                open_pages: 1,
                held: PageHold::None,
            });
            // `changed()` must resolve immediately without losing the wakeup.
            rx.changed().await.unwrap();
            assert_eq!(*rx.borrow_and_update(), before_release + 2);
        });
    }
}
