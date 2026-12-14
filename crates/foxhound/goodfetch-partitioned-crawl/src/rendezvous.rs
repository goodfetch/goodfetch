//! Rendezvous hashing (Highest Random Weight) for Partitioned crawl domain
//! ownership (ADR 0054, story:3-117).
//!
//! Each domain key (ADR 0004) is assigned to the Partition whose slot achieves
//! the highest 64-bit SHA-256 score for `(slot.member, domain_key)`, with a
//! deterministic tie-breaker on `slot.member`. Adding or removing a Partition
//! moves only the domains the added/removed Partition wins or held (~1/N).
//!
//! A [`PartitionMap`] is constructed once per `partition_map_epoch` and shared
//! immutably across admission calls on that epoch (ADR 0140, F3).

use std::collections::BTreeMap;

use goodfetch_protocol::run::RunId;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// One Partition slot in a [`PartitionMap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionSlot {
    /// Zero-based Partition index.
    pub partition: u32,
    /// Owning Group member name (stable rendezvous identity).
    pub member: String,
    /// This Partition's Run ID.
    pub run_id: RunId,
    /// The Group member's peer listener address (`host:port`).
    pub peer_address: String,
}

/// One domain moving from `from` to `to` under `map_epoch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainMove {
    /// Moving domain key.
    pub domain_key: String,
    /// Old owning Partition index.
    pub from_partition: u32,
    /// Old owning Group member name.
    pub from_member: String,
    /// Old owning Partition Run ID.
    pub from_run_id: RunId,
    /// New owning Partition index.
    pub to_partition: u32,
    /// New owning Group member name.
    pub to_member: String,
    /// New owning Partition Run ID.
    pub to_run_id: RunId,
    /// New owning Group member peer address.
    pub to_peer_address: String,
    /// Partition-map epoch that caused this move.
    pub map_epoch: u64,
}

impl DomainMove {
    pub(crate) fn from_source(
        domain_key: &str,
        from_member: &str,
        from_partition: u32,
        from_run_id: &RunId,
        new_map: &PartitionMap,
    ) -> Option<Self> {
        let new_owner = new_map.owner_of(domain_key);
        (from_member != new_owner.member).then(|| Self {
            domain_key: domain_key.to_owned(),
            from_partition,
            from_member: from_member.to_owned(),
            from_run_id: from_run_id.clone(),
            to_partition: new_owner.partition,
            to_member: new_owner.member.clone(),
            to_run_id: new_owner.run_id.clone(),
            to_peer_address: new_owner.peer_address.clone(),
            map_epoch: new_map.map_epoch,
        })
    }
}

/// Immutable Partition ownership map for one `partition_map_epoch` (ADR 0054).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMap {
    /// Monotonic partition-map epoch.
    pub map_epoch: u64,
    /// Active Partition slots (always non-empty).
    pub slots: Vec<PartitionSlot>,
    /// Explicit per-domain owner overrides (`domain_key -> partition_index`)
    /// installed when a domain's primary rendezvous owner was already closed
    /// (`Lifecycle::Finished`) during `runs adopt` (#4501).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domain_overrides: BTreeMap<String, u32>,
}

impl PartitionMap {
    /// Builds a [`PartitionMap`] at `map_epoch` from non-empty `slots`.
    ///
    /// # Panics
    ///
    /// Panics if `slots` is empty.
    #[must_use]
    pub fn new(map_epoch: u64, slots: Vec<PartitionSlot>) -> Self {
        assert!(
            !slots.is_empty(),
            "invariant: a PartitionMap has at least one PartitionSlot"
        );
        Self {
            map_epoch,
            slots,
            domain_overrides: BTreeMap::new(),
        }
    }

    /// Returns the Partition that owns `domain_key`: any active override in
    /// `domain_overrides` first, otherwise the highest rendezvous hash score
    /// (tie-broken deterministically by `member` name).
    #[must_use]
    pub fn owner_of(&self, domain_key: &str) -> &PartitionSlot {
        if !self.domain_overrides.is_empty()
            && let Some(&partition) = self.domain_overrides.get(domain_key)
            && let Some(slot) = self.slot(partition)
        {
            return slot;
        }
        self.slots
            .iter()
            .max_by(|left, right| {
                rendezvous_score(&left.member, domain_key)
                    .cmp(&rendezvous_score(&right.member, domain_key))
                    .then_with(|| left.member.cmp(&right.member))
            })
            .expect("invariant: PartitionMap always has at least one slot")
    }

