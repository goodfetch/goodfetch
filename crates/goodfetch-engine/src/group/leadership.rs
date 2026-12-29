//! Lead Daemon confirmation, promotion, demotion and fencing (ADR 0055): a
//! Daemon configured as Lead Daemon acts as the single writer of the group's
//! shared control state only after it has confirmed its lead epoch with a
//! majority of its last-known Group members (itself included), or an operator
//! has confirmed it with `group lead --confirm`.
//!
//! A promoted Lead Daemon additionally blocks group membership changes
//! (`group.join`, `group.revoke`, `group.leave`) until a strict majority of
//! the previous membership has durably recorded its lead epoch, even when
//! confirmed by hand (`group promote --confirm` or `group lead --confirm`).
//!
//! If any Group member answers with a higher lead epoch, this Lead Daemon
//! is fenced off and refuses both acting and hand confirmation with
//! `lead_epoch_stale`. Every state transition is emitted under
//! [`crate::group::TARGET`] so TLC validates Simulation traces against
//! `test-support/models/lead-epoch/LeadEpoch.tla` (ADR 0060).

use std::collections::BTreeSet;

use goodfetch_protocol::group::{LeadEpoch, LeadEpochStaleDetails};

use super::TARGET;

/// The warning ADR 0055 requires whenever an operator confirms a Lead Daemon
/// by hand without reaching a majority of its last-known Group members.
pub(crate) const OPERATOR_CONFIRM_WARNING: &str = "Confirmed without reaching a majority of last-known Group members: the former Lead Daemon must not restart with its lead configuration.";

/// Why a Lead Daemon cannot perform a single-writer action right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeadRefusal {
    /// This Daemon is not the Lead Daemon.
    NotLead,
    /// It has not yet confirmed its lead epoch with a majority or
    /// `group lead --confirm`.
    Unconfirmed {
        /// The epoch waiting for confirmation.
        lead_epoch: LeadEpoch,
        /// How many last-known Group members (itself included) confirmed it.
        confirmed_by: usize,
        /// How many last-known Group members the group had.
        total_members: usize,
    },
    /// A Group member reported a higher lead epoch, fencing this Lead Daemon.
    Fenced(LeadEpochStaleDetails),
    /// A promoted Lead Daemon cannot change the group's membership until a
    /// strict majority of the previous membership has durably recorded its
    /// lead epoch (ADR 0055).
    MembershipBlocked {
        /// The promoted Lead Daemon's epoch.
        lead_epoch: LeadEpoch,
        /// How many members of the previous membership (itself included) have
        /// durably recorded `lead_epoch`.
        recorded_by: usize,
        /// Size of the previous membership.
        previous_total: usize,
    },
}

/// What one peer exchange with a last-known Group member produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeOutcome {
    /// Still waiting for more Group members to reach a strict majority.
    Pending,
    /// This exchange completed a strict majority, confirming the Lead Daemon.
    Confirmed,
    /// The Group member reported a higher lead epoch, fencing this Lead Daemon.
    Fenced(LeadEpoch),
    /// The Lead Daemon was already confirmed, fenced, or not a Lead Daemon.
    Unchanged,
}

/// Snapshot of a Lead Daemon's confirmation state for `group.lead`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeadSnapshot {
    /// The epoch this Lead Daemon is configured to lead at.
    pub lead_epoch: LeadEpoch,
    /// Whether it has confirmed and may act.
    pub confirmed: bool,
    /// Whether confirmation came from `group lead --confirm`.
    pub confirmed_by_operator: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    NotLead,
    Unconfirmed {
        epoch: LeadEpoch,
        members: BTreeSet<String>,
        confirmed_by: BTreeSet<String>,
        previous_members: BTreeSet<String>,
        previous_recorded: BTreeSet<String>,
        self_fenced: bool,
    },
    Confirmed {
        epoch: LeadEpoch,
        by_operator: bool,
        members: BTreeSet<String>,
        previous_members: BTreeSet<String>,
        previous_recorded: BTreeSet<String>,
    },
    Fenced {
        epoch: LeadEpoch,
        higher: LeadEpoch,
    },
}

/// A Daemon's Lead Daemon confirmation state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leadership {
    self_name: String,
    state: State,
}

