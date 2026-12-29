//! Quorum protection and post-promotion control-state recovery (ADR 0055,
//! `## Confirmation across promotion`).
//!
//! A Lead Daemon confirms a protected control-state change (such as webhook
//! registration or revocation, or a keyed start reservation) only once a strict
//! majority of the current Group members (itself included) has durably
//! persisted at least that change's version. After promotion from a Group
//! backup that may predate acknowledged changes, the promoted Lead Daemon
//! suspends disputed actions and blocks new protected writes until a strict
//! majority of the previous membership (itself included, counting both
//! surviving peers and a returning fenced former Lead Daemon) has re-reported
//! its retained control-state snapshots.
//!
//! Because every write quorum and every recovery quorum is a strict majority of
//! the same membership, their intersection is non-empty and monotonic version
//! merging guarantees that every acknowledged change survives promotion.
//!
//! This state machine intentionally emits no `tracing` events under
//! [`crate::group::TARGET`] so `test-support/models/lead-epoch/TraceLeadEpoch.tla`
//! observes only valid lead-epoch transitions.

use std::collections::{BTreeMap, BTreeSet};

/// Post-promotion control-state recovery progress on a promoted Lead Daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryState {
    /// Control state is reconciled (normal startup, single-member promotion,
    /// or a strict majority of the previous membership has re-reported).
    Ready,
    /// Waiting for a strict majority of `previous_members` (self included) to
    /// re-report retained control-state snapshots before lifting
    /// disputed-action suspension or accepting protected writes.
    Pending {
        /// Every Group member in the promoted backup (including the former
        /// Lead Daemon and this promoted member).
        previous_members: BTreeSet<String>,
        /// Members of `previous_members` whose retained control-state snapshots
        /// have already been merged (always includes this promoted member).
        recovered_from: BTreeSet<String>,
    },
}

impl RecoveryState {
    /// Whether post-promotion control-state recovery is complete.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Previous Group members that have not yet re-reported.
    #[must_use]
    pub fn pending_members(&self) -> Vec<String> {
        match self {
            Self::Ready => Vec::new(),
            Self::Pending {
                previous_members,
                recovered_from,
            } => previous_members
                .difference(recovered_from)
                .cloned()
                .collect(),
        }
    }
}

/// Why a protected control-state action or confirmation cannot proceed right
/// now (ADR 0055, `## Confirmation across promotion`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtectionRefusal {
    /// This Daemon is not acting as Lead Daemon; cached authority on a
    /// non-lead Group member alone cannot prove current permission.
    NotLead,
    /// This promoted Lead Daemon has not yet recovered control state from a
    /// strict majority of its previous membership; disputed actions remain
    /// suspended.
    Recovering {
        /// Previous Group members that have not yet re-reported.
        pending_members: Vec<String>,
        /// How many previous members (self included) have re-reported.
        recovered_by: usize,
        /// Total size of the previous membership.
        previous_total: usize,
    },
    /// Too few current Group members have durably persisted `version` of
    /// `store` to survive loss of the Lead Daemon (`acked_by * 2 <= total_members`).
    InsufficientReplication {
        /// The protected control-state store name.
        store: String,
        /// The version awaiting strict-majority durable persistence.
        version: u64,
        /// How many current Group members (self included) durably hold at
        /// least `version`.
        acked_by: usize,
        /// Total number of current Group members.
        total_members: usize,
    },
}

/// Pure quorum-protection and post-promotion recovery state machine for
/// replicated control-state stores (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlProtection {
    self_name: String,
    is_lead: bool,
    members: BTreeSet<String>,
    recovery: RecoveryState,
    durable: BTreeMap<String, BTreeMap<String, u64>>,
}

impl ControlProtection {
    /// A Group member that is not the Lead Daemon: cached authority alone can
    /// never satisfy [`Self::require_action_allowed`] or confirm protected
    /// writes.
    #[must_use]
    pub fn not_lead(self_name: impl Into<String>) -> Self {
        Self {
            self_name: self_name.into(),
            is_lead: false,
            members: BTreeSet::new(),
            recovery: RecoveryState::Ready,
            durable: BTreeMap::new(),
        }
    }