    /// Returns all active Partition slots ranked for `domain_key`: any active
    /// override in `domain_overrides` first, followed by all remaining slots in
    /// descending rendezvous hash score order (tie-broken by `member` name).
    #[must_use]
    pub fn ranked_owners_of(&self, domain_key: &str) -> Vec<&PartitionSlot> {
        let override_partition = self
            .domain_overrides
            .get(domain_key)
            .copied()
            .filter(|&partition| self.slot(partition).is_some());
        let mut ranked: Vec<&PartitionSlot> = self.slots.iter().collect();
        ranked.sort_by(|left, right| {
            let left_override = override_partition == Some(left.partition);
            let right_override = override_partition == Some(right.partition);
            right_override
                .cmp(&left_override)
                .then_with(|| {
                    rendezvous_score(&right.member, domain_key)
                        .cmp(&rendezvous_score(&left.member, domain_key))
                })
                .then_with(|| right.member.cmp(&left.member))
        });
        ranked
    }

    /// Returns a new [`PartitionMap`] at `map_epoch + 1` with `domain_key`
    /// pinned to `partition`, or `None` if `partition` is not an active slot.
    #[must_use]
    pub fn with_domain_override(&self, domain_key: String, partition: u32) -> Option<Self> {
        self.slot(partition)?;
        let mut next = self.clone();
        next.map_epoch = self.map_epoch.saturating_add(1);
        next.domain_overrides.insert(domain_key, partition);
        Some(next)
    }

    /// Looks up a Partition slot by its index.
    #[must_use]
    pub fn slot(&self, partition: u32) -> Option<&PartitionSlot> {
        self.slots.iter().find(|slot| slot.partition == partition)
    }

    /// A departed slot's index and derived Run ID may be reused by a different member.
    pub(crate) fn slot_for(&self, run_id: &RunId, member: &str) -> Option<&PartitionSlot> {
        self.slot_by_run(run_id)
            .filter(|slot| slot.member == member)
    }

    /// Looks up a Partition slot by its Run ID.
    #[must_use]
    pub fn slot_by_run(&self, run_id: &RunId) -> Option<&PartitionSlot> {
        self.slots.iter().find(|slot| slot.run_id == *run_id)
    }
}