impl Leadership {
    /// A Group member that is not configured as Lead Daemon.
    pub fn not_lead(self_name: impl Into<String>) -> Self {
        Self {
            self_name: self_name.into(),
            state: State::NotLead,
        }
    }

    /// A Lead Daemon whose durable store already recorded `higher > epoch`
    /// before this boot: it starts fenced and never acts or confirms at
    /// `epoch`.
    pub fn fenced(self_name: impl Into<String>, epoch: LeadEpoch, higher: LeadEpoch) -> Self {
        Self {
            self_name: self_name.into(),
            state: State::Fenced { epoch, higher },
        }
    }

    /// A Daemon starting as Lead Daemon `self_name` at `epoch` with
    /// `last_known_members` (which always includes `self_name`).
    ///
    /// When `self_name` alone is already a strict majority (a 1-member group,
    /// as right after `group init`), it starts confirmed immediately.
    pub fn starting(
        self_name: impl Into<String>,
        epoch: LeadEpoch,
        last_known_members: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut members: BTreeSet<String> = last_known_members.into_iter().collect();
        members.insert(self_name.clone());
        let mut confirmed_by = BTreeSet::new();
        confirmed_by.insert(self_name.clone());
        let state = if is_majority(confirmed_by.len(), members.len()) {
            tracing::info!(
                target: TARGET,
                transition = "confirm_majority",
                member = %self_name,
                lead_epoch = epoch.get(),
                "the Lead Daemon confirmed its lead epoch as the sole Group member"
            );
            State::Confirmed {
                epoch,
                by_operator: false,
                members,
                previous_members: BTreeSet::new(),
                previous_recorded: BTreeSet::new(),
            }
        } else {
            State::Unconfirmed {
                epoch,
                members,
                confirmed_by,
                previous_members: BTreeSet::new(),
                previous_recorded: BTreeSet::new(),
                self_fenced: false,
            }
        };
        Self { self_name, state }
    }

    /// A Group member promoted to Lead Daemon `self_name` at `epoch` from a
    /// Group backup whose membership was `previous_members` (ADR 0055).
    ///
    /// Emits `promote` under `goodfetch::group`. Membership changes remain
    /// blocked until a strict majority of `previous_members` has durably
    /// recorded `epoch`, even after hand confirmation.
    pub fn promoted(
        self_name: impl Into<String>,
        epoch: LeadEpoch,
        previous_members: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut members: BTreeSet<String> = previous_members.into_iter().collect();
        members.insert(self_name.clone());
        let mut recorded = BTreeSet::new();
        recorded.insert(self_name.clone());
        tracing::info!(
            target: TARGET,
            transition = "promote",
            member = %self_name,
            lead_epoch = epoch.get(),
            "a Group member was promoted to Lead Daemon from a Group backup"
        );
        let state = if is_majority(recorded.len(), members.len()) {
            tracing::info!(
                target: TARGET,
                transition = "confirm_majority",
                member = %self_name,
                lead_epoch = epoch.get(),
                "the promoted Lead Daemon confirmed its lead epoch as the sole Group member"
            );
            State::Confirmed {
                epoch,
                by_operator: false,
                members: members.clone(),
                previous_members: members,
                previous_recorded: recorded,
            }
        } else {
            State::Unconfirmed {
                epoch,
                members: members.clone(),
                confirmed_by: recorded.clone(),
                previous_members: members,
                previous_recorded: recorded,
                self_fenced: false,
            }
        };
        Self { self_name, state }
    }

