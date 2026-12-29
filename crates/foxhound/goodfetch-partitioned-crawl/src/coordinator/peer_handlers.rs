//! Peer requests for Partition registration, startup, forwarding and Dataset reads.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::{
    CallError, GroupPeer, PeerExtensionAnswer, PeerExtensionContext, PeerExtensionHandler,
};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde_json::{Value, json};

use super::balance::validate_registration_ingress;
use super::{
    PREPARED_MARKER_CAPABILITY, PrepareMemberRequest, ReadRecordsRequest, ReadRecordsResponse,
    ReleaseMemberRequest, StartTicket, State, UnprepareMemberRequest, UnregisterCrawlRequest,
    partition_in_use, start_conflict,
};
use crate::forwarding::{
    ForwardEnvelope, ForwardLinksRequest, ForwardLinksResponse, PEER_FORWARD_LINKS,
    classify_incoming,
};
use crate::handoff::{read_partition_dataset_records_page_offline, trace_reroute_forward};
use crate::store::{FailedStartGuard, PartitionedCrawlRecord};

pub(super) struct RegisterHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for RegisterHandler {
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let record: PartitionedCrawlRecord =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.register` payload: {error}"),
                    )
                })?;
            validate_registration_ingress(&record)?;
            state.hydrate().await?;
            let local_member = Some(context.peer.member_name().to_owned());
            let (existed, _merged) = state
                .commit_registration(record, local_member, false)
                .await?;
            Ok(json!({ "ok": true, "existed": existed }))
        })
    }
}

pub(super) struct UnregisterHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for UnregisterHandler {
    fn handle(&self, _context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: UnregisterCrawlRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.unregister` payload: {error}"),
                )
            })?;
            let guard =
                FailedStartGuard::from_wire(req.expected_created_at, req.expected_start_token);
            state.hydrate().await?;
            let removed = state
                .unregister(&req.crawl_id, guard.as_ref())
                .await?
                .deleted();
            Ok(json!({ "ok": true, "removed": removed }))
        })
    }
}

pub(super) struct PrepareMemberHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for PrepareMemberHandler {
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        let sender = context.sender_member;
        let epoch = context.lead_epoch;
        Box::pin(async move {
            let request: PrepareMemberRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.prepare_member` payload: {error}"),
                    )
                })?;
            let mut answer = json!({ "ok": true, PREPARED_MARKER_CAPABILITY: true });
            let ticket = request.admission.map(|token| {
                answer["admission"] = json!(true);
                StartTicket {
                    sender,
                    epoch,
                    token,
                }
            });
            let id = &request.prepared.run_id;
            let previous = state.admitted_ticket(id);
            if let Some(path) = state.live_folder(id).await {
                if ticket.is_some()
                    && state
                        .registry
                        .read()
                        .prepared
                        .get(id)
                        .is_some_and(|entry| entry.admission == ticket)
                {
                    return Ok(answer);
                }
                return Err(partition_in_use(id, &path));
            }
            state.insert_prepared(request.prepared, ticket, previous.as_ref())?;
            Ok(answer)
        })
    }
}

pub(super) struct ReleaseMemberHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for ReleaseMemberHandler {
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        let sender = context.sender_member;
        let epoch = context.lead_epoch;
        Box::pin(async move {
            let request: ReleaseMemberRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid partition release: {error}"),
                    )
                })?;
            let ticket = StartTicket {
                sender,
                epoch,
                token: request.admission,
            };
            if state.release_start(&request.run_id, &ticket) {
                return Ok(json!({"ok": true}));
            }
            Err(start_conflict(
                request.run_id,
                "Partition start is no longer waiting for this coordinator",
            ))
        })
    }
}

pub(super) struct UnprepareMemberHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for UnprepareMemberHandler {
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        let sender = context.sender_member;
        let epoch = context.lead_epoch;
        Box::pin(async move {
            let req: UnprepareMemberRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.unprepare_member` payload: {error}"),
                )
            })?;
            let ticket = req.admission.map(|token| StartTicket {
                sender,
                epoch,
                token,
            });
            let removed = state.remove_prepared(&req.run_id, ticket.as_ref());
            Ok(json!({ "ok": true, "removed": removed }))
        })
    }
}

pub(super) struct ForwardLinksHandler(pub(super) Arc<State>);

