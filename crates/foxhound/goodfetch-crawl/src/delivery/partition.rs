//! Partition domain handoffs, fencing/draining, and Run-state ask dispatch
//! for a crawl's delivery driver (ADRs 0054 and 0142).

use std::collections::BTreeSet;

use goodfetch_engine::CallError;
use goodfetch_protocol::run::{RUN_BUSY, RunDetails};
use tokio::sync::oneshot;

use super::{Driver, wall_ms};
use crate::partition::{DomainHandoffSnapshot, TransferredCrawlRequest};
use crate::run_state::{Ask, Message, PartitionCommand, PermitAsk, Question, RunState, StateError};

/// Pending fenced domain drain waiting until in-flight requests for every
/// moving domain have ended and settled (ADR 0054).
struct PendingDomainDrain {
    domains: Vec<String>,
    answer: oneshot::Sender<Result<Vec<DomainHandoffSnapshot>, StateError>>,
}

/// Partition handoff state owned by the delivery driver: domains held fenced
/// while waiting for incoming handoffs, and pending outbound domain drains.
#[derive(Default)]
pub(super) struct PartitionHandoffs {
    held_incoming: BTreeSet<String>,
    pending_drains: Vec<PendingDomainDrain>,
}

impl PartitionHandoffs {
    pub(super) fn open(state: &mut RunState, initial_held: Vec<String>) -> Self {
        let mut handoffs = Self::default();
        state.hold_initial_incoming(&initial_held);
        handoffs.held_incoming.extend(initial_held);
        handoffs
    }

    pub(super) fn is_busy(&self) -> bool {
        !self.held_incoming.is_empty() || !self.pending_drains.is_empty()
    }
}

impl Driver {
    pub(super) async fn resolve_ready_drains(&mut self) {
        let mut remaining = Vec::new();
        for drain in std::mem::take(&mut self.handoffs.pending_drains) {
            let ready = drain.domains.iter().all(|d| self.state.domain_idle(d));
            if !ready {
                remaining.push(drain);
                continue;
            }
            // Write the current Run-state batch first before reading/removing
            // moving domain state (2026-11-07 Foxhound refactor amendment,
            // story 45, ADR 0142).
            let result = match self.state.drain_fenced_domains(drain.domains.clone()).await {
                Ok(snapshots) => {
                    // Keep `drain.domains` fenced in `admission` and retained
                    // in `state.kept` until `commit_drained_domain` runs
                    // post-ack (or `rollback_drained_domains` unfences them
                    // on a surviving source after failure, #4475).
                    self.show_counted([]).await;
                    Ok(snapshots)
                }
                Err(error) => {
                    tracing::error!(
                        %error,
                        run_id = %self.run.identity().id(),
                        domains = ?drain.domains,
                        "sealing or exporting moving domains during Partition handoff failed"
                    );
                    Err(error)
                }
            };
            let _ = drain.answer.send(result);
        }
        self.handoffs.pending_drains = remaining;
    }

    /// Answers `ask`, what another task asks of the crawl's Run state. When
    /// the driver waited for its write itself, a seed, a batch of seeds or a
    /// re-admission, it offers their domains' queues the work items the write
    /// added, shows what it changed of the crawl's requests by state, and
    /// answers that the crawl may have new work. A request's Permit, its
    /// admission answers (#2905).
    pub(super) async fn answered(&mut self, ask: Message) -> bool {
        let question = match ask {
            Message::Question(question) => question,
            Message::Permit(PermitAsk { id, key, answer }) => {
                let permit = self
                    .state
                    .permit(&id, &key, self.run.identity().clock().now())
                    .await;
                // The attempt no longer waits for it: its end gives back what
                // was taken.
                let _ = answer.send(permit);
                return false;
            }
            Message::ReleaseLeadPermit { id, key, answer } => {
                self.state.release_lead_permit(&id, &key).await;
                let _ = answer.send(());
                return false;
            }
            Message::Partition(command) => {
                return self.handle_partition_command(command).await;
            }
        };
        let is_seeding = question.is_seeding();
        if is_seeding && let Some(forget_ms) = self.state.forget_after_ms() {
            self.forget_stale_identities(forget_ms).await;
        }
        if !self.state.answer(question).await {
            return false;
        }
        if is_seeding && self.state.forget_after_ms().is_some() {
            self.stamp_unseen_visits("seeding").await;
        }
        self.show_counted([]).await;
        true
    }

