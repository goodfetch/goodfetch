//! Deterministic benchmark scenarios for `goodfetch-filter-broker` (ADR 0071):
//! persistent WFP orphan filter reconciliation and broker uninstall cleanup over
//! deterministic in-memory OS backends.

use std::collections::BTreeSet;

use goodfetch_confinement::attestation::AttestationTrustRoot;
use goodfetch_confinement::windows::broker::{FILTER_TAG_PREFIX, WfpRule};
use goodfetch_filter_broker::broker::{
    BackendError, CallerVerifier, EventLogSink, FilterBroker, InstalledFilter, JobController,
    WfpStore,
};
use goodfetch_filter_broker::events::BrokerEvent;
use goodfetch_protocol::plugin::index::SignerIdentity;

struct MemoryWfp {
    filters: Vec<InstalledFilter>,
    next_id: u64,
    provider_removed: bool,
}

impl MemoryWfp {
    fn seeded(count: usize) -> Self {
        let mut filters = Vec::with_capacity(count);
        for idx in 0..count {
            let container = format!("goodfetch.plugin.inst-{:04}", idx / 2);
            let rule = if idx % 2 == 0 {
                "block-all"
            } else {
                "permit-proxy"
            };
            let tag = format!("{FILTER_TAG_PREFIX}{container}:inst-{idx:04}:{rule}");
            filters.push(InstalledFilter {
                filter_id: u64::try_from(idx + 1).unwrap_or(1),
                tag,
            });
        }
        Self {
            filters,
            next_id: u64::try_from(count + 1).unwrap_or(1),
            provider_removed: false,
        }
    }
}

impl WfpStore for MemoryWfp {
    fn ensure_provider_and_sublayer(&mut self) -> Result<(), BackendError> {
        self.provider_removed = false;
        Ok(())
    }

    fn add_persistent_filter(
        &mut self,
        _app_container_name: &str,
        rule: &WfpRule,
    ) -> Result<u64, BackendError> {
        let id = self.next_id;
        self.next_id += 1;
        self.filters.push(InstalledFilter {
            filter_id: id,
            tag: rule.tag.clone(),
        });
        Ok(id)
    }

    fn delete_filter(&mut self, filter_id: u64) -> Result<(), BackendError> {
        self.filters.retain(|entry| entry.filter_id != filter_id);
        Ok(())
    }

    fn list_owned_filters(&self) -> Result<Vec<InstalledFilter>, BackendError> {
        Ok(self.filters.clone())
    }

    fn set_loopback_exemption(
        &mut self,
        _app_container_name: &str,
        _enabled: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn remove_provider_and_sublayer(&mut self) -> Result<(), BackendError> {
        self.provider_removed = true;
        Ok(())
    }
}

struct MemoryJobs {
    live: BTreeSet<String>,
}

impl MemoryJobs {
    fn half_live(containers: usize) -> Self {
        let mut live = BTreeSet::new();
        for idx in (0..containers).step_by(2) {
            live.insert(format!("goodfetch.plugin.inst-{idx:04}"));
        }
        Self { live }
    }
}

impl JobController for MemoryJobs {
    fn attach_job(&mut self, _caller_pid: u32, job_handle: u64) -> Result<u64, BackendError> {
        Ok(job_handle)
    }

    fn terminate_job(&mut self, _broker_job: u64) -> Result<(), BackendError> {
        Ok(())
    }

    fn active_processes(&self, _broker_job: u64) -> Result<u32, BackendError> {
        Ok(0)
    }

    fn close_job(&mut self, _broker_job: u64) {}

    fn has_live_appcontainer(&self, app_container_name: &str) -> bool {
        self.live.contains(app_container_name)
    }
}

struct MemoryEvents {
    written: usize,
}

impl EventLogSink for MemoryEvents {
    fn write(&mut self, _event: BrokerEvent) {
        self.written += 1;
    }
}

struct StaticVerifier;

impl CallerVerifier for StaticVerifier {
    fn executable_digest(&self, _caller_pid: u32) -> Result<String, BackendError> {
        Ok("sha256:0000000000000000000000000000000000000000000000000000000000000000".to_owned())
    }
}

pub(crate) struct BrokerFixture(FilterBroker<MemoryWfp, MemoryJobs, MemoryEvents, StaticVerifier>);

pub(crate) fn seeded_broker(filter_count: usize) -> BrokerFixture {
    let signer = SignerIdentity {
        issuer: "https://token.actions.githubusercontent.com".to_owned(),
        workflow: "release.yml".to_owned(),
        repository: "github.com/goodfetch/goodfetch".to_owned(),
    };
    BrokerFixture(FilterBroker::new(
        MemoryWfp::seeded(filter_count),
        MemoryJobs::half_live(filter_count / 2),
        MemoryEvents { written: 0 },
        StaticVerifier,
        AttestationTrustRoot::bundled(),
        signer,
    ))
}

pub(crate) fn reconcile_and_uninstall(mut fixture: BrokerFixture) -> usize {
    let report = fixture
        .0
        .start_and_reconcile_orphans()
        .expect("invariant: orphan reconciliation succeeds");
    assert!(
        !report.removed_filter_ids.is_empty() && !report.preserved_filter_ids.is_empty(),
        "reconciliation must remove orphaned filters and preserve live ones"
    );
    let uninstalled = fixture
        .0
        .uninstall_all_filters()
        .expect("invariant: uninstall removes remaining filters");
    assert!(
        !uninstalled.removed_filter_ids.is_empty(),
        "uninstall must remove preserved filters"
    );
    report.removed_filter_ids.len()
        + uninstalled.removed_filter_ids.len()
        + fixture.0.events().written
}
