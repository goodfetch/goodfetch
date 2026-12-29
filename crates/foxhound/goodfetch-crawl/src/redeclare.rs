//! The Datasets, the Labels and the code-free crawl a start under the
//! ID of a Run declares when no crawl of this engine works that Run (ADRs
//! 0102 and 0103): the start checked the Datasets against those the Run
//! began with, and the Labels against its pending requests, and all are
//! kept until the Run resumes here, when they are recorded in its run file
//! in one write before any work, so the Records committed from then on are
//! read by the new extraction or declaration, checked against the schema
//! generated from it, and keep its hash, each enqueue is checked against
//! the new Labels,
//! a new one accepted, and each Label works under its new declaration,
//! here and in an engine that reopens the Run (#2825). Its Hooks in code
//! are kept beside them and handed to the resumed delivery, their names,
//! stages and scopes recorded in the same write, never their code (ADR
//! 0104 and its note of #2912). A start under the ID of a crawl this engine
//! works changes none of its declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_dataset::Datasets;
use goodfetch_engine::CallContext;
use goodfetch_engine::run_state::RunState;
use goodfetch_frontier::payload::PayloadRules;
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::run::RunId;

use crate::code_free::CodeFreeCrawl;
use crate::serving::Crawls;
use crate::{code_free, hooks, labels};

/// Unique monotonic token identifying one staged or driver-bound resume
/// activation so competing `crawl.start` / retry callers never overwrite,
/// cancel, record, or restore one another's declarations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ActivationToken(u64);

/// What a start under the ID of a Run declared: its Datasets, its Labels,
/// as declared and as the rules its Payloads are checked by, the
/// extraction or declaration of a code-free crawl, none for one its
/// program handles, its Hooks in code, and its Run-layer Sink names.
struct Declared {
    datasets: Datasets,
    labels: BTreeMap<String, LabelDeclaration>,
    payloads: PayloadRules,
    crawl: Option<CodeFreeCrawl>,
    hooks: Vec<CrawlHookDeclaration>,
    own_sinks: BTreeSet<String>,
}

/// The declarations a start under the ID of a Run checked, kept for its
/// resume: its Datasets, its Labels as declared, their Payload rules, and
/// the extraction or declaration of a code-free crawl.
pub(crate) type Kept = (
    Datasets,
    BTreeMap<String, LabelDeclaration>,
    PayloadRules,
    Option<CodeFreeCrawl>,
);

struct StagedEntry {
    run_id: RunId,
    declared: Option<Declared>,
    own_sinks: BTreeSet<String>,
}

struct CallTokenBinding {
    run_id: RunId,
    call: CallContext,
    token: ActivationToken,
}

#[derive(Default)]
struct State {
    /// Kept by `crawl.start` on an ended crawl, available to be claimed by at
    /// most one `run.retry_failed` / `batch.retry` reopen.
    kept: BTreeMap<RunId, Declared>,
    /// Staged by an in-flight `crawl.start` resume or retry reopen, keyed by
    /// unique [`ActivationToken`] so concurrent callers never overwrite one
    /// another.
    delivering: BTreeMap<ActivationToken, StagedEntry>,
    /// Associates an in-flight RPC call (`run_id`, `CallContext`) with its
    /// staged [`ActivationToken`] so `.with_driver` binds the winning
    /// activation synchronously during exclusive `Resumed::New` launch.
    call_tokens: Vec<CallTokenBinding>,
    /// Synchronously bound to a spawned resumed driver, waiting for
    /// `drive_resumed_crawl` to inspect effective Datasets and `own_sinks`,
    /// commit via [`Redeclared::record`], or restore via
    /// [`Redeclared::restore_delivering`].
    bound: BTreeMap<ActivationToken, StagedEntry>,
    /// Monotonic generator for [`ActivationToken`].
    next_token: u64,
}

/// The declarations kept for each Run until it resumes.
#[derive(Clone, Default)]
pub(crate) struct Redeclared(Arc<Mutex<State>>);

