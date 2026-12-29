//! Credit-based at-least-once link forwarding over the Daemon group peer link
//! (ADRs 0024, 0054 and 0055, story:3-117).
//!
//! When a Partition's Run-state admission finds a link whose domain key belongs
//! to another Partition under the current [`PartitionMap`], it hands the link
//! to [`LinkForwarder`]. The forwarder batches links per target Partition under
//! credit-based backpressure, stamps each batch with `sender_run_epoch` and
//! `partition_map_epoch`, and retries until acknowledged (at-least-once).
//! The receiving Partition deduplicates forwarded links by admitting them
//! through its own Run state's admission with its Run invariants (never a
//! second enqueue path), and re-routes any link whose domain key it no longer
//! owns under a higher `partition_map_epoch`.

use std::collections::{BTreeMap, VecDeque};

use goodfetch_crawl::partition::TransferredCrawlRequest;
use goodfetch_protocol::run::RunId;
use serde::{Deserialize, Serialize};

use crate::rendezvous::PartitionMap;

/// Peer extension method name for forwarding discovered links between
/// Partitions over the mTLS peer link.
pub const PEER_FORWARD_LINKS: &str = "partition.forward_links";

/// Default initial credit window per target Partition (ADR 0024).
pub const INITIAL_CREDITS: u32 = 64;

/// Maximum links per single peer-link forward batch.
pub const MAX_BATCH_LINKS: usize = 64;

/// Maximum pending links buffered per target Partition before applying
/// backpressure (`STYLE.md` bounded queues).
pub const MAX_PENDING_LINKS: usize = 4096;

/// One transferred Crawl request paired with its pre-computed domain key for
/// peer-link forwarding and outbox storage (ADRs 0054 and 0093).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardEnvelope {
    /// Complete transferred Crawl request to admit on the owning Partition.
    pub request: TransferredCrawlRequest,
    /// Pre-computed domain key (ADR 0004).
    pub domain_key: String,
}

/// Authenticated peer-link batch of transferred Crawl requests forwarded to
/// `target_partition` (ADR 0054).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardLinksRequest {
    /// The Partitioned crawl ID.
    pub partitioned_crawl_id: RunId,
    /// The destination Partition index.
    pub target_partition: u32,
    /// The destination Partition's Run ID.
    pub target_run_id: RunId,
    /// The sending Partition index.
    pub sender_partition: u32,
    /// The sender's current run epoch (fences stale senders, ADR 0003/0054).
    pub sender_run_epoch: u64,
    /// The partition-map epoch under which these links were routed (ADR 0054).
    pub partition_map_epoch: u64,
    /// How many credits the sender requests in return for flow control (ADR 0024).
    pub credits_requested: u32,
    /// The transferred Crawl requests being forwarded.
    pub links: Vec<ForwardEnvelope>,
}

/// Receiver's acknowledgement to [`ForwardLinksRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardLinksResponse {
    /// Number of links accepted into the receiver's Run-state admission.
    pub accepted: usize,
    /// Number of links re-routed under a higher `partition_map_epoch`.
    pub rerouted: usize,
    /// Credits granted back to the sender (ADR 0024).
    pub credits_granted: u32,
    /// The receiver's current `partition_map_epoch`.
    pub current_map_epoch: u64,
}

/// Per-target bounded credit window and outbound buffer for at-least-once
/// forwarding (ADR 0024 and 0054, `STYLE.md`).
#[derive(Clone, Debug)]
pub struct CreditWindow {
    /// Available send credits granted by the receiving Partition.
    credits: u32,
    /// Hard upper bound on buffered pending links for backpressure.
    max_pending: usize,
    /// Pending outbound links awaiting credits or acknowledgement.
    pending: VecDeque<ForwardEnvelope>,
    /// Links currently in flight (awaiting ack; requeued on failure for
    /// at-least-once delivery).
    in_flight: Vec<ForwardEnvelope>,
    /// Total links acknowledged by the receiver.
    acked: u64,
}

impl Default for CreditWindow {
    fn default() -> Self {
        Self::new(INITIAL_CREDITS)
    }
}

impl CreditWindow {
    /// Creates a new credit window with `initial_credits` and the default
    /// [`MAX_PENDING_LINKS`] pending buffer cap.
    #[must_use]
    pub const fn new(initial_credits: u32) -> Self {
        Self::with_capacity(initial_credits, MAX_PENDING_LINKS)
    }

