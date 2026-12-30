//! A page's init scripts (`page.add_init_script`, ADR 0085), which its owner
//! holds (ADR 0146): each is added on the page and on its out-of-process
//! frames, and removed once its call is dropped or once the page's request
//! part, which it belongs to, is replaced. A navigation or a Gesture sent
//! after an init script's call waits until the script is registered, or
//! removed once its call was cancelled ([`InitScripts::settling`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::{AtomicU64, Mutex, MutexGuard, Ordering};

use futures_util::future::join_all;
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::functions::PAGE_ADD_INIT_SCRIPT;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::cdp::{CdpPage, InitScriptId};
use crate::page_children::{Child, ChildKind, OnChild};

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// One page's init scripts, as its calls add and remove them, its
/// out-of-process frames take them and its navigations wait for them.
/// Clones share them.
#[derive(Clone)]
pub(crate) struct InitScripts {
    shared: Arc<Shared>,
}

struct Shared {
    /// The primitives the page takes scripts by.
    cdp: CdpPage,
    /// Whose tasks add and remove them.
    run: RunIdentity,
    /// How many are on their way in or out: a navigation waits for none to
    /// be left, so that one sent after `page.add_init_script` runs the
    /// script, and one sent after its call was cancelled runs without it.
    pending: watch::Sender<usize>,
    /// The Page ID of the request the page serves now, whose calls' scripts
    /// are live (ADR 0146): its request part's one cell, written before
    /// [`InitScripts::replace_request`] takes the live scripts.
    page_id: watch::Receiver<PageId>,
    /// The page's out-of-process frames attached, each until its target
    /// goes.
    frames: Mutex<Frames>,
    /// Monotonic Session-wide count of init-script registrations started on
    /// any page of this Session, used to detect persistent mutators armed
    /// during Step 4 (ADR 0033; #4400).
    registrations: Arc<AtomicU64>,
}

#[derive(Default)]
struct Frames {
    /// The key the next script takes.
    next: u64,
    /// Each live script, by its key.
    live: BTreeMap<u64, Live>,
    /// The page's out-of-process frames attached, each until its target
    /// goes.
    iframes: Vec<(CdpPage, CancellationToken)>,
}

/// A live script: its ID on the page's own session, its source, and where
/// each iframe holds it.
struct Live {
    script: InitScriptId,
    source: String,
    held: Vec<(CdpPage, InitScriptId)>,
}

impl InitScripts {
    /// The init scripts of the page `cdp` reaches, serving the request
    /// whose Page ID `page_id` holds, none yet, added and removed by tasks
    /// of `run`, recording every started registration on the shared
    /// Session-wide `registrations` counter (ADR 0033; #4400).
    pub(crate) fn new_with_counter(
        cdp: CdpPage,
        run: RunIdentity,
        page_id: watch::Receiver<PageId>,
        registrations: Arc<AtomicU64>,
    ) -> Self {
        let state_owner = run.owner().state_owner();
        Self {
            shared: Arc::new(Shared {
                cdp,
                run,
                pending: watch::Sender::new(0),
                page_id,
                frames: Mutex::owned(Frames::default(), state_owner),
                registrations,
            }),
        }
    }

    /// What the init scripts do with each of the page's out-of-process
    /// frames, which `page_children::follow` hands over: each live script
    /// is added on it before it runs.
    pub(crate) fn frames(&self) -> OnChild {
        let scripts = self.clone();
        Arc::new(move |child: &Child| {
            let frame = (child.kind == ChildKind::Frame).then(|| {
                (
                    scripts.clone(),
                    scripts.shared.cdp.child(&child.session),
                    child.gone.clone(),
                )
            });
            Box::pin(async move {
                if let Some((scripts, cdp, gone)) = frame {
                    scripts.attached(cdp, gone).await;
                }
                true
            })
        })
    }

    /// Counts one script on its way, until the answer is dropped.
    pub(crate) fn begin(&self) -> Pending {
        self.shared.pending.send_modify(|pending| *pending += 1);
        Pending {
            scripts: self.clone(),
        }
    }