/// An atomic claim on a Run's kept declarations, held while `run.retry_failed`
/// or `batch.retry` attempts to reopen the Run (#3542).
///
/// Calling [`Self::deliver`] hands the declarations to the reopened Run's
/// driver under a fresh [`ActivationToken`]; calling [`Self::restore`] (or
/// dropping the claim if cancelled before delivery) puts them back unless a
/// newer `crawl.start` already replaced them.
pub(crate) struct Claim {
    redeclared: Redeclared,
    run_id: RunId,
    declared: Option<Declared>,
}

impl Claim {
    /// The Labels kept in this claimed declaration, if not yet delivered or restored.
    pub(crate) fn labels(&self) -> Option<&BTreeMap<String, LabelDeclaration>> {
        self.declared.as_ref().map(|declared| &declared.labels)
    }

    /// Stages the claimed declarations (merging any Run-layer Sink names
    /// supplied by the reopen call) under a fresh [`ActivationToken`] for the
    /// driver about to be spawned for this Run.
    pub(crate) fn deliver(mut self, extra_own_sinks: BTreeSet<String>) -> Option<PendingDelivery> {
        let mut declared = self.declared.take()?;
        declared.own_sinks.extend(extra_own_sinks);
        let own_sinks = declared.own_sinks.clone();
        let mut state = self.redeclared.lock();
        state.next_token += 1;
        let token = ActivationToken(state.next_token);
        state.delivering.insert(
            token,
            StagedEntry {
                run_id: self.run_id.clone(),
                declared: Some(declared),
                own_sinks,
            },
        );
        Some(PendingDelivery {
            redeclared: self.redeclared.clone(),
            run_id: self.run_id.clone(),
            token,
            active: true,
        })
    }

    /// Returns the claimed declarations to `kept` after a reopen that did not
    /// start a driver, without overwriting declarations kept by a newer start.
    pub(crate) fn restore(mut self) {
        if let Some(declared) = self.declared.take() {
            self.redeclared
                .lock()
                .kept
                .entry(self.run_id.clone())
                .or_insert(declared);
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(declared) = self.declared.take()
            && let Some(mut state) = self.redeclared.0.lock_on_drop()
        {
            state.kept.entry(self.run_id.clone()).or_insert(declared);
        }
    }
}

/// Declarations staged in `delivering` under one [`ActivationToken`] while
/// `crawl.start` or a retry reopen attempts to activate a Run.
///
/// Calling [`Self::commit`] marks the resume started so the spawned driver
/// owns the bound entry; [`Self::move_to_kept`] moves only this token's entry
/// to `kept` when the Run had already ended; [`Self::cancel`] (or dropping
/// without committing) removes only this token's staged entry and never
/// disturbs another caller or an already-bound driver.
pub(crate) struct PendingDelivery {
    redeclared: Redeclared,
    run_id: RunId,
    token: ActivationToken,
    active: bool,
}

impl PendingDelivery {
    /// Associates this staged entry with the active RPC `call` so
    /// [`Redeclared::bind_for_call`] binds this exact token synchronously when
    /// exclusive `Resumed::New` activation invokes the Crawl driver.
    pub(crate) fn attach_call(&self, call: CallContext) {
        self.redeclared.lock().call_tokens.push(CallTokenBinding {
            run_id: self.run_id.clone(),
            call,
            token: self.token,
        });
    }

    /// Marks the resume as started so the spawned driver owns its bound entry,
    /// cleaning up any leftover call binding or unbound staging entry for this
    /// token only.
    pub(crate) fn commit(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = self.redeclared.lock();
        state
            .call_tokens
            .retain(|binding| binding.token != self.token);
        let _ = state.delivering.remove(&self.token);
    }

    /// Moves only this token's staged declarations to `kept` when the resume
    /// saw the Run had already ended and spawned no driver, without
    /// overwriting a newer start.
    pub(crate) fn move_to_kept(mut self) {
        if let Some(entry) = self.take_staged()
            && let Some(declared) = entry.declared
        {
            self.redeclared
                .lock()
                .kept
                .entry(self.run_id.clone())
                .or_insert(declared);
        }
    }