    /// Creates a new credit window with `initial_credits` and an explicit
    /// `max_pending` cap (at least 1).
    #[must_use]
    pub const fn with_capacity(initial_credits: u32, max_pending: usize) -> Self {
        Self {
            credits: initial_credits,
            max_pending: if max_pending == 0 { 1 } else { max_pending },
            pending: VecDeque::new(),
            in_flight: Vec::new(),
            acked: 0,
        }
    }

    /// Enqueues a link to send to this target Partition, returning
    /// `Err(Box::new(link))` if the bounded pending queue has reached its
    /// capacity so the caller can apply backpressure.
    ///
    /// # Errors
    ///
    /// Returns `Err(Box::new(link))` when `self.pending.len() >= self.max_pending`.
    pub fn push(&mut self, link: ForwardEnvelope) -> Result<(), Box<ForwardEnvelope>> {
        if self.pending.len() >= self.max_pending {
            return Err(Box::new(link));
        }
        self.pending.push_back(link);
        Ok(())
    }

    /// Whether the pending buffer has reached its bounded capacity.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.pending.len() >= self.max_pending
    }

    /// Current number of pending links buffered for this target.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Remaining capacity before the pending queue applies backpressure.
    #[must_use]
    pub fn available_capacity(&self) -> usize {
        self.max_pending.saturating_sub(self.pending.len())
    }

    /// Returns whether there are links waiting to be sent or awaiting ack.
    #[must_use]
    pub fn has_unacked(&self) -> bool {
        !self.pending.is_empty() || !self.in_flight.is_empty()
    }

    /// Number of available credits.
    #[must_use]
    pub const fn credits(&self) -> u32 {
        self.credits
    }

    /// Total acknowledged links.
    #[must_use]
    pub const fn acked(&self) -> u64 {
        self.acked
    }

    /// Pops up to `min(credits, MAX_BATCH_LINKS)` links as the next in-flight
    /// batch if no batch is currently in flight and credits > 0.
    pub fn take_batch(&mut self) -> Option<Vec<ForwardEnvelope>> {
        if !self.in_flight.is_empty() || self.pending.is_empty() || self.credits == 0 {
            return None;
        }
        let budget = (self.credits as usize).min(MAX_BATCH_LINKS);
        let count = budget.min(self.pending.len());
        let mut batch = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(link) = self.pending.pop_front() {
                batch.push(link);
            }
        }
        self.credits = self
            .credits
            .saturating_sub(u32::try_from(batch.len()).unwrap_or(u32::MAX));
        self.in_flight.clone_from(&batch);
        Some(batch)
    }

    /// Marks the current in-flight batch acknowledged and adds `credits_granted`.
    pub fn acknowledge(&mut self, credits_granted: u32) {
        let count = u64::try_from(self.in_flight.len()).unwrap_or(u64::MAX);
        self.in_flight.clear();
        self.acked = self.acked.saturating_add(count);
        self.credits = self.credits.saturating_add(credits_granted);
    }

    /// Requeues the in-flight batch at the front on transient failure so
    /// delivery is at-least-once (ADR 0054), restoring the spent credits.
    pub fn fail_in_flight(&mut self) {
        let failed = std::mem::take(&mut self.in_flight);
        let restored = u32::try_from(failed.len()).unwrap_or(u32::MAX);
        self.credits = self.credits.saturating_add(restored);
        for link in failed.into_iter().rev() {
            self.pending.push_front(link);
        }
    }
}