    /// A Daemon starting as Lead Daemon `self_name` (non-promoted startup or
    /// `group init`) with current membership `members` (always including
    /// `self_name`).
    #[must_use]
    pub fn starting(
        self_name: impl Into<String>,
        members: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut current: BTreeSet<String> = members.into_iter().collect();
        current.insert(self_name.clone());
        Self {
            self_name,
            is_lead: true,
            members: current,
            recovery: RecoveryState::Ready,
            durable: BTreeMap::new(),
        }
    }

    /// A Group member promoted to Lead Daemon `self_name` from a Group backup
    /// whose membership was `previous_members` (ALL `backup.members`,
    /// including the former Lead Daemon and `self_name`).
    ///
    /// Starts in [`RecoveryState::Ready`] only when `self_name` alone is
    /// already a strict majority (`previous_members.len() <= 1`); otherwise
    /// starts in [`RecoveryState::Pending`] until a strict majority of
    /// `previous_members` has re-reported. Neither hand `--confirm` nor
    /// Kubernetes confirmation bypasses recovery.
    #[must_use]
    pub fn promoted(
        self_name: impl Into<String>,
        previous_members: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut previous: BTreeSet<String> = previous_members.into_iter().collect();
        previous.insert(self_name.clone());
        let mut recovered_from = BTreeSet::new();
        recovered_from.insert(self_name.clone());
        let recovery = if is_majority(recovered_from.len(), previous.len()) {
            RecoveryState::Ready
        } else {
            RecoveryState::Pending {
                previous_members: previous.clone(),
                recovered_from,
            }
        };
        Self {
            self_name,
            is_lead: true,
            members: previous,
            recovery,
            durable: BTreeMap::new(),
        }
    }

    /// Restores a promoted Lead Daemon's control-protection state after
    /// restart (`peering::resume`) from persisted `promotion_recovery` state
    /// (ADR 0055).
    #[must_use]
    pub(in crate::group) fn resuming_promoted(
        self_name: impl Into<String>,
        members: impl IntoIterator<Item = String>,
        previous_members: impl IntoIterator<Item = String>,
        recovered_from: impl IntoIterator<Item = String>,
    ) -> Self {
        let self_name = self_name.into();
        let mut current: BTreeSet<String> = members.into_iter().collect();
        current.insert(self_name.clone());
        let mut previous: BTreeSet<String> = previous_members.into_iter().collect();
        previous.insert(self_name.clone());
        let mut recovered: BTreeSet<String> = recovered_from
            .into_iter()
            .filter(|member| previous.contains(member))
            .collect();
        recovered.insert(self_name.clone());
        let recovery = if is_majority(recovered.len(), previous.len()) {
            RecoveryState::Ready
        } else {
            RecoveryState::Pending {
                previous_members: previous,
                recovered_from: recovered,
            }
        };
        Self {
            self_name,
            is_lead: true,
            members: current,
            recovery,
            durable: BTreeMap::new(),
        }
    }