    /// The wait until no script is on its way in or out; none while none
    /// is.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) fn settling(&self) -> Option<impl Future<Output = ()> + Send + use<>> {
        let mut pending = self.shared.pending.subscribe();
        let on_their_way = *pending.borrow_and_update() > 0;
        on_their_way.then_some(async move {
            let _ = pending.wait_for(|pending| *pending == 0).await;
        })
    }

    /// Registers the script `source` for the request `page_id`, `pending`
    /// until it is: on a task of the Run's, so a call dropped meanwhile
    /// never leaves the script registered, as its registration, answered
    /// to no one, is removed there, counted before `pending` goes; and one
    /// whose request was replaced meanwhile is removed there too. Never
    /// answers when the Run ends under it.
    ///
    /// # Errors
    ///
    /// The code of `page.add_init_script` when the page cannot take it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future removes the script.
    pub(crate) fn register(
        &self,
        source: String,
        pending: Pending,
        page_id: &PageId,
    ) -> impl Future<Output = Result<Registered, CallError>> + Send + use<> {
        self.shared.registrations.fetch_add(1, Ordering::AcqRel);
        let (answer, answered) = oneshot::channel::<Result<Registered, CallError>>();
        let (scripts, page_id) = (self.clone(), page_id.clone());
        let stopping = self.shared.run.owner().child_token();
        self.shared.run.spawn(async move {
            let registered = tokio::select! {
                biased;
                () = stopping.cancelled() => {
                    drop(pending);
                    return;
                }
                registered = async {
                    let script = scripts
                        .shared
                        .cdp
                        .add_init_script(source.clone(), PAGE_ADD_INIT_SCRIPT.name)
                        .await?;
                    // The page's out-of-process iframes take it too.
                    let key = scripts.add(script, source, &page_id).await;
                    Ok::<_, CallError>(Registered {
                        scripts,
                        key,
                        page_id,
                    })
                } => registered,
            };
            drop(answer.send(registered));
            drop(pending);
        });
        async move {
            match answered.await {
                Ok(registered) => registered,
                // The Run ended under it: its ending answers.
                Err(_) => std::future::pending().await,
            }
        }
    }

    /// The page's request part was replaced (ADR 0146), its Page ID
    /// written first: the earlier request's scripts are removed, counted on
    /// their way out, so that a navigation of the next request runs without
    /// them. A script whose call [`Self::add`] makes live under `frames`
    /// either is taken out here, or sees the next request's ID there and is
    /// removed instead.
    pub(crate) fn replace_request(&self) {
        let earlier = std::mem::take(&mut lock(&self.shared.frames).live);
        if earlier.is_empty() {
            return;
        }
        let leaving = self.begin();
        let scripts = self.clone();
        let stopping = self.shared.run.owner().child_token();
        self.shared.run.spawn(async move {
            tokio::select! {
                biased;
                () = stopping.cancelled() => {}
                _ = join_all(earlier.into_values().map(|live| scripts.removed(live))) => {}
            }
            drop(leaving);
        });
    }

    /// Removes every init script armed during the request from the page and
    /// from every attached out-of-process iframe, returning `false` if any
    /// removal command failed so release closes the page (ADR 0143; #2182).
    pub(crate) async fn remove_for_release(&self) -> bool {
        let earlier = std::mem::take(&mut lock(&self.shared.frames).live);
        if earlier.is_empty() {
            return true;
        }
        let leaving = self.begin();
        let results = join_all(earlier.into_values().map(|live| self.try_removed(live))).await;
        drop(leaving);
        results.into_iter().all(std::convert::identity)
    }

    /// Removes the script `live` from the page and from every iframe that
    /// holds it, returning `true` only if every removal command succeeded.
    async fn try_removed(&self, live: Live) -> bool {
        let mut ok = self
            .shared
            .cdp
            .try_remove_init_script(live.script)
            .await
            .is_ok();
        for (cdp, script) in live.held {
            if cdp.try_remove_init_script(script).await.is_err() {
                ok = false;
            }
        }
        ok
    }

    /// Adds the live scripts to the frame `cdp` reaches until it is `gone`,
    /// held before it runs.
    async fn attached(&self, cdp: CdpPage, gone: CancellationToken) {
        let sources: Vec<(u64, String)> = {
            let mut frames = lock(&self.shared.frames);
            frames.iframes.retain(|(_, gone)| !gone.is_cancelled());
            frames.iframes.push((cdp.clone(), gone));
            frames
                .live
                .iter()
                .map(|(key, live)| (*key, live.source.clone()))
                .collect()
        };
        for (key, source) in sources {
            self.hold(key, &cdp, source).await;
        }
    }

    /// Makes live `script`, whose source is `source`, now registered on the
    /// page's own session for the request `page_id`, and adds it to the
    /// page's iframes, those attached now and later; answers its key. One
    /// whose request was replaced meanwhile is removed instead: none.
    async fn add(&self, script: InitScriptId, source: String, page_id: &PageId) -> Option<u64> {
        let live = {
            let mut frames = lock(&self.shared.frames);
            (*self.shared.page_id.borrow() == *page_id).then(|| {
                let key = frames.next;
                frames.next += 1;
                frames.live.insert(
                    key,
                    Live {
                        script: script.clone(),
                        source: source.clone(),
                        held: Vec::new(),
                    },
                );
                frames.iframes.retain(|(_, gone)| !gone.is_cancelled());
                let iframes: Vec<CdpPage> =
                    frames.iframes.iter().map(|(cdp, _)| cdp.clone()).collect();
                (key, iframes)
            })
        };
        let Some((key, iframes)) = live else {
            self.shared.cdp.remove_init_script(script).await;
            return None;
        };
        for cdp in iframes {
            self.hold(key, &cdp, source.clone()).await;
        }
        Some(key)
    }

    /// Adds the script `key`, whose source is `source`, on the iframe `cdp`
    /// reaches, unless it was removed meanwhile.
    async fn hold(&self, key: u64, cdp: &CdpPage, source: String) {
        let script = match cdp.add_init_script(source, PAGE_ADD_INIT_SCRIPT.name).await {
            Ok(script) => script,
            Err(error) => {
                tracing::debug!(%error, "an out-of-process iframe went before it took an init script");
                return;
            }
        };
        let kept = match lock(&self.shared.frames).live.get_mut(&key) {
            Some(live) => {
                live.held.push((cdp.clone(), script.clone()));
                true
            }
            None => false,
        };
        if !kept {
            cdp.remove_init_script(script).await;
        }
    }

    /// Removes the script `live`, no longer live, from the page and from
    /// every iframe that holds it.
    async fn removed(&self, live: Live) {
        self.shared.cdp.remove_init_script(live.script).await;
        for (cdp, script) in live.held {
            cdp.remove_init_script(script).await;
        }
    }
}

