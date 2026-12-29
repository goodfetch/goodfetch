//! Shared `CallError` builders for Daemon group operations and peer handlers
//! (ADR 0055).

use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::group::{
    FORMER_LEAD_RUNNING, GROUP_MEMBER_UNKNOWN, GROUP_MEMBER_UNREACHABLE, GROUP_RE_REPORTING,
    LEAD_CANNOT_LEAVE, LEAD_UNCONFIRMED, LeadEpoch, MEMBERSHIP_CHANGE_BLOCKED, NOT_LEAD_DAEMON,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::authority::GroupMemberName;
use super::protection::ProtectionRefusal;
use super::store::{self, Revocation};
use crate::CallError;
use crate::user_store::UserStoreError;

/// The revocation list number after revoking `name`, or the error it refuses
/// as the store answers `revocation`.
///
/// # Errors
///
/// `not_lead_daemon` off the Lead Daemon, `lead_cannot_leave` for the Lead
/// Daemon's own name and `group_member_unknown` for a name the group has
/// no Group member of.
pub(super) fn revoked(revocation: Revocation, name: &GroupMemberName) -> Result<u64, CallError> {
    match revocation {
        Revocation::Revoked(number) => Ok(number),
        Revocation::NotLead => Err(not_lead()),
        Revocation::Lead => Err(lead_cannot_leave()),
        Revocation::Unknown => Err(CallError::new(
            &GROUP_MEMBER_UNKNOWN,
            format!(
                "The Daemon group has no Group member named `{}`: it left, was revoked, or never joined.",
                name.as_str()
            ),
            &(),
        )),
    }
}

/// The refusal of the Lead Daemon's leaving or revocation.
pub(super) fn lead_cannot_leave() -> CallError {
    CallError::new(
        &LEAD_CANNOT_LEAVE,
        "The Lead Daemon cannot leave its Daemon group, nor be revoked from it: promote another Group member to Lead Daemon first.",
        &(),
    )
}

/// The refusal of a Daemon that keeps no group's authority.
pub(super) fn not_lead() -> CallError {
    CallError::new(
        &NOT_LEAD_DAEMON,
        "This Daemon is not a Daemon group's Lead Daemon; run `group token` on the Lead Daemon, or `group init` to form a group here.",
        &(),
    )
}

/// The refusal of a Lead Daemon that has not yet confirmed its lead epoch.
pub(super) fn lead_unconfirmed(
    lead_epoch: LeadEpoch,
    confirmed_by: usize,
    total_members: usize,
) -> CallError {
    CallError::new(
        &LEAD_UNCONFIRMED,
        format!(
            "The Lead Daemon has not yet confirmed lead epoch {} ({confirmed_by} of {total_members} last-known Group members reached): wait for a majority, or run `group lead --confirm` once no other Lead Daemon runs.",
            lead_epoch.get()
        ),
        &(),
    )
}

/// The refusal of a promotion when the former Lead Daemon is not confirmed
/// stopped or still answers as Lead Daemon.
pub(super) fn former_lead_running(message: impl Into<String>) -> CallError {
    CallError::new(&FORMER_LEAD_RUNNING, message.into(), &())
}

/// The refusal of a Slice grant while a promoted Lead Daemon is still waiting
/// for Group members to re-report their retained state.
pub(super) fn group_re_reporting(pending: &[String]) -> CallError {
    CallError::new(
        &GROUP_RE_REPORTING,
        format!(
            "The promoted Lead Daemon is still waiting for Group members to re-report before granting Slices (pending: {}).",
            pending.join(", ")
        ),
        &(),
    )
}

/// The refusal of a membership change on a promoted Lead Daemon before a
/// strict majority of the previous membership has durably recorded its epoch.
pub(super) fn membership_change_blocked(
    lead_epoch: LeadEpoch,
    recorded_by: usize,
    previous_total: usize,
) -> CallError {
    CallError::new(
        &MEMBERSHIP_CHANGE_BLOCKED,
        format!(
            "The promoted Lead Daemon cannot change group membership at lead epoch {} until a strict majority of the previous membership has recorded it ({recorded_by} of {previous_total} recorded).",
            lead_epoch.get()
        ),
        &(),
    )
}

/// Maps a [`ProtectionRefusal`] to its wire [`CallError`].
pub(super) fn protection_refusal(refusal: ProtectionRefusal) -> CallError {
    match refusal {
        ProtectionRefusal::NotLead => not_lead(),
        ProtectionRefusal::Recovering {
            pending_members, ..
        } => group_re_reporting(&pending_members),
        ProtectionRefusal::InsufficientReplication {
            store,
            version,
            acked_by,
            total_members,
        } => CallError::new(
            &GROUP_MEMBER_UNREACHABLE,
            format!(
                "Control-state change `{store}` version {version} could not be confirmed across a strict majority of Group members ({acked_by} of {total_members} persisted): wait for Group members to become reachable and retry."
            ),
            &(),
        ),
    }
}

/// The refusal when waiting for control-state protection is cancelled.
pub(super) fn protection_cancelled() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "Waiting for control-state protection across Group members was cancelled before a strict majority persisted the change.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

/// The failure of a call this Daemon could not finish: `error` is its
/// own, not the caller's.
pub(super) fn internal(error: &dyn std::fmt::Display) -> CallError {
    CallError::protocol(ProtocolFailure::InternalError, error.to_string())
}

/// The error a call answers when the store fails it.
pub(super) fn store_failed(error: &UserStoreError) -> CallError {
    match error {
        UserStoreError::Format {
            found,
            compatibility,
            ..
        } => crate::call_error::format_refusal(&store::GROUP_STORE, found, *compatibility),
        _ => CallError::protocol(ProtocolFailure::InternalError, error.to_string()),
    }
}