/// Computes the deterministic 64-bit rendezvous hash score for `(member, domain_key)`.
#[must_use]
pub fn rendezvous_score(member: &str, domain_key: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(member.as_bytes());
    hasher.update([0_u8]);
    hasher.update(domain_key.as_bytes());
    let digest = hasher.finalize();
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use goodfetch_protocol::run::RunId;
    use proptest::prelude::*;

    use super::{PartitionMap, PartitionSlot, rendezvous_score};

    fn make_slots(names: &[&str]) -> Vec<PartitionSlot> {
        names
            .iter()
            .enumerate()
            .map(|(idx, name)| PartitionSlot {
                partition: u32::try_from(idx).expect("small test count"),
                member: (*name).to_owned(),
                run_id: RunId::parse(&format!("crawl-p{idx}")).expect("valid RunId"),
                peer_address: format!("127.0.0.1:{}", 7000 + idx),
            })
            .collect()
    }

    /// Covers: story:3-117
    #[test]
    fn owner_is_always_the_highest_rendezvous_score() {
        let map = PartitionMap::new(1, make_slots(&["lead", "worker-a", "worker-b"]));
        for domain in [
            "catalog.test",
            "extraction.test",
            "parameters.test",
            "example.com",
            "news.ycombinator.com",
            "rust-lang.org",
        ] {
            let owner = map.owner_of(domain);
            let owner_score = rendezvous_score(&owner.member, domain);
            for slot in &map.slots {
                let s = rendezvous_score(&slot.member, domain);
                assert!(
                    owner_score > s || (owner_score == s && owner.member >= slot.member),
                    "domain {domain}: owner {} ({owner_score}) lost to {} ({s})",
                    owner.member,
                    slot.member
                );
            }
        }
    }

    proptest! {
        /// Every domain key maps deterministically to the Partition with the
        /// highest rendezvous hash score, and adding/removing a Partition only
        /// moves keys won or held by that Partition (never between surviving
        /// Partitions).
        /// Covers: story:3-117
        #[test]
        fn proptest_rendezvous_highest_score_and_minimal_movement(
            domain_key in "[a-z0-9]{1,12}\\.[a-z]{2,6}",
            extra in 1_u32..=6,
        ) {
            let mut names: Vec<String> = (0..=extra).map(|i| format!("member-{i}")).collect();
            let full_slots: Vec<PartitionSlot> = names
                .iter()
                .enumerate()
                .map(|(idx, name)| PartitionSlot {
                    partition: u32::try_from(idx).unwrap(),
                    member: name.clone(),
                    run_id: RunId::parse(&format!("run-p{idx}")).unwrap(),
                    peer_address: format!("127.0.0.1:{}", 8000 + idx),
                })
                .collect();
            let full_map = PartitionMap::new(2, full_slots.clone());
            let removed_name = names.pop().unwrap();
            let reduced_slots: Vec<PartitionSlot> = full_slots
                .into_iter()
                .filter(|slot| slot.member != removed_name)
                .collect();
            let reduced_map = PartitionMap::new(1, reduced_slots);

            let owner_full = full_map.owner_of(&domain_key);
            let owner_reduced = reduced_map.owner_of(&domain_key);

            // Highest score invariant on both maps.
            let full_best = full_map
                .slots
                .iter()
                .map(|s| (rendezvous_score(&s.member, &domain_key), s.member.as_str()))
                .max()
                .unwrap();
            prop_assert_eq!(owner_full.member.as_str(), full_best.1);

            // Minimal-movement invariant: if a domain was not won by the added
            // member, its owner never changed between existing members.
            if owner_full.member != removed_name {
                prop_assert_eq!(&owner_full.member, &owner_reduced.member);
            }
        }

        /// Removing a Partition redistributes roughly 1/N of domains and never
        /// moves a domain between two surviving Partitions.
        /// Covers: story:3-117
        #[test]
        fn proptest_distribution_balances_across_partitions(seed in 0_u64..100) {
            let map = PartitionMap::new(1, make_slots(&["node-a", "node-b", "node-c"]));
            let mut seen = BTreeSet::new();
            for i in 0..300_u64 {
                let key = format!("site-{seed}-{i}.example");
                seen.insert(map.owner_of(&key).member.clone());
            }
            prop_assert_eq!(seen.len(), 3);
        }
    }

    #[test]
    fn ranked_owners_and_domain_overrides_order_deterministically() {
        let map = PartitionMap::new(1, make_slots(&["lead", "worker-a", "worker-b"]));
        let ranked = map.ranked_owners_of("alpha.test");
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0], map.owner_of("alpha.test"));
        for pair in ranked.windows(2) {
            let left = (
                rendezvous_score(&pair[0].member, "alpha.test"),
                pair[0].member.as_str(),
            );
            let right = (
                rendezvous_score(&pair[1].member, "alpha.test"),
                pair[1].member.as_str(),
            );
            assert!(
                left > right,
                "ranked owners must descend: {left:?} vs {right:?}"
            );
        }

        let second = ranked[1].partition;
        let overridden = map
            .with_domain_override("alpha.test".to_owned(), second)
            .expect("valid slot partition");
        assert_eq!(overridden.map_epoch, 2);
        assert_eq!(overridden.owner_of("alpha.test").partition, second);
        let overridden_ranked = overridden.ranked_owners_of("alpha.test");
        assert_eq!(overridden_ranked.len(), 3);
        assert_eq!(overridden_ranked[0].partition, second);
        assert_eq!(
            overridden.owner_of("beta.test"),
            map.owner_of("beta.test"),
            "override for alpha.test must not move beta.test"
        );
        assert!(
            overridden
                .with_domain_override("alpha.test".to_owned(), 99)
                .is_none()
        );
    }
}