async fn reroute_forwarded_links(
    peer: &Arc<dyn GroupPeer>,
    req: &ForwardLinksRequest,
    current_record: Option<&PartitionedCrawlRecord>,
    reroute: BTreeMap<u32, Vec<ForwardEnvelope>>,
) -> Result<usize, CallError> {
    if reroute.is_empty() {
        return Ok(0);
    }
    let Some(record) = current_record else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "cannot reroute forwarded links without a known Partitioned crawl record",
        ));
    };
    let from_member = peer.member_name().to_owned();
    let mut rerouted = 0_usize;
    for (next_partition, links) in reroute {
        let Some(target_slot) = record.map.slot(next_partition) else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "cannot reroute {} forwarded link(s): target Partition {next_partition} missing from map epoch {}",
                    links.len(),
                    record.map.map_epoch
                ),
            ));
        };
        for link in &links {
            trace_reroute_forward(
                &link.domain_key,
                &from_member,
                &target_slot.member,
                req.partition_map_epoch,
                record.map.map_epoch,
            );
        }
        let count = links.len();
        let reroute_req = ForwardLinksRequest {
            partitioned_crawl_id: req.partitioned_crawl_id.clone(),
            target_partition: target_slot.partition,
            target_run_id: target_slot.run_id.clone(),
            sender_partition: req.target_partition,
            sender_run_epoch: req.sender_run_epoch,
            partition_map_epoch: record.map.map_epoch,
            credits_requested: u32::try_from(count).unwrap_or(16),
            links,
        };
        let payload =
            serde_json::to_value(&reroute_req).expect("invariant: ForwardLinksRequest encodes");
        peer.call_member_extension(
            target_slot.member.clone(),
            target_slot.peer_address.clone(),
            PEER_FORWARD_LINKS.to_owned(),
            payload,
        )
        .await?;
        rerouted += count;
    }
    Ok(rerouted)
}

impl PeerExtensionHandler for ForwardLinksHandler {
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ForwardLinksRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.forward_links` payload: {error}"),
                )
            })?;
            if req.sender_run_epoch == 0 {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "forwarded link batch must carry a positive `sender_run_epoch`",
                ));
            }
            state.hydrate().await?;
            let current_record = state.get_known(&req.partitioned_crawl_id);
            let current_map_epoch = current_record
                .as_ref()
                .map_or(req.partition_map_epoch, |r| r.map.map_epoch);

            let (local_links, reroute) = if let Some(record) = &current_record {
                classify_incoming(&record.map, req.target_partition, req.links.clone())
            } else {
                (req.links.clone(), BTreeMap::new())
            };

            let requests: Vec<goodfetch_crawl::partition::TransferredCrawlRequest> = local_links
                .into_iter()
                .map(|envelope| envelope.request)
                .collect();
            let accepted = if requests.is_empty() {
                0
            } else {
                state.admit_forwarded(&req.target_run_id, requests).await?
            };
            let rerouted =
                reroute_forwarded_links(&context.peer, &req, current_record.as_ref(), reroute)
                    .await?;
            let resp = ForwardLinksResponse {
                accepted,
                rerouted,
                credits_granted: req.credits_requested.max(16),
                current_map_epoch,
            };
            Ok(serde_json::to_value(resp).expect("invariant: ForwardLinksResponse encodes"))
        })
    }
}

pub(super) struct ReadRecordsHandler(pub(super) Arc<State>);

impl PeerExtensionHandler for ReadRecordsHandler {
    fn handle(&self, _context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ReadRecordsRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.read_records` payload: {error}"),
                )
            })?;
            let host = state.host()?;
            let folder = state.resolve_run_folder_for(&host, &req.run_id).await;
            let db_path = folder.join(RUN_FILE);
            let per_major = host.per_major.clone();
            let read_work = move || {
                read_partition_dataset_records_page_offline(
                    &db_path,
                    Some(&per_major),
                    &req.dataset,
                    req.after,
                    req.through,
                    req.wall,
                    req.limit,
                )
            };
            let result = host.task_starter.blocking_threads().run(read_work).await;
            let (records, has_more) = result.map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("reading Partition records failed: {error}"),
                )
            })?;
            Ok(
                serde_json::to_value(ReadRecordsResponse { records, has_more })
                    .expect("invariant: ReadRecordsResponse encodes"),
            )
        })
    }
}