    /// Returns `Some((previous_members, recovered_from))` while post-promotion
    /// control-state recovery is still pending, or `None` once ready.
    #[must_use]
    pub(in crate::group) fn recovery_progress(
        &self,
    ) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
        match &self.recovery {
            RecoveryState::Ready => None,
            RecoveryState::Pending {
                previous_members,
                recovered_from,
            } => Some((previous_members.clone(), recovered_from.clone())),
        }
    }

    /// Whether recording `member` as recovered will transition recovery from
    /// [`RecoveryState::Pending`] to [`RecoveryState::Ready`].
    #[must_use]
    pub(in crate::group) fn would_complete_recovery(&self, member: &str) -> bool {
        match &self.recovery {
            RecoveryState::Ready => false,
            RecoveryState::Pending {
                previous_members,
                recovered_from,
            } => {
                let next_count =
                    if previous_members.contains(member) && !recovered_from.contains(member) {
                        recovered_from.len() + 1
                    } else {
                        recovered_from.len()
                    };
                is_majority(next_count, previous_members.len())
            }
        }
    }

    /// Transitions this state machine to a non-lead Group member, clearing
    /// write-protection quorums and recovery tracking.
    pub fn demote(&mut self) {
        self.is_lead = false;
        self.members.clear();
        self.recovery = RecoveryState::Ready;
        self.durable.clear();
    }

    /// Whether this Daemon currently tracks Lead Daemon control protection.
    #[must_use]
    pub fn is_lead(&self) -> bool {
        self.is_lead
    }

    /// Whether post-promotion recovery is complete (`RecoveryState::Ready`).
    #[must_use]
    pub fn is_reconciled(&self) -> bool {
        self.recovery.is_ready()
    }

    /// Current post-promotion recovery state.
    #[must_use]
    pub fn recovery_state(&self) -> &RecoveryState {
        &self.recovery
    }

    /// Current Group members counted in write-protection quorums.
    #[must_use]
    pub fn members(&self) -> &BTreeSet<String> {
        &self.members
    }

    /// Checks whether disputed or protected control-state actions are allowed
    /// right now: requires Lead Daemon role AND reconciled post-promotion
    /// state.
    ///
    /// # Errors
    ///
    /// [`ProtectionRefusal::NotLead`] on a non-lead Group member, or
    /// [`ProtectionRefusal::Recovering`] while a promoted Lead Daemon still
    /// awaits a strict majority of its previous membership to re-report.
    pub fn require_action_allowed(&self) -> Result<(), ProtectionRefusal> {
        if !self.is_lead {
            return Err(ProtectionRefusal::NotLead);
        }
        match &self.recovery {
            RecoveryState::Ready => Ok(()),
            RecoveryState::Pending {
                previous_members,
                recovered_from,
            } => Err(ProtectionRefusal::Recovering {
                pending_members: previous_members
                    .difference(recovered_from)
                    .cloned()
                    .collect(),
                recovered_by: recovered_from.len(),
                previous_total: previous_members.len(),
            }),
        }
    }

    /// Records that this Lead Daemon durably persisted `version` of `store`
    /// locally. Returns `true` if the recorded version advanced.
    pub fn record_local_durable(&mut self, store: &str, version: u64) -> bool {
        if !self.is_lead || version == 0 {
            return false;
        }
        let self_name = self.self_name.clone();
        self.record_member_version(&self_name, store, version)
    }

    /// Records that Group member `member` durably persisted `version` of
    /// `store`. Ignores unknown/departed members and stale/zero versions.
    /// Returns `true` if the recorded version advanced.
    pub fn record_peer_version(&mut self, member: &str, store: &str, version: u64) -> bool {
        if !self.is_lead || version == 0 {
            return false;
        }
        self.record_member_version(member, store, version)
    }

    /// Records all durable store versions reported by Group member `member`
    /// (from a push acknowledgement or member re-report). Returns `true` if
    /// any store version advanced.
    pub fn record_peer_versions(&mut self, member: &str, versions: &BTreeMap<String, u64>) -> bool {
        if !self.is_lead || !self.members.contains(member) {
            return false;
        }
        let mut changed = false;
        for (store, &version) in versions {
            if version > 0 && self.record_member_version(member, store, version) {
                changed = true;
            }
        }
        changed
    }

    /// Resets durable write-protection tracking to this Lead Daemon's own
    /// reconciled versions once post-promotion recovery completes at the new
    /// lead epoch, ensuring no pre-promotion peer ack or superseded snapshot
    /// version can be credited toward future write quorums (ADR 0055).
    pub(in crate::group) fn reset_durable_to_local(
        &mut self,
        local_versions: &BTreeMap<String, u64>,
    ) {
        if !self.is_lead {
            return;
        }
        self.durable.clear();
        let self_name = self.self_name.clone();
        for (store, &version) in local_versions {
            if version > 0 {
                let _ = self.record_member_version(&self_name, store, version);
            }
        }
    }

    /// Records that `member` has completed its post-promotion re-report
    /// (carrying its retained control-state snapshots). Returns `true` when
    /// post-promotion recovery is now complete ([`RecoveryState::Ready`]).
    pub fn record_recovery_member(&mut self, member: &str) -> bool {
        let ready = match &mut self.recovery {
            RecoveryState::Ready => return true,
            RecoveryState::Pending {
                previous_members,
                recovered_from,
            } => {
                if previous_members.contains(member) {
                    recovered_from.insert(member.to_owned());
                }
                is_majority(recovered_from.len(), previous_members.len())
            }
        };
        if ready {
            self.recovery = RecoveryState::Ready;
        }
        ready
    }

    /// Records a newly admitted Group member, clearing any prior durable acks
    /// for its name so a member rejoining with empty state never inherits old
    /// acknowledgements.
    pub fn on_member_added(&mut self, member: String) {
        if !self.is_lead {
            return;
        }
        for versions in self.durable.values_mut() {
            versions.remove(&member);
        }
        self.members.insert(member);
    }

    /// Records a removed Group member, dropping it from write-protection
    /// quorums and discarding its durable acknowledgements.
    pub fn on_member_removed(&mut self, member: &str) {
        if !self.is_lead || member == self.self_name {
            return;
        }
        self.members.remove(member);
        for versions in self.durable.values_mut() {
            versions.remove(member);
        }
    }

    /// How many current Group members (self included) have durably persisted
    /// at least `version` of `store`.
    #[must_use]
    pub fn acked_count(&self, store: &str, version: u64) -> usize {
        if !self.is_lead {
            return 0;
        }
        if version == 0 {
            return self.members.len();
        }
        let Some(store_acks) = self.durable.get(store) else {
            return 0;
        };
        self.members
            .iter()
            .filter(|member| store_acks.get(*member).copied().unwrap_or(0) >= version)
            .count()
    }

    /// Checks whether `version` of `store` is protected across promotion right
    /// now: requires Lead Daemon role, reconciled post-promotion state, AND a
    /// strict majority of current Group members (`acked_by * 2 > total_members`,
    /// self included) having durably persisted at least `version`.
    ///
    /// # Errors
    ///
    /// [`ProtectionRefusal::NotLead`], [`ProtectionRefusal::Recovering`], or
    /// [`ProtectionRefusal::InsufficientReplication`].
    pub fn check_confirmed(&self, store: &str, version: u64) -> Result<(), ProtectionRefusal> {
        self.require_action_allowed()?;
        let acked_by = self.acked_count(store, version);
        let total_members = self.members.len();
        if is_majority(acked_by, total_members) {
            Ok(())
        } else {
            Err(ProtectionRefusal::InsufficientReplication {
                store: store.to_owned(),
                version,
                acked_by,
                total_members,
            })
        }
    }

    /// Whether `version` of `store` currently satisfies
    /// [`Self::check_confirmed`].
    #[must_use]
    pub fn is_confirmed(&self, store: &str, version: u64) -> bool {
        self.check_confirmed(store, version).is_ok()
    }

    fn record_member_version(&mut self, member: &str, store: &str, version: u64) -> bool {
        if !self.members.contains(member) {
            return false;
        }
        let store_acks = self.durable.entry(store.to_owned()).or_default();
        let slot = store_acks.entry(member.to_owned()).or_insert(0);
        if version > *slot {
            *slot = version;
            true
        } else {
            false
        }
    }
}