    async fn handle_partition_command(&mut self, command: PartitionCommand) -> bool {
        match command {
            PartitionCommand::FenceDomains { domains, answer } => {
                self.state.fence_domains(&domains);
                let _ = answer.send(Ok(()));
                false
            }
            PartitionCommand::FenceAndDrain { domains, answer } => {
                self.state.fence_domains(&domains);
                self.handoffs
                    .pending_drains
                    .push(PendingDomainDrain { domains, answer });
                self.resolve_ready_drains().await;
                true
            }
            PartitionCommand::HoldIncoming { domains, answer } => {
                // Keep admission and invariants fenced on write failure. The
                // publisher must retry until the receiver can also recover
                // these holds after a restart.
                self.handoffs.held_incoming.extend(domains.iter().cloned());
                let result = self.state.hold_incoming_domains(domains).await;
                let _ = answer.send(result);
                false
            }
            PartitionCommand::InstallHandoff { snapshot, answer } => {
                self.install_handoff_command(*snapshot, answer).await
            }
            PartitionCommand::Unfence { domains, answer } => {
                self.unfence_command(&domains, answer).await
            }
            PartitionCommand::ActivateDomain { domain_key, answer } => {
                self.activate_domain_command(&domain_key, answer).await
            }
            PartitionCommand::ClearDrainingOut {
                domain_key,
                preserve_held_incoming,
                answer,
            } => {
                self.clear_draining_out_command(&domain_key, preserve_held_incoming, answer)
                    .await
            }
            PartitionCommand::MarkDrainingOutDurable { domain_key, answer } => {
                let result = self.state.mark_draining_out_durable(&domain_key).await;
                let _ = answer.send(result);
                false
            }
            PartitionCommand::RollbackDrained { domains, answer } => {
                self.rollback_drained_command(&domains, answer).await
            }
            PartitionCommand::CommitDrained {
                domain_key,
                preserve_held_incoming,
                answer,
            } => {
                self.commit_drained_command(&domain_key, preserve_held_incoming, answer)
                    .await
            }
            PartitionCommand::SealAndListDomains { answer } => {
                let result = self.state.seal_and_list_domains().await;
                let _ = answer.send(result);
                false
            }
            PartitionCommand::AdmitForwarded { requests, answer } => {
                self.admit_forwarded_command(requests, answer).await
            }
        }
    }

    async fn unfence_command(
        &mut self,
        domains: &[String],
        answer: oneshot::Sender<Result<(), StateError>>,
    ) -> bool {
        // Installation can purge the whole visible prefix as already seen.
        // Restore its successors while the gate is still fenced.
        if let Err(error) = self
            .state
            .unfence_domains(
                domains,
                wall_ms(self.run.identity()),
                !self.run.is_let_finish(),
            )
            .await
        {
            let _ = answer.send(Err(error));
            return false;
        }
        for d in domains {
            self.handoffs.held_incoming.remove(d);
        }
        let _ = answer.send(Ok(()));
        true
    }

    async fn activate_domain_command(
        &mut self,
        domain_key: &str,
        answer: oneshot::Sender<Result<(), StateError>>,
    ) -> bool {
        if let Err(error) = self
            .state
            .activate_domain(
                domain_key,
                wall_ms(self.run.identity()),
                !self.run.is_let_finish(),
            )
            .await
        {
            let _ = answer.send(Err(error));
            return false;
        }
        self.handoffs.held_incoming.remove(domain_key);
        let _ = answer.send(Ok(()));
        true
    }

    async fn clear_draining_out_command(
        &mut self,
        domain_key: &str,
        preserve_held_incoming: bool,
        answer: oneshot::Sender<Result<(), StateError>>,
    ) -> bool {
        if let Err(error) = self
            .state
            .clear_draining_out_domain(
                domain_key,
                preserve_held_incoming,
                wall_ms(self.run.identity()),
                !self.run.is_let_finish(),
            )
            .await
        {
            let _ = answer.send(Err(error));
            return false;
        }
        if !preserve_held_incoming {
            self.handoffs.held_incoming.remove(domain_key);
        }
        let _ = answer.send(Ok(()));
        !preserve_held_incoming
    }