/// Partitions a batch of incoming forwarded links against `local_partition`
/// under `current_map`: links owned by `local_partition` stay for local
/// Run-state admission, and links owned by another Partition (e.g. routed under
/// an older `partition_map_epoch`) are grouped by their current owning
/// Partition for re-routing (ADR 0054).
#[must_use]
pub fn classify_incoming(
    current_map: &PartitionMap,
    local_partition: u32,
    links: Vec<ForwardEnvelope>,
) -> (Vec<ForwardEnvelope>, BTreeMap<u32, Vec<ForwardEnvelope>>) {
    let mut local = Vec::new();
    let mut reroute: BTreeMap<u32, Vec<ForwardEnvelope>> = BTreeMap::new();
    for link in links {
        let owner = current_map.owner_of(&link.domain_key);
        if owner.partition == local_partition {
            local.push(link);
        } else {
            reroute.entry(owner.partition).or_default().push(link);
        }
    }
    (local, reroute)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_crawl::partition::TransferredCrawlRequest;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::request::SecretHeader;
    use goodfetch_protocol::run::RunId;

    use super::{CreditWindow, ForwardEnvelope, classify_incoming};
    use crate::rendezvous::{PartitionMap, PartitionSlot};

    fn link(url: &str, domain_key: &str) -> ForwardEnvelope {
        ForwardEnvelope {
            request: TransferredCrawlRequest {
                url: url.to_owned(),
                label: "page".to_owned(),
                payload: None,
                method: HttpMethod::get(),
                headers: BTreeMap::new(),
                secret_headers: BTreeMap::new(),
                body: None,
                key: None,
                priority: 0,
                forefront: false,
                depth: 1,
                is_seed: false,
                attempts: 0,
                retried_from: 0,
            },
            domain_key: domain_key.to_owned(),
        }
    }

    /// Covers: story:3-117
    #[test]
    fn credit_window_enforces_backpressure_and_at_least_once_retry() {
        let mut window = CreditWindow::with_capacity(2, 3);
        window.push(link("https://a.test/1", "a.test")).unwrap();
        window.push(link("https://a.test/2", "a.test")).unwrap();
        window.push(link("https://a.test/3", "a.test")).unwrap();
        // Pending queue cap applies backpressure once full.
        assert!(window.is_full());
        assert!(window.push(link("https://a.test/4", "a.test")).is_err());

        // Takes at most 2 (limited by credits).
        let first = window.take_batch().expect("first batch");
        assert_eq!(first.len(), 2);
        assert_eq!(window.credits(), 0);
        // No second batch while in flight or out of credits.
        assert!(window.take_batch().is_none());

        // Simulated transient peer failure requeues in-flight links (at-least-once).
        window.fail_in_flight();
        assert_eq!(window.credits(), 2);
        let retried = window.take_batch().expect("retried batch");
        assert_eq!(retried, first);

        // Ack with 0 credits pauses until receiver grants more; ack with 1 allows the 3rd link.
        window.acknowledge(1);
        assert_eq!(window.acked(), 2);
        let second = window.take_batch().expect("second batch");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].request.url, "https://a.test/3");
        window.acknowledge(1);
        assert!(!window.has_unacked());
        assert_eq!(window.acked(), 3);
    }

    #[test]
    fn forward_envelope_preserves_complete_request_across_json_roundtrip() {
        let mut headers = BTreeMap::new();
        headers.insert("x-trace".to_owned(), "v1".to_owned());
        let mut secret_headers = BTreeMap::new();
        secret_headers.insert(
            "Authorization".to_owned(),
            SecretHeader::Value {
                prefix: Some("Bearer ".to_owned()),
                placeholder: "${secret:tok}".to_owned(),
            },
        );
        let original = ForwardEnvelope {
            request: TransferredCrawlRequest {
                url: "https://a.test/p".to_owned(),
                label: "detail".to_owned(),
                payload: Some(serde_json::json!({ "id": 7 })),
                method: HttpMethod::parse("POST").unwrap(),
                headers,
                secret_headers,
                body: Some(goodfetch_protocol::foxhound::frontier::HttpBody::new(
                    b"abc".to_vec(),
                )),
                key: Some("custom-key".to_owned()),
                priority: 9,
                forefront: true,
                depth: 3,
                is_seed: false,
                attempts: 2,
                retried_from: 1,
            },
            domain_key: "a.test".to_owned(),
        };
        let encoded = serde_json::to_string(&original).unwrap();
        let decoded: ForwardEnvelope = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    /// Covers: story:3-117
    #[test]
    fn classify_incoming_reroutes_links_from_stale_map_epoch() {
        let map = PartitionMap::new(
            2,
            vec![
                PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: RunId::parse("crawl-p0").unwrap(),
                    peer_address: "127.0.0.1:7000".to_owned(),
                },
                PartitionSlot {
                    partition: 1,
                    member: "worker-a".to_owned(),
                    run_id: RunId::parse("crawl-p1").unwrap(),
                    peer_address: "127.0.0.1:7001".to_owned(),
                },
            ],
        );
        let domain_a = "alpha.test";
        let owner_a = map.owner_of(domain_a).partition;
        let other = 1 - owner_a;

        let (local, reroute) =
            classify_incoming(&map, other, vec![link("https://alpha.test/1", domain_a)]);
        assert_eq!(local.len(), 0);
        assert_eq!(reroute.get(&owner_a).map(Vec::len), Some(1));
    }
}