    /// Removes only this token's staged declarations when the resume failed
    /// before starting a driver, leaving any other caller or bound driver
    /// intact.
    pub(crate) fn cancel(mut self) {
        let _ = self.take_staged();
    }

    fn take_staged(&mut self) -> Option<StagedEntry> {
        if !self.active {
            return None;
        }
        self.active = false;
        let mut state = self.redeclared.lock();
        state
            .call_tokens
            .retain(|binding| binding.token != self.token);
        state.delivering.remove(&self.token)
    }
}

impl Drop for PendingDelivery {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let Some(mut state) = self.redeclared.0.lock_on_drop() else {
            return;
        };
        state
            .call_tokens
            .retain(|binding| binding.token != self.token);
        let _ = state.delivering.remove(&self.token);
    }
}

/// Token-owned declarations synchronously bound to one spawned resumed Crawl
/// driver.
///
/// Dropping before [`Self::record`] or [`Self::restore`] automatically
/// restores only this token's entry so cancelled driver tasks neither leak nor
/// disturb concurrent activations.
pub(crate) struct BoundDelivery {
    redeclared: Redeclared,
    token: ActivationToken,
    active: bool,
}

impl BoundDelivery {
    /// Returns the effective redeclared Dataset names (when redeclared
    /// Datasets are attached) and effective Run-layer Sink names for this
    /// activation.
    pub(crate) fn sink_inputs(&self) -> (Option<BTreeSet<String>>, BTreeSet<String>) {
        self.redeclared.bound_sink_inputs(self.token)
    }

    /// Commits only this activation's bound declarations to `state` and
    /// returns its Hooks in code.
    pub(crate) async fn record(mut self, state: &RunState) -> Vec<CrawlHookDeclaration> {
        self.active = false;
        self.redeclared.record(self.token, state).await
    }

    /// Restores only this activation's bound declarations to `kept` after a
    /// Sink refusal, without overwriting declarations kept by a newer start.
    pub(crate) fn restore(mut self) {
        self.active = false;
        self.redeclared.restore_delivering(self.token);
    }
}

impl Drop for BoundDelivery {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(mut state) = self.redeclared.0.lock_on_drop() {
            restore_bound_entry(&mut state, self.token);
        }
    }
}

fn restore_bound_entry(state: &mut State, token: ActivationToken) {
    if let Some(StagedEntry {
        run_id,
        declared: Some(declared),
        ..
    }) = state.bound.remove(&token)
    {
        state.kept.entry(run_id).or_insert(declared);
    }
}