    /// Restores a promoted Lead Daemon after restart (`peering::resume`)
    /// without emitting a duplicate `promote` trace event (ADR 0055).
    pub(in crate::group) fn resuming_promoted(
        self_name: impl Into<String>,
        epoch: LeadEpoch,
        members: impl IntoIterator<Item = String>,
        previous_members: impl IntoIterator<Item = String>,
        previous_recorded: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut current: BTreeSet<String> = members.into_iter().collect();
        current.insert(self_name.clone());
        let mut previous: BTreeSet<String> = previous_members.into_iter().collect();
        previous.insert(self_name.clone());
        let mut recorded: BTreeSet<String> = previous_recorded
            .into_iter()
            .filter(|member| previous.contains(member))
            .collect();
        recorded.insert(self_name.clone());
        let mut confirmed_by = BTreeSet::new();
        confirmed_by.insert(self_name.clone());
        let state = if is_majority(confirmed_by.len(), current.len()) {
            State::Confirmed {
                epoch,
                by_operator: false,
                members: current,
                previous_members: previous,
                previous_recorded: recorded,
            }
        } else {
            State::Unconfirmed {
                epoch,
                members: current,
                confirmed_by,
                previous_members: previous,
                previous_recorded: recorded,
                self_fenced: false,
            }
        };
        Self { self_name, state }
    }

    /// Members of `previous_members` known to have durably recorded this
    /// promoted Lead Daemon's lead epoch.
    pub(in crate::group) fn previous_recorded(&self) -> BTreeSet<String> {
        match &self.state {
            State::Unconfirmed {
                previous_recorded, ..
            }
            | State::Confirmed {
                previous_recorded, ..
            } => previous_recorded.clone(),
            State::NotLead | State::Fenced { .. } => BTreeSet::new(),
        }
    }

    /// Whether an incoming `group.promotion.notify` at `incoming` supersedes
    /// this Lead Daemon's current leadership state.
    pub(in crate::group) fn is_superseded_by(&self, incoming: LeadEpoch) -> bool {
        match self.state {
            State::Unconfirmed { epoch, .. } | State::Confirmed { epoch, .. } => incoming > epoch,
            State::Fenced { epoch, higher } => incoming > epoch && incoming >= higher,
            State::NotLead => false,
        }
    }

    /// Whether recording a peer exchange `(peer, peer_epoch)` would record
    /// `peer` in `previous_recorded` without mutating state.
    pub(in crate::group) fn would_record_previous_peer(
        &self,
        peer: &str,
        peer_epoch: LeadEpoch,
    ) -> bool {
        match &self.state {
            State::Unconfirmed {
                epoch,
                members,
                previous_members,
                ..
            } => peer_epoch == *epoch && members.contains(peer) && previous_members.contains(peer),
            State::Confirmed {
                epoch,
                previous_members,
                ..
            } => peer_epoch == *epoch && previous_members.contains(peer),
            State::NotLead | State::Fenced { .. } => false,
        }
    }

    /// Whether this promoted Lead Daemon will still need more previous Group
    /// members to record its lead epoch after recording `(peer, peer_epoch)`
    /// (without mutating state).
    pub(in crate::group) fn needs_previous_majority_after_peer(
        &self,
        peer: &str,
        peer_epoch: LeadEpoch,
    ) -> bool {
        match &self.state {
            State::Unconfirmed {
                previous_members,
                previous_recorded,
                ..
            }
            | State::Confirmed {
                previous_members,
                previous_recorded,
                ..
            } => {
                let adds_peer = self.would_record_previous_peer(peer, peer_epoch)
                    && !previous_recorded.contains(peer);
                let next_count = previous_recorded.len() + usize::from(adds_peer);
                !previous_members.is_empty() && !is_majority(next_count, previous_members.len())
            }
            State::NotLead | State::Fenced { .. } => false,
        }
    }

    /// Demotes this Lead Daemon into an ordinary Group member (`group demote`),
    /// emitting `demote` under `goodfetch::group` when it was configured as a
    /// Lead Daemon. Returns `true` if it was a Lead Daemon.
    pub fn demote(&mut self) -> bool {
        let epoch = match self.state {
            State::NotLead => return false,
            State::Unconfirmed { epoch, .. }
            | State::Confirmed { epoch, .. }
            | State::Fenced { epoch, .. } => epoch,
        };
        tracing::info!(
            target: TARGET,
            transition = "demote",
            member = %self.self_name,
            lead_epoch = epoch.get(),
            "the Lead Daemon was demoted into an ordinary Group member"
        );
        self.state = State::NotLead;
        true
    }

    /// Whether this Daemon is a Lead Daemon still waiting for majority
    /// confirmation.
    pub fn is_unconfirmed(&self) -> bool {
        matches!(self.state, State::Unconfirmed { .. })
    }

