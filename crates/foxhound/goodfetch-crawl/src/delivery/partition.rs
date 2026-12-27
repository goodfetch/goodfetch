//! Partition domain handoffs, fencing/draining, and Run-state ask dispatch
//! for a crawl's delivery loop (ADRs 0054 and 0142).

use std::collections::BTreeSet;

use goodfetch_engine::CallError;
use goodfetch_engine::admission::Admission;
use goodfetch_protocol::foxhound::frontier::Seed;
use goodfetch_protocol::run::{RUN_BUSY, RunDetails};
use tokio::sync::oneshot;

use super::continuous::{forget_stale_identities, stamp_unseen_visits};
use super::{DeliveryState, fill, show_counted};
use crate::crawl_run::CrawlRun;
use crate::partition::DomainHandoffSnapshot;
use crate::progress::SharedInFlight;
use crate::run_state::{Ask, Message, PartitionCommand, PermitAsk, Question, RunState, StateError};

/// Pending fenced domain drain waiting until in-flight requests for every
/// moving domain have ended and settled (ADR 0054).
struct PendingDomainDrain {
    domains: Vec<String>,
    answer: oneshot::Sender<Result<Vec<DomainHandoffSnapshot>, StateError>>,
}

/// Partition handoff state owned by the delivery loop: domains held fenced
/// while waiting for incoming handoffs, and pending outbound domain drains.
#[derive(Default)]
pub(super) struct PartitionHandoffs {
    held_incoming: BTreeSet<String>,
    pending_drains: Vec<PendingDomainDrain>,
}

impl PartitionHandoffs {
    pub(super) fn open(admission: &mut Admission, initial_held: Vec<String>) -> Self {
        let mut handoffs = Self::default();
        for domain in initial_held {
            admission.fence_key(&domain);
            handoffs.held_incoming.insert(domain);
        }
        handoffs
    }

    pub(super) fn is_busy(&self) -> bool {
        !self.held_incoming.is_empty() || !self.pending_drains.is_empty()
    }

    pub(super) async fn resolve_ready_drains(
        &mut self,
        run: &CrawlRun,
        admission: &mut Admission,
        state: &mut RunState,
        in_flight: &SharedInFlight,
    ) {
        let mut remaining = Vec::new();
        for drain in std::mem::take(&mut self.pending_drains) {
            let ready = drain
                .domains
                .iter()
                .all(|d| admission.in_flight(d) == 0 && !state.has_undrawn_for(d));
            if !ready {
                remaining.push(drain);
                continue;
            }
            // Write the current Run-state batch first before reading/removing
            // moving domain state (2026-11-07 Foxhound refactor amendment,
            // story 45, ADR 0142).
            let result = match state.seal().await {
                Ok(()) => match state.export_and_remove_domains(drain.domains.clone()).await {
                    Ok((snapshots, tally)) => {
                        // Keep `drain.domains` fenced in `admission` and retained
                        // in `state.kept` until `commit_drained_domain` runs
                        // post-ack (or `rollback_drained_domains` unfences them
                        // on a surviving source after failure, #4475).
                        state.replace_tally(tally);
                        show_counted(run, state, in_flight, []).await;
                        Ok(snapshots)
                    }
                    Err(error) => {
                        tracing::error!(
                            %error,
                            run_id = %run.identity().id(),
                            domains = ?drain.domains,
                            "exporting moving domains during Partition handoff failed"
                        );
                        for d in &drain.domains {
                            admission.unfence_key(d);
                        }
                        Err(error)
                    }
                },
                Err(error) => {
                    tracing::error!(
                        %error,
                        run_id = %run.identity().id(),
                        domains = ?drain.domains,
                        "sealing Run state before Partition handoff failed"
                    );
                    for d in &drain.domains {
                        admission.unfence_key(d);
                    }
                    Err(error)
                }
            };
            let _ = drain.answer.send(result);
        }
        self.pending_drains = remaining;
    }
}