impl Redeclared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock()
    }

    /// Keeps `datasets`, the Labels `labels` and their Payload rules
    /// `payloads`, its code-free `crawl`, `hooks`, and Run-layer `own_sinks`
    /// for a later `run.retry_failed` / `batch.retry` reopen of the ended Run
    /// `run_id`, in place of any kept before, unless a crawl of `crawls` works
    /// it, and answers whether it kept them.
    pub(crate) async fn keep(
        &self,
        run_id: &RunId,
        (datasets, labels, payloads, crawl): Kept,
        hooks: Vec<CrawlHookDeclaration>,
        own_sinks: BTreeSet<String>,
        crawls: &Crawls,
    ) -> bool {
        let keeps = crawls.live(run_id).await.is_none();
        if keeps {
            self.lock().kept.insert(
                run_id.clone(),
                Declared {
                    datasets,
                    labels,
                    payloads,
                    crawl,
                    hooks,
                    own_sinks,
                },
            );
        }
        keeps
    }

    /// Stages `datasets`, `labels`, `payloads`, `crawl`, `hooks`, and
    /// `own_sinks` under a fresh [`ActivationToken`] for an interrupted Run
    /// `run_id` that `crawl.start` is resuming right now, isolated from
    /// concurrent `crawl.start` callers and `run.retry_failed` claims. Answers
    /// `None` if a crawl of `crawls` already works `run_id`.
    pub(crate) async fn keep_for_resume(
        &self,
        run_id: &RunId,
        (datasets, labels, payloads, crawl): Kept,
        hooks: Vec<CrawlHookDeclaration>,
        own_sinks: BTreeSet<String>,
        crawls: &Crawls,
    ) -> Option<PendingDelivery> {
        if crawls.live(run_id).await.is_some() {
            return None;
        }
        let mut state = self.lock();
        state.next_token += 1;
        let token = ActivationToken(state.next_token);
        state.delivering.insert(
            token,
            StagedEntry {
                run_id: run_id.clone(),
                declared: Some(Declared {
                    datasets,
                    labels,
                    payloads,
                    crawl,
                    hooks,
                    own_sinks: own_sinks.clone(),
                }),
                own_sinks,
            },
        );
        Some(PendingDelivery {
            redeclared: self.clone(),
            run_id: run_id.clone(),
            token,
            active: true,
        })
    }

    /// Stages only Run-layer Sink names (`own_sinks`) under a fresh
    /// [`ActivationToken`] for a retry reopen that has no kept `Declared`
    /// bundle.
    pub(crate) fn stage_own_sinks(
        &self,
        run_id: &RunId,
        own_sinks: BTreeSet<String>,
    ) -> PendingDelivery {
        let mut state = self.lock();
        state.next_token += 1;
        let token = ActivationToken(state.next_token);
        state.delivering.insert(
            token,
            StagedEntry {
                run_id: run_id.clone(),
                declared: None,
                own_sinks,
            },
        );
        PendingDelivery {
            redeclared: self.clone(),
            run_id: run_id.clone(),
            token,
            active: true,
        }
    }

    /// Atomically claims the declarations kept for `run_id` so at most one
    /// concurrent `run.retry_failed` / `batch.retry` reopen can authorize them
    /// (#3542).
    pub(crate) fn claim(&self, run_id: &RunId) -> Option<Claim> {
        let declared = self.lock().kept.remove(run_id)?;
        Some(Claim {
            redeclared: self.clone(),
            run_id: run_id.clone(),
            declared: Some(declared),
        })
    }

    /// Synchronously binds the winning activation's staged entry matching
    /// `(run_id, call)` into a driver-owned [`BoundDelivery`].
    pub(crate) fn bind_for_call(
        &self,
        run_id: &RunId,
        call: &CallContext,
    ) -> Option<BoundDelivery> {
        let mut state = self.lock();
        let index = state
            .call_tokens
            .iter()
            .position(|binding| binding.run_id == *run_id && binding.call.same_call(call))?;
        let token = state.call_tokens.swap_remove(index).token;
        let entry = state.delivering.remove(&token)?;
        state.bound.insert(token, entry);
        Some(BoundDelivery {
            redeclared: self.clone(),
            token,
            active: true,
        })
    }

    /// Reads the effective redeclared Dataset names and Run-layer Sink names
    /// for a driver-bound `token` without consuming it.
    pub(crate) fn bound_sink_inputs(
        &self,
        token: ActivationToken,
    ) -> (Option<BTreeSet<String>>, BTreeSet<String>) {
        let state = self.lock();
        let Some(entry) = state.bound.get(&token) else {
            return (None, BTreeSet::new());
        };
        let datasets = entry.declared.as_ref().map(|declared| {
            declared
                .datasets
                .declarations()
                .iter()
                .map(|declaration| declaration.name.clone())
                .collect()
        });
        (datasets, entry.own_sinks.clone())
    }

    /// Moves only `token`'s unrecorded bound declarations back to `kept` when
    /// a resumed driver exits before calling [`Self::record`] (e.g. its Sinks
    /// were refused), without overwriting declarations kept by a newer start
    /// or disturbing any other activation.
    pub(crate) fn restore_delivering(&self, token: ActivationToken) {
        let mut state = self.lock();
        restore_bound_entry(&mut state, token);
    }

    /// Records the bound declarations for `token`, if any, in its run file
    /// through `state`, and answers the Hooks in code kept with them, none
    /// when nothing was attached. A write that fails is logged: the Run goes
    /// on under the declarations it held.
    pub(crate) async fn record(
        &self,
        token: ActivationToken,
        state: &RunState,
    ) -> Vec<CrawlHookDeclaration> {
        let Some(StagedEntry {
            run_id,
            declared:
                Some(Declared {
                    datasets,
                    labels,
                    payloads,
                    crawl,
                    hooks,
                    own_sinks: _,
                }),
            ..
        }) = self.lock().bound.remove(&token)
        else {
            return Vec::new();
        };
        let recorded = hooks.clone();
        if let Err(error) = state
            .write(move |connection| {
                datasets.record_again(connection)?;
                labels::record_again(connection, &labels)?;
                payloads.record_labels_again(connection)?;
                code_free::record_again(connection, crawl.as_ref())?;
                hooks::record(connection, &recorded)
            })
            .await
        {
            tracing::warn!(%error, run_id = %run_id, "the resumed crawl's Datasets and Labels were not recorded again");
        }
        hooks
    }
}