    /// The lead epoch this Lead Daemon is currently trying to confirm, if
    /// still unconfirmed.
    pub fn unconfirmed_epoch(&self) -> Option<LeadEpoch> {
        match self.state {
            State::Unconfirmed { epoch, .. } => Some(epoch),
            State::NotLead | State::Confirmed { .. } | State::Fenced { .. } => None,
        }
    }

    /// Whether this promoted Lead Daemon still needs more previous Group
    /// members to record its lead epoch before changing membership.
    pub(in crate::group) fn needs_previous_majority(&self) -> bool {
        match &self.state {
            State::Unconfirmed {
                previous_members,
                previous_recorded,
                ..
            }
            | State::Confirmed {
                previous_members,
                previous_recorded,
                ..
            } => {
                !previous_members.is_empty()
                    && !is_majority(previous_recorded.len(), previous_members.len())
            }
            State::NotLead | State::Fenced { .. } => false,
        }
    }

    /// The last-known Group members other than this Lead Daemon that have not
    /// yet confirmed the current lead epoch (or, after hand confirmation of a
    /// promoted Lead Daemon, previous members that have not yet recorded it).
    pub fn unconfirmed_peers(&self) -> Vec<String> {
        match &self.state {
            State::Unconfirmed {
                members,
                confirmed_by,
                ..
            } => members
                .iter()
                .filter(|member| !confirmed_by.contains(*member))
                .cloned()
                .collect(),
            State::Confirmed {
                previous_members,
                previous_recorded,
                ..
            } if !previous_members.is_empty()
                && !is_majority(previous_recorded.len(), previous_members.len()) =>
            {
                previous_members
                    .iter()
                    .filter(|member| !previous_recorded.contains(*member))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Records the lead epoch `peer_epoch` that the Group member `peer`
    /// answered with during confirmation (or on any peer link).
    #[expect(
        clippy::too_many_lines,
        reason = "single leadership state-machine match updating confirmation, fencing, and previous-majority tracking together"
    )]
    pub fn record_peer_exchange(&mut self, peer: &str, peer_epoch: LeadEpoch) -> ExchangeOutcome {
        match &mut self.state {
            State::Unconfirmed {
                epoch,
                members,
                confirmed_by,
                previous_members,
                previous_recorded,
                ..
            } => {
                let current = *epoch;
                if peer_epoch > current {
                    tracing::warn!(
                        target: TARGET,
                        transition = "fence",
                        member = %self.self_name,
                        lead_epoch = current.get(),
                        highest_lead_epoch = peer_epoch.get(),
                        "a Group member reported a higher lead epoch, fencing this Lead Daemon"
                    );
                    self.state = State::Fenced {
                        epoch: current,
                        higher: peer_epoch,
                    };
                    return ExchangeOutcome::Fenced(peer_epoch);
                }
                if peer_epoch == current && members.contains(peer) {
                    let newly_acked = confirmed_by.insert(peer.to_owned());
                    if previous_members.contains(peer) {
                        previous_recorded.insert(peer.to_owned());
                    }
                    if newly_acked {
                        tracing::debug!(
                            target: TARGET,
                            transition = "ack",
                            member = %self.self_name,
                            peer = %peer,
                            lead_epoch = current.get(),
                            "a Group member acknowledged the lead epoch"
                        );
                    }
                    if is_majority(confirmed_by.len(), members.len()) {
                        tracing::info!(
                            target: TARGET,
                            transition = "confirm_majority",
                            member = %self.self_name,
                            lead_epoch = current.get(),
                            "the Lead Daemon confirmed its lead epoch with a majority of its last-known Group members"
                        );
                        let members = std::mem::take(members);
                        let previous_members = std::mem::take(previous_members);
                        let previous_recorded = std::mem::take(previous_recorded);
                        self.state = State::Confirmed {
                            epoch: current,
                            by_operator: false,
                            members,
                            previous_members,
                            previous_recorded,
                        };
                        return ExchangeOutcome::Confirmed;
                    }
                }
                ExchangeOutcome::Pending
            }
            State::Confirmed {
                epoch,
                previous_members,
                previous_recorded,
                ..
            } => {
                let current = *epoch;
                if peer_epoch > current {
                    tracing::warn!(
                        target: TARGET,
                        transition = "fence",
                        member = %self.self_name,
                        lead_epoch = current.get(),
                        highest_lead_epoch = peer_epoch.get(),
                        "a higher lead epoch fenced this Lead Daemon"
                    );
                    self.state = State::Fenced {
                        epoch: current,
                        higher: peer_epoch,
                    };
                    return ExchangeOutcome::Fenced(peer_epoch);
                }
                if peer_epoch == current
                    && previous_members.contains(peer)
                    && previous_recorded.insert(peer.to_owned())
                {
                    tracing::debug!(
                        target: TARGET,
                        transition = "ack",
                        member = %self.self_name,
                        peer = %peer,
                        lead_epoch = current.get(),
                        "a previous Group member recorded the promoted lead epoch"
                    );
                }
                ExchangeOutcome::Unchanged
            }
            State::Fenced { higher, .. } if peer_epoch > *higher => {
                *higher = peer_epoch;
                ExchangeOutcome::Fenced(peer_epoch)
            }
            _ => ExchangeOutcome::Unchanged,
        }
    }

    /// Fences this Lead Daemon when a peer message or local epoch raise shows
    /// `higher` above its lead epoch.
    pub fn fence_if_higher(&mut self, higher: LeadEpoch) {
        let current = match self.state {
            State::Unconfirmed { epoch, .. } | State::Confirmed { epoch, .. } => epoch,
            State::Fenced {
                higher: ref mut kept,
                ..
            } => {
                if higher > *kept {
                    *kept = higher;
                }
                return;
            }
            State::NotLead => return,
        };
        if higher > current {
            tracing::warn!(
                target: TARGET,
                transition = "fence",
                member = %self.self_name,
                lead_epoch = current.get(),
                highest_lead_epoch = higher.get(),
                "a higher lead epoch fenced this Lead Daemon"
            );
            self.state = State::Fenced {
                epoch: current,
                higher,
            };
        }
    }

    /// Confirms this Lead Daemon by hand (`group lead --confirm`), unless it
    /// is not a Lead Daemon or has already been fenced by a higher lead epoch.
    pub fn confirm_by_operator(&mut self) -> Result<LeadSnapshot, LeadRefusal> {
        match &mut self.state {
            State::NotLead => Err(LeadRefusal::NotLead),
            State::Fenced { epoch, higher } => Err(LeadRefusal::Fenced(LeadEpochStaleDetails {
                lead_epoch: *epoch,
                highest_lead_epoch: *higher,
            })),
            State::Confirmed {
                epoch, by_operator, ..
            } => Ok(LeadSnapshot {
                lead_epoch: *epoch,
                confirmed: true,
                confirmed_by_operator: *by_operator,
            }),
            State::Unconfirmed {
                epoch,
                members,
                previous_members,
                previous_recorded,
                ..
            } => {
                let epoch = *epoch;
                let members = std::mem::take(members);
                let previous_members = std::mem::take(previous_members);
                let previous_recorded = std::mem::take(previous_recorded);
                tracing::warn!(
                    target: TARGET,
                    transition = "confirm_operator",
                    member = %self.self_name,
                    lead_epoch = epoch.get(),
                    "an operator confirmed this Lead Daemon without reaching a majority; the former Lead Daemon must not restart with its lead configuration"
                );
                self.state = State::Confirmed {
                    epoch,
                    by_operator: true,
                    members,
                    previous_members,
                    previous_recorded,
                };
                Ok(LeadSnapshot {
                    lead_epoch: epoch,
                    confirmed: true,
                    confirmed_by_operator: true,
                })
            }
        }
    }

    /// Confirms this Lead Daemon's lead epoch from its Kubernetes `StatefulSet`'s
    /// `spec.template` (ADR 0055, issue 247).
    pub(in crate::group) fn confirm_from_kubernetes(
        &mut self,
    ) -> Result<LeadSnapshot, LeadRefusal> {
        match &mut self.state {
            State::NotLead => Err(LeadRefusal::NotLead),
            State::Fenced { epoch, higher } => Err(LeadRefusal::Fenced(LeadEpochStaleDetails {
                lead_epoch: *epoch,
                highest_lead_epoch: *higher,
            })),
            State::Confirmed {
                epoch,
                by_operator,
                previous_members,
                ..
            } => {
                previous_members.clear();
                Ok(LeadSnapshot {
                    lead_epoch: *epoch,
                    confirmed: true,
                    confirmed_by_operator: *by_operator,
                })
            }
            State::Unconfirmed { epoch, members, .. } => {
                let epoch = *epoch;
                let members = std::mem::take(members);
                tracing::info!(
                    target: TARGET,
                    transition = "confirm_kubernetes",
                    member = %self.self_name,
                    lead_epoch = epoch.get(),
                    "confirmed Lead Daemon from Kubernetes StatefulSet spec.template"
                );
                self.state = State::Confirmed {
                    epoch,
                    by_operator: false,
                    members,
                    previous_members: BTreeSet::new(),
                    previous_recorded: BTreeSet::new(),
                };
                Ok(LeadSnapshot {
                    lead_epoch: epoch,
                    confirmed: true,
                    confirmed_by_operator: false,
                })
            }
        }
    }

    /// Stops this Lead Daemon from acting until a fresh Kubernetes
    /// `StatefulSet` confirmation succeeds (ADR 0055, issue 247): called when
    /// the Lead Daemon cannot re-read its `StatefulSet` within the lease period
    /// or when a re-read no longer names it.
    pub(in crate::group) fn self_fence(&mut self, reason: &str) -> bool {
        match &mut self.state {
            State::Confirmed {
                epoch,
                members,
                previous_members,
                previous_recorded,
                ..
            } => {
                let epoch = *epoch;
                let members = std::mem::take(members);
                let previous_members = std::mem::take(previous_members);
                let previous_recorded = std::mem::take(previous_recorded);
                tracing::warn!(
                    target: TARGET,
                    transition = "self_fence",
                    member = %self.self_name,
                    lead_epoch = epoch.get(),
                    reason,
                    "Lead Daemon self-fenced and stopped acting until fresh confirmation"
                );
                self.state = State::Unconfirmed {
                    epoch,
                    members,
                    confirmed_by: BTreeSet::new(),
                    previous_members,
                    previous_recorded,
                    self_fenced: true,
                };
                true
            }
            State::Unconfirmed {
                confirmed_by,
                self_fenced,
                ..
            } if !*self_fenced => {
                *self_fenced = true;
                confirmed_by.clear();
                true
            }
            State::NotLead | State::Unconfirmed { .. } | State::Fenced { .. } => false,
        }
    }

    /// Checks whether this Lead Daemon may accept an incoming
    /// `group.member.re_report` RPC (ADR 0055):
    /// - `writeback_only` requires confirmed leadership (`can_act()`).
    /// - Full re-reports allow a confirmed Lead Daemon, or an unconfirmed
    ///   non-self-fenced promoted Lead Daemon awaiting post-promotion recovery
    ///   or previous-membership confirmation.
    /// - Self-fenced Kubernetes Lead Daemons and unconfirmed non-promoted Lead
    ///   Daemons are rejected with [`LeadRefusal::Unconfirmed`].
    pub(in crate::group) fn can_accept_re_report(
        &self,
        writeback_only: bool,
        awaiting_recovery: bool,
    ) -> Result<LeadEpoch, LeadRefusal> {
        if writeback_only {
            return self.can_act();
        }
        match &self.state {
            State::NotLead => Err(LeadRefusal::NotLead),
            State::Fenced { epoch, higher } => Err(LeadRefusal::Fenced(LeadEpochStaleDetails {
                lead_epoch: *epoch,
                highest_lead_epoch: *higher,
            })),
            State::Confirmed { epoch, .. } => Ok(*epoch),
            State::Unconfirmed {
                epoch,
                members,
                confirmed_by,
                previous_members,
                self_fenced,
                ..
            } => {
                if !*self_fenced && (awaiting_recovery || !previous_members.is_empty()) {
                    Ok(*epoch)
                } else {
                    Err(LeadRefusal::Unconfirmed {
                        lead_epoch: *epoch,
                        confirmed_by: confirmed_by.len(),
                        total_members: members.len(),
                    })
                }
            }
        }
    }

    /// Checks whether this Lead Daemon may perform a single-writer action right
    /// now, returning its confirmed lead epoch or the reason it cannot.
    pub fn can_act(&self) -> Result<LeadEpoch, LeadRefusal> {
        match &self.state {
            State::NotLead => Err(LeadRefusal::NotLead),
            State::Unconfirmed {
                epoch,
                members,
                confirmed_by,
                ..
            } => Err(LeadRefusal::Unconfirmed {
                lead_epoch: *epoch,
                confirmed_by: confirmed_by.len(),
                total_members: members.len(),
            }),
            State::Confirmed { epoch, .. } => Ok(*epoch),
            State::Fenced { epoch, higher } => Err(LeadRefusal::Fenced(LeadEpochStaleDetails {
                lead_epoch: *epoch,
                highest_lead_epoch: *higher,
            })),
        }
    }

    /// Checks whether this Lead Daemon may change the group's membership
    /// (`group.join`, `group.revoke`, `group.leave`): requires both confirmed
    /// leadership and, for a promoted Lead Daemon, that a strict majority of
    /// the previous membership has durably recorded its lead epoch (ADR 0055).
    pub fn can_change_membership(&self) -> Result<LeadEpoch, LeadRefusal> {
        let epoch = self.can_act()?;
        if let State::Confirmed {
            previous_members,
            previous_recorded,
            ..
        } = &self.state
            && !previous_members.is_empty()
            && !is_majority(previous_recorded.len(), previous_members.len())
        {
            return Err(LeadRefusal::MembershipBlocked {
                lead_epoch: epoch,
                recorded_by: previous_recorded.len(),
                previous_total: previous_members.len(),
            });
        }
        Ok(epoch)
    }

    /// Whether this Daemon is currently configured as a Lead Daemon (confirmed,
    /// unconfirmed, or fenced), rather than an ordinary Group member.
    pub fn is_lead(&self) -> bool {
        !matches!(self.state, State::NotLead)
    }

    /// Current status of this Lead Daemon for `group.lead` (without confirming).
    pub fn status(&self) -> Result<LeadSnapshot, LeadRefusal> {
        match &self.state {
            State::NotLead => Err(LeadRefusal::NotLead),
            State::Fenced { epoch, higher } => Err(LeadRefusal::Fenced(LeadEpochStaleDetails {
                lead_epoch: *epoch,
                highest_lead_epoch: *higher,
            })),
            State::Unconfirmed { epoch, .. } => Ok(LeadSnapshot {
                lead_epoch: *epoch,
                confirmed: false,
                confirmed_by_operator: false,
            }),
            State::Confirmed {
                epoch, by_operator, ..
            } => Ok(LeadSnapshot {
                lead_epoch: *epoch,
                confirmed: true,
                confirmed_by_operator: *by_operator,
            }),
        }
    }

    /// Records a newly admitted Group member once confirmed and permitted to
    /// change membership (ADR 0055).
    pub fn on_member_added(&mut self, member: String) {
        if self.can_change_membership().is_err() {
            return;
        }
        if let State::Confirmed {
            epoch,
            ref mut members,
            ..
        } = self.state
        {
            tracing::debug!(
                target: TARGET,
                transition = "add_member",
                member = %self.self_name,
                target = %member,
                lead_epoch = epoch.get(),
                "the Lead Daemon admitted a Group member"
            );
            members.insert(member);
        }
    }

    /// Records a removed Group member once confirmed and permitted to change
    /// membership (ADR 0055).
    pub fn on_member_removed(&mut self, member: &str) {
        if self.can_change_membership().is_err() {
            return;
        }
        if let State::Confirmed {
            epoch,
            ref mut members,
            ..
        } = self.state
        {
            tracing::debug!(
                target: TARGET,
                transition = "remove_member",
                member = %self.self_name,
                target = %member,
                lead_epoch = epoch.get(),
                "the Lead Daemon removed a Group member"
            );
            members.remove(member);
        }
    }
}

/// Strict majority of `total` members: strictly more than half.
fn is_majority(reached: usize, total: usize) -> bool {
    reached.saturating_mul(2) > total
}

#[cfg(test)]
mod tests;