/// Answers `ask`, what another task asks of the crawl's Run state. When
/// the loop waited for its write itself, a seed, a batch of seeds or a
/// re-admission, it offers their domains' queues the work items the write
/// added, shows what it changed of the crawl's requests by state, with
/// the requests `in_flight`, and answers that the crawl may have new work.
/// A request's Permit, its admission answers (#2905).
pub(super) async fn answered(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    ask: Message,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    let question = match ask {
        Message::Question(question) => question,
        Message::Permit(PermitAsk { id, key, answer }) => {
            let permit = admission
                .permit(&id, &key, run.identity().clock().now())
                .await;
            // The attempt no longer waits for it: its end gives back what
            // was taken.
            let _ = answer.send(permit);
            return false;
        }
        Message::ReleaseLeadPermit { id, key, answer } => {
            admission.release_lead_permit(&id, &key).await;
            let _ = answer.send(());
            return false;
        }
        Message::Partition(command) => {
            return handle_partition_command(
                run,
                DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                in_flight,
                command,
            )
            .await;
        }
    };
    let is_seeding = question.is_seeding();
    if is_seeding && let Some(forget_ms) = state.forget_after_ms() {
        forget_stale_identities(run, state, forget_ms).await;
    }
    let Some(added) = state.answer(question).await else {
        return false;
    };
    if is_seeding && state.forget_after_ms().is_some() {
        stamp_unseen_visits(run, "seeding").await;
    }
    for waiting in added {
        state.enqueued(admission.enqueue(waiting));
    }
    show_counted(run, state, in_flight, []).await;
    true
}

async fn handle_partition_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    command: PartitionCommand,
) -> bool {
    match command {
        PartitionCommand::FenceDomains { domains, answer } => {
            for d in &domains {
                delivery.admission.fence_key(d);
            }
            let _ = answer.send(Ok(()));
            false
        }
        PartitionCommand::FenceAndDrain { domains, answer } => {
            for d in &domains {
                delivery.admission.fence_key(d);
            }
            delivery
                .handoffs
                .pending_drains
                .push(PendingDomainDrain { domains, answer });
            delivery
                .handoffs
                .resolve_ready_drains(run, delivery.admission, delivery.state, in_flight)
                .await;
            true
        }
        PartitionCommand::HoldIncoming { domains, answer } => {
            // Keep admission fenced on write failure. The publisher must retry
            // until the receiver can also recover these holds after a restart.
            for domain in &domains {
                delivery.admission.fence_key(domain);
                delivery.handoffs.held_incoming.insert(domain.clone());
            }
            let result = run
                .state()
                .write(move |connection| {
                    crate::partition::mark_held_incoming_domains(
                        connection,
                        domains.iter().map(String::as_str),
                    )
                })
                .await
                .map_err(StateError::from);
            let _ = answer.send(result);
            false
        }
        PartitionCommand::InstallHandoff { snapshot, answer } => {
            install_handoff_command(run, delivery, in_flight, *snapshot, answer).await
        }
        PartitionCommand::Unfence { domains, answer } => {
            // Installation can purge the whole visible prefix as already
            // seen. Restore its successors while the gate is still fenced.
            for key in &domains {
                if let Err(error) = fill(run, delivery.state, delivery.admission, Some(key)).await {
                    let _ = answer.send(Err(error));
                    return false;
                }
            }
            for d in &domains {
                delivery.handoffs.held_incoming.remove(d);
                delivery.admission.unfence_key(d);
            }
            let _ = answer.send(Ok(()));
            true
        }
        PartitionCommand::FinishDrained {
            domain_key,
            preserve_held_incoming,
            answer,
        } => {
            finish_drained_command(
                run,
                delivery,
                in_flight,
                &domain_key,
                preserve_held_incoming,
                answer,
            )
            .await
        }
        PartitionCommand::SealAndListDomains { answer } => {
            let result = match delivery.state.seal().await {
                Ok(()) => delivery.state.distinct_domains().await.map(|persisted| {
                    let mut all: BTreeSet<String> = persisted.into_iter().collect();
                    all.extend(delivery.admission.known_keys());
                    all.extend(delivery.state.undrawn_domains());
                    all.into_iter().collect()
                }),
                Err(error) => Err(error),
            };
            let _ = answer.send(result);
            false
        }
        PartitionCommand::AdmitForwarded { seeds, answer } => {
            admit_forwarded_command(run, delivery, in_flight, seeds, answer).await
        }
    }
}