    async fn rollback_drained_command(
        &mut self,
        domains: &[String],
        answer: oneshot::Sender<Result<(), StateError>>,
    ) -> bool {
        if domains.is_empty() {
            let _ = answer.send(Ok(()));
            return false;
        }
        let unfence_admission: Vec<String> = domains
            .iter()
            .filter(|d| !self.handoffs.held_incoming.contains(*d))
            .cloned()
            .collect();
        let (result, woke) = self
            .state
            .rollback_drained_domains(
                domains,
                &unfence_admission,
                wall_ms(self.run.identity()),
                !self.run.is_let_finish(),
            )
            .await;
        let _ = answer.send(result);
        woke
    }

    async fn commit_drained_command(
        &mut self,
        domain_key: &str,
        preserve_held_incoming: bool,
        answer: oneshot::Sender<Result<(), StateError>>,
    ) -> bool {
        let keep_fenced =
            preserve_held_incoming && self.handoffs.held_incoming.contains(domain_key);
        if let Err(error) = self
            .state
            .commit_drained_domain(domain_key, preserve_held_incoming, keep_fenced)
            .await
        {
            let _ = answer.send(Err(error));
            return false;
        }
        if !preserve_held_incoming {
            self.handoffs.held_incoming.remove(domain_key);
        }
        self.show_counted([]).await;
        let _ = answer.send(Ok(()));
        true
    }

    async fn install_handoff_command(
        &mut self,
        snapshot: DomainHandoffSnapshot,
        answer: oneshot::Sender<Result<usize, StateError>>,
    ) -> bool {
        self.handoffs
            .held_incoming
            .insert(snapshot.domain_key.clone());
        match self.state.install_handoff(snapshot).await {
            Ok(count) => {
                self.show_counted([]).await;
                let _ = answer.send(Ok(count));
            }
            Err(error) => {
                let _ = answer.send(Err(error));
            }
        }
        false
    }

    async fn admit_forwarded_command(
        &mut self,
        requests: Vec<TransferredCrawlRequest>,
        answer: oneshot::Sender<Result<Result<usize, CallError>, StateError>>,
    ) -> bool {
        if requests.is_empty() {
            let _ = answer.send(Ok(Ok(0)));
            return false;
        }
        if let Some(domain) = self.fenced_forwarded_domain(&requests) {
            let run_id = self.run.identity().id().clone();
            let _ = answer.send(Ok(Err(CallError::new(
                &RUN_BUSY,
                format!(
                    "Partition Run `{run_id}` is fencing domain `{domain}` during handoff; retry forwarding once handoff completes."
                ),
                &RunDetails { run_id, path: None },
            ))));
            return false;
        }
        if let Some(forget_ms) = self.state.forget_after_ms() {
            self.forget_stale_identities(forget_ms).await;
        }
        let count = requests.len();
        let (forwarded_tx, forwarded_rx) = oneshot::channel();
        let answered = self
            .state
            .answer(Question::Stored(Box::new(Ask::Forwarded {
                requests,
                answer: forwarded_tx,
            })))
            .await;
        let result = match forwarded_rx.await {
            Ok(Ok(Some(Ok(_)))) => Ok(Ok(count)),
            Ok(Ok(Some(Err(refused)))) => Ok(Err(refused)),
            Ok(Ok(None)) => Ok(Ok(0)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(StateError::Closed),
        };
        let _ = answer.send(result);
        if !answered {
            return false;
        }
        if self.state.forget_after_ms().is_some() {
            self.stamp_unseen_visits("forwarded_requests").await;
        }
        self.show_counted([]).await;
        true
    }

    fn fenced_forwarded_domain(&self, requests: &[TransferredCrawlRequest]) -> Option<String> {
        let invariants = self.state.invariants();
        let keys = self.state.keys();
        requests.iter().find_map(|request| {
            let domain = keys.key(request.url.as_str());
            let is_held = self.handoffs.held_incoming.contains(&domain)
                || invariants.is_held_incoming(&domain);
            let is_draining = invariants.is_draining_out(&domain)
                || self
                    .handoffs
                    .pending_drains
                    .iter()
                    .any(|drain| drain.domains.iter().any(|d| d == &domain));
            (is_held || is_draining).then_some(domain)
        })
    }
}