/// One init script on its way in or out of its page.
pub(crate) struct Pending {
    scripts: InitScripts,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.scripts
            .shared
            .pending
            .send_modify(|pending| *pending = pending.saturating_sub(1));
    }
}

/// An init script registered on its page for a request, removed once
/// dropped unless its page ended or its request was replaced, which removed
/// it: the removal is counted on its way out, so a navigation sent after
/// the drop runs without the script.
pub(crate) struct Registered {
    scripts: InitScripts,
    /// Its key among its page's live scripts; none once nothing is left to
    /// remove.
    key: Option<u64>,
    /// The request it was registered for.
    page_id: PageId,
}

impl Registered {
    /// Keeps the script, whose page ended with it: nothing is left to
    /// remove.
    pub(crate) fn ended(mut self) {
        self.key = None;
    }

    /// The wait until the request it was registered for was replaced, which
    /// removed it; at once when it was before its registration.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) fn request_ended(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut page_id = self.scripts.shared.page_id.clone();
        let own = self.page_id.clone();
        async move {
            if page_id.wait_for(|now| *now != own).await.is_err() {
                // The request part went with its page, whose end answers.
                std::future::pending::<()>().await;
            }
        }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let Some(mut frames) = self.scripts.shared.frames.lock_on_drop() else {
            return;
        };
        let Some(live) = frames.live.remove(&key) else {
            return;
        };
        drop(frames);
        let leaving = self.scripts.begin();
        let scripts = self.scripts.clone();
        self.scripts.shared.run.spawn(async move {
            scripts.removed(live).await;
            drop(leaving);
        });
    }
}

#[cfg(test)]
mod tests;