async fn finish_drained_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    domain_key: &str,
    preserve_held_incoming: bool,
    answer: oneshot::Sender<Result<(), StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    admission.remove_key(domain_key);
    state.remove_domain_pending(domain_key);
    if preserve_held_incoming {
        if handoffs.held_incoming.contains(domain_key) {
            admission.fence_key(domain_key);
        } else {
            admission.unfence_key(domain_key);
        }
    } else {
        handoffs.held_incoming.remove(domain_key);
        admission.unfence_key(domain_key);
    }
    state.apply_drained_tally_deltas();
    show_counted(run, state, in_flight, []).await;
    let _ = answer.send(Ok(()));
    true
}

async fn install_handoff_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    snapshot: crate::partition::DomainHandoffSnapshot,
    answer: oneshot::Sender<Result<usize, StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    let domain_key = snapshot.domain_key.clone();
    admission.fence_key(&domain_key);
    handoffs.held_incoming.insert(domain_key.clone());
    match state.install_domain_handoff(snapshot).await {
        Ok(installed) => {
            let committed = state.commits();
            if !installed.purged_ids.is_empty() {
                for id in &installed.purged_ids {
                    admission.withdraw(&domain_key, id);
                }
                let purged_count = i64::try_from(installed.purged_ids.len()).unwrap_or(i64::MAX);
                state.gone(installed.purged_ids.into_iter().map(|id| (id, committed)));
                state.apply_purged_pending(purged_count);
            }
            let count = installed.added.len();
            state.changed(installed.changed);
            for waiting in state.added(installed.added, committed) {
                state.enqueued(admission.enqueue(waiting));
            }
            show_counted(run, state, in_flight, []).await;
            let _ = answer.send(Ok(count));
        }
        Err(error) => {
            let _ = answer.send(Err(error));
        }
    }
    false
}

async fn admit_forwarded_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    seeds: Vec<Seed>,
    answer: oneshot::Sender<Result<Result<usize, CallError>, StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    if seeds.is_empty() {
        let _ = answer.send(Ok(Ok(0)));
        return false;
    }
    if let Some(domain) = fenced_forwarded_domain(&seeds, state, handoffs) {
        let run_id = run.identity().id().clone();
        let _ = answer.send(Ok(Err(CallError::new(
            &RUN_BUSY,
            format!(
                "Partition Run `{run_id}` is fencing domain `{domain}` during handoff; retry forwarding once handoff completes."
            ),
            &RunDetails { run_id, path: None },
        ))));
        return false;
    }
    if let Some(forget_ms) = state.forget_after_ms() {
        forget_stale_identities(run, state, forget_ms).await;
    }
    let count = seeds.len();
    let (seeds_tx, seeds_rx) = oneshot::channel();
    let added = state
        .answer(Question::Stored(Box::new(Ask::Seeds {
            seeds,
            answer: seeds_tx,
        })))
        .await;
    let result = match seeds_rx.await {
        Ok(Ok(Some(Ok(_)))) => Ok(Ok(count)),
        Ok(Ok(Some(Err(refused)))) => Ok(Err(refused)),
        Ok(Ok(None)) => Ok(Ok(0)),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(StateError::Closed),
    };
    let _ = answer.send(result);
    let Some(added) = added else {
        return false;
    };
    if state.forget_after_ms().is_some() {
        stamp_unseen_visits(run, "forwarded_seeds").await;
    }
    for waiting in added {
        state.enqueued(admission.enqueue(waiting));
    }
    show_counted(run, state, in_flight, []).await;
    true
}

fn fenced_forwarded_domain(
    seeds: &[Seed],
    state: &RunState,
    handoffs: &PartitionHandoffs,
) -> Option<String> {
    let invariants = state.invariants();
    let keys = state.keys();
    seeds.iter().find_map(|seed| {
        let url = match seed {
            Seed::Request(request) => request.url.as_str(),
            Seed::Sitemap(sitemap) => sitemap.sitemap.as_str(),
            Seed::Syndication(syndication) => syndication.syndication.as_str(),
        };
        let domain = keys.key(url);
        let is_held =
            handoffs.held_incoming.contains(&domain) || invariants.is_held_incoming(&domain);
        let is_draining = invariants.is_draining_out(&domain)
            || handoffs
                .pending_drains
                .iter()
                .any(|drain| drain.domains.iter().any(|d| d == &domain));
        (is_held || is_draining).then_some(domain)
    })
}