/// Strict majority of `total` members: strictly more than half.
const fn is_majority(reached: usize, total: usize) -> bool {
    reached.saturating_mul(2) > total
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{ControlProtection, ProtectionRefusal, RecoveryState};

    /// Single-member Lead Daemon confirms immediately once locally durable,
    /// single-member promotion starts reconciled, and non-lead cached
    /// authority alone never passes permission checks.
    ///
    /// Covers: `story:3-113`
    #[test]
    fn single_member_lead_and_non_lead_boundaries() {
        let mut solo = ControlProtection::starting("lead", ["lead".to_owned()]);
        assert!(solo.is_lead());
        assert!(solo.is_reconciled());
        assert_eq!(solo.require_action_allowed(), Ok(()));
        assert_eq!(
            solo.check_confirmed("operator_policy", 1),
            Err(ProtectionRefusal::InsufficientReplication {
                store: "operator_policy".to_owned(),
                version: 1,
                acked_by: 0,
                total_members: 1,
            })
        );
        assert!(solo.record_local_durable("operator_policy", 1));
        assert!(solo.is_confirmed("operator_policy", 1));

        let solo_promoted = ControlProtection::promoted("lead", ["lead".to_owned()]);
        assert_eq!(solo_promoted.recovery_state(), &RecoveryState::Ready);
        assert_eq!(solo_promoted.require_action_allowed(), Ok(()));

        let non_lead = ControlProtection::not_lead("worker-a");
        assert!(!non_lead.is_lead());
        assert_eq!(
            non_lead.require_action_allowed(),
            Err(ProtectionRefusal::NotLead)
        );
        assert_eq!(
            non_lead.check_confirmed("operator_policy", 1),
            Err(ProtectionRefusal::NotLead)
        );
    }

    /// Protected writes require a strict majority of current members, track
    /// membership changes cleanly, and clear departed members' acks on rejoin.
    ///
    /// Covers: `story:3-113`
    #[test]
    fn strict_majority_protection_and_membership_changes() {
        let mut prot = ControlProtection::starting(
            "lead",
            [
                "lead".to_owned(),
                "worker-a".to_owned(),
                "worker-b".to_owned(),
            ],
        );
        assert!(prot.record_local_durable("operator_policy", 1));
        assert_eq!(
            prot.check_confirmed("operator_policy", 1),
            Err(ProtectionRefusal::InsufficientReplication {
                store: "operator_policy".to_owned(),
                version: 1,
                acked_by: 1,
                total_members: 3,
            })
        );
        // Unknown member ack is ignored.
        assert!(!prot.record_peer_version("stranger", "operator_policy", 1));
        assert!(!prot.is_confirmed("operator_policy", 1));

        // Peer ack reaches 2/3 strict majority.
        assert!(prot.record_peer_version("worker-a", "operator_policy", 1));
        assert!(prot.is_confirmed("operator_policy", 1));
        // Duplicate/older ack is a no-op.
        assert!(!prot.record_peer_version("worker-a", "operator_policy", 1));

        // Version 2 needs a fresh majority; adding a 4th member raises majority to 3/4.
        assert!(prot.record_local_durable("operator_policy", 2));
        prot.on_member_added("worker-c".to_owned());
        assert!(prot.record_peer_version("worker-a", "operator_policy", 2));
        assert_eq!(
            prot.check_confirmed("operator_policy", 2),
            Err(ProtectionRefusal::InsufficientReplication {
                store: "operator_policy".to_owned(),
                version: 2,
                acked_by: 2,
                total_members: 4,
            })
        );
        let mut versions = BTreeMap::new();
        versions.insert("operator_policy".to_owned(), 2);
        assert!(prot.record_peer_versions("worker-c", &versions));
        assert!(prot.is_confirmed("operator_policy", 2));

        // Removing worker-c drops its acks; rejoining under the same name does
        // not inherit stale acks.
        prot.on_member_removed("worker-c");
        assert!(prot.is_confirmed("operator_policy", 2));
        prot.on_member_added("worker-c".to_owned());
        assert_eq!(prot.acked_count("operator_policy", 2), 2);
        assert!(!prot.is_confirmed("operator_policy", 2));

        prot.demote();
        assert_eq!(
            prot.require_action_allowed(),
            Err(ProtectionRefusal::NotLead)
        );
    }

    /// Promoted recovery waits for a strict majority of ALL previous members
    /// (including the former Lead Daemon), ignores strangers/duplicates, and
    /// lifts suspension once majority is reached.
    ///
    /// Covers: `story:3-113`
    #[test]
    fn promoted_recovery_requires_previous_membership_majority() {
        let mut prot = ControlProtection::promoted(
            "worker-a",
            [
                "lead".to_owned(),
                "worker-a".to_owned(),
                "worker-b".to_owned(),
            ],
        );
        assert!(!prot.is_reconciled());
        assert_eq!(
            prot.require_action_allowed(),
            Err(ProtectionRefusal::Recovering {
                pending_members: vec!["lead".to_owned(), "worker-b".to_owned()],
                recovered_by: 1,
                previous_total: 3,
            })
        );

        // Self or unknown member does not advance recovery.
        assert!(!prot.record_recovery_member("worker-a"));
        assert!(!prot.record_recovery_member("stranger"));
        assert!(!prot.is_reconciled());

        // Returning fenced former Lead Daemon completes 2/3 majority!
        assert!(prot.record_recovery_member("lead"));
        assert!(prot.is_reconciled());
        assert_eq!(prot.require_action_allowed(), Ok(()));

        // 4-member previous group requires 3/4 (self + 2 peers).
        let mut four = ControlProtection::promoted(
            "worker-a",
            [
                "lead".to_owned(),
                "worker-a".to_owned(),
                "worker-b".to_owned(),
                "worker-c".to_owned(),
            ],
        );
        assert!(!four.record_recovery_member("worker-b"));
        assert_eq!(
            four.recovery_state(),
            &RecoveryState::Pending {
                previous_members: [
                    "lead".to_owned(),
                    "worker-a".to_owned(),
                    "worker-b".to_owned(),
                    "worker-c".to_owned(),
                ]
                .into_iter()
                .collect::<BTreeSet<_>>(),
                recovered_from: ["worker-a".to_owned(), "worker-b".to_owned()]
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
            }
        );
        assert!(four.record_recovery_member("lead"));
        assert!(four.is_reconciled());
    }
}