/// The Sink names explicitly set in the crawl Run's own `settings` map (either
/// nested under `"sinks": { "<name>": ... }` or dotted `"sinks.<name>..."`).
pub(crate) fn run_own_sinks(
    settings: &serde_json::Map<String, serde_json::Value>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Some(sinks) = settings.get("sinks").and_then(serde_json::Value::as_object) {
        names.extend(sinks.keys().cloned());
    }
    for key in settings.keys() {
        if let Some(rest) = key.strip_prefix("sinks.")
            && let Some(name) = rest.split('.').next()
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use goodfetch_dataset::Datasets;
    use goodfetch_engine::run_state::{RunState, RunStateOptions};
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_frontier::payload::PayloadRules;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
    use goodfetch_protocol::foxhound::hook::{CrawlHookDeclaration, CrawlHookStage};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;

    use super::{ActivationToken, BoundDelivery, Kept, PendingDelivery, Redeclared};
    use crate::serving::Crawls;
    use crate::{code_free, hooks, labels};

    impl PendingDelivery {
        fn token(&self) -> ActivationToken {
            self.token
        }
    }

    impl Redeclared {
        fn bind_token(&self, token: ActivationToken) -> Option<BoundDelivery> {
            let mut state = self.lock();
            state.call_tokens.retain(|binding| binding.token != token);
            let entry = state.delivering.remove(&token)?;
            state.bound.insert(token, entry);
            Some(BoundDelivery {
                redeclared: self.clone(),
                token,
                active: true,
            })
        }
    }

    fn empty_kept() -> Kept {
        let labels = BTreeMap::new();
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let payloads = PayloadRules::of(&resolved, &labels).unwrap();
        (Datasets::default(), labels, payloads, None)
    }

    fn kept_with_datasets(names: &[&str]) -> Kept {
        let declarations: Vec<DatasetDeclaration> = names
            .iter()
            .map(|name| DatasetDeclaration {
                name: (*name).to_owned(),
                schema: None,
                key: Vec::new(),
            })
            .collect();
        let datasets = Datasets::declare(&declarations).unwrap();
        let labels = BTreeMap::new();
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let payloads = PayloadRules::of(&resolved, &labels).unwrap();
        (datasets, labels, payloads, None)
    }

    fn sinks(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn hook(name: &str) -> Vec<CrawlHookDeclaration> {
        vec![CrawlHookDeclaration {
            name: name.to_owned(),
            stage: CrawlHookStage::BeforeRecordCommit,
            datasets: None,
            labels: None,
        }]
    }

    fn hook_names(declared: &[CrawlHookDeclaration]) -> Vec<&str> {
        declared.iter().map(|h| h.name.as_str()).collect()
    }

    async fn open_state(env: &TestEnv, name: &str) -> (TaskOwner, RunState) {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = RunState::open(
            env.folder().join(format!("{name}.sqlite")),
            &RunStateOptions::default(),
            vec![
                goodfetch_dataset::TABLES,
                labels::TABLES,
                goodfetch_frontier::payload::TABLES,
                code_free::TABLES,
                hooks::TABLES,
            ],
            1,
            &owner,
        )
        .await
        .unwrap();
        (owner, state)
    }

    #[test]
    fn at_most_one_concurrent_claim_takes_a_starts_kept_declarations() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let (_owner, state) = open_state(&env, "raced").await;
            let redeclared = Redeclared::default();
            let crawls = Crawls::default();
            let run_id = RunId::parse("raced").unwrap();

            assert!(
                redeclared
                    .keep(
                        &run_id,
                        kept_with_datasets(&["items"]),
                        hook("stamp"),
                        sinks(&["run_sink"]),
                        &crawls,
                    )
                    .await
            );
            let first = redeclared.claim(&run_id);
            let second = redeclared.claim(&run_id);

            assert!(first.is_some());
            assert!(second.is_none());

            let pending = first.unwrap().deliver(sinks(&["retry_sink"])).unwrap();
            let token = pending.token();
            let bound = redeclared.bind_token(token).unwrap();
            pending.commit();
            assert_eq!(
                bound.sink_inputs(),
                (Some(sinks(&["items"])), sinks(&["run_sink", "retry_sink"]),)
            );
            assert!(redeclared.claim(&run_id).is_none());
            let recorded = bound.record(&state).await;
            assert_eq!(hook_names(&recorded), ["stamp"]);
            let again = redeclared.record(token, &state).await;
            assert_eq!(hook_names(&again), Vec::<&str>::new());
        });
    }

    #[test]
    fn restoring_a_failed_reopen_preserves_declarations_without_clobbering_a_newer_start() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let (_owner, state) = open_state(&env, "restored").await;
            let redeclared = Redeclared::default();
            let crawls = Crawls::default();
            let run_id = RunId::parse("restored").unwrap();

            redeclared
                .keep(
                    &run_id,
                    empty_kept(),
                    hook("first"),
                    BTreeSet::new(),
                    &crawls,
                )
                .await;
            let claim = redeclared.claim(&run_id).unwrap();
            claim.restore();

            // A subsequent retry can still claim the restored declarations.
            let again = redeclared.claim(&run_id).unwrap();
            // If a newer `crawl.start` arrived before a failed claim restored, the
            // newer start's declarations win.
            redeclared
                .keep(
                    &run_id,
                    empty_kept(),
                    hook("second"),
                    BTreeSet::new(),
                    &crawls,
                )
                .await;
            again.restore();

            let pending = redeclared
                .claim(&run_id)
                .unwrap()
                .deliver(BTreeSet::new())
                .unwrap();
            let bound = redeclared.bind_token(pending.token()).unwrap();
            pending.commit();
            let recorded = bound.record(&state).await;
            assert_eq!(hook_names(&recorded), ["second"]);
        });
    }

    #[test]
    fn dropping_an_unconsumed_claim_restores_its_kept_declarations() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let (_owner, state) = open_state(&env, "dropped-claim").await;
            let redeclared = Redeclared::default();
            let crawls = Crawls::default();
            let run_id = RunId::parse("dropped-claim").unwrap();

            redeclared
                .keep(
                    &run_id,
                    empty_kept(),
                    hook("stamp"),
                    BTreeSet::new(),
                    &crawls,
                )
                .await;
            let claim = redeclared.claim(&run_id).unwrap();
            drop(claim);

            let pending = redeclared
                .claim(&run_id)
                .unwrap()
                .deliver(BTreeSet::new())
                .unwrap();
            let bound = redeclared.bind_token(pending.token()).unwrap();
            pending.commit();
            let recorded = bound.record(&state).await;
            assert_eq!(hook_names(&recorded), ["stamp"]);
        });
    }

    #[test]
    fn keep_for_resume_is_isolated_from_retry_claims_and_cleans_up_on_cancel_drop_or_end() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let (_owner, state) = open_state(&env, "resumed").await;
            let redeclared = Redeclared::default();
            let crawls = Crawls::default();
            let run_id = RunId::parse("resumed").unwrap();

            let pending = redeclared
                .keep_for_resume(
                    &run_id,
                    empty_kept(),
                    hook("cancelled"),
                    BTreeSet::new(),
                    &crawls,
                )
                .await
                .unwrap();
            let cancelled_token = pending.token();
            assert!(redeclared.claim(&run_id).is_none());
            pending.cancel();
            assert!(redeclared.bind_token(cancelled_token).is_none());

            // Dropping an uncommitted delivery also cleans up `delivering`.
            let dropped = redeclared
                .keep_for_resume(
                    &run_id,
                    empty_kept(),
                    hook("dropped"),
                    BTreeSet::new(),
                    &crawls,
                )
                .await
                .unwrap();
            let dropped_token = dropped.token();
            drop(dropped);
            assert!(redeclared.bind_token(dropped_token).is_none());

            // Moving to `kept` when a resume finds the Run already ended lets
            // a later retry claim the declarations without leaking `delivering`.
            let ended = redeclared
                .keep_for_resume(
                    &run_id,
                    kept_with_datasets(&["items"]),
                    hook("ended"),
                    sinks(&["ended_sink"]),
                    &crawls,
                )
                .await
                .unwrap();
            let ended_token = ended.token();
            ended.move_to_kept();
            assert!(redeclared.bind_token(ended_token).is_none());

            let pending = redeclared
                .claim(&run_id)
                .unwrap()
                .deliver(BTreeSet::new())
                .unwrap();
            let first_token = pending.token();
            let bound = redeclared.bind_token(first_token).unwrap();
            pending.commit();
            // A driver that fails before `record` returns only its token's entry to `kept`.
            bound.restore();
            assert_eq!(
                hook_names(&redeclared.record(first_token, &state).await),
                Vec::<&str>::new()
            );

            let pending = redeclared
                .claim(&run_id)
                .unwrap()
                .deliver(BTreeSet::new())
                .unwrap();
            let bound = redeclared.bind_token(pending.token()).unwrap();
            pending.commit();
            assert_eq!(
                bound.sink_inputs(),
                (Some(sinks(&["items"])), sinks(&["ended_sink"]))
            );
            let recorded = bound.record(&state).await;
            assert_eq!(hook_names(&recorded), ["ended"]);
        });
    }

    #[test]
    fn competing_keep_for_resume_entries_do_not_overwrite_or_cancel_each_other() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let (_owner, state) = open_state(&env, "raced-resume").await;
            let redeclared = Redeclared::default();
            let crawls = Crawls::default();
            let run_id = RunId::parse("raced-resume").unwrap();

            let winner = redeclared
                .keep_for_resume(
                    &run_id,
                    kept_with_datasets(&["winner_ds"]),
                    hook("winner"),
                    sinks(&["winner_sink"]),
                    &crawls,
                )
                .await
                .unwrap();
            let loser = redeclared
                .keep_for_resume(
                    &run_id,
                    kept_with_datasets(&["loser_ds"]),
                    hook("loser"),
                    sinks(&["loser_sink"]),
                    &crawls,
                )
                .await
                .unwrap();

            // Loser cancels before winner binds; winner's token stays intact.
            loser.cancel();
            let bound_winner = redeclared.bind_token(winner.token()).unwrap();
            winner.commit();
            assert_eq!(
                bound_winner.sink_inputs(),
                (Some(sinks(&["winner_ds"])), sinks(&["winner_sink"]))
            );

            // A second competing loser staging and cancelling AFTER winner bound
            // still cannot disturb winner's bound entry.
            let late_loser = redeclared
                .keep_for_resume(
                    &run_id,
                    kept_with_datasets(&["late_ds"]),
                    hook("late"),
                    sinks(&["late_sink"]),
                    &crawls,
                )
                .await
                .unwrap();
            late_loser.cancel();

            let recorded = bound_winner.record(&state).await;
            assert_eq!(hook_names(&recorded), ["winner"]);
        });
    }
}
