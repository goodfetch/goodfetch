//! Per-read and per-mutation caller authorization for batch operations
//! (ADR 0149, spec #4753, #4819, #4820).
//!
//! Every batch read (`batch.deliver`, `batch.snapshot`) and batch mutation
//! (`batch.append`, `batch.retry`) reauthorizes the caller against `batch_meta`
//! before disclosing any batch metadata, cursor errors, or committed deliveries,
//! without touching `E1.store_reads` on local Attached engines.

use goodfetch_engine::accounts::Principal;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::run::{RUN_NOT_FOUND, RunDetails, RunId};

use super::ledger::BatchMeta;

/// Local OS-user principal identifier matching `accounts::Principal::OsUser`.
pub(crate) const PRINCIPAL_OS_USER: &str = "os_user";

/// Remote token-holder principal identifier matching `accounts::Principal::TokenHolder`.
pub(crate) const PRINCIPAL_TOKEN_HOLDER: &str = "token_holder";

/// Caller authority derived in-memory from [`CallContext`] (zero store reads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallerAuthority {
    pub(crate) principal: &'static str,
    pub(crate) account_id: Option<String>,
}

impl CallerAuthority {
    /// Derives caller authority from the active connection's [`CallContext`].
    #[must_use]
    pub(crate) fn from_context(context: &CallContext) -> Self {
        let principal = match context.principal() {
            Some(Principal::OsUser) => PRINCIPAL_OS_USER,
            Some(Principal::TokenHolder | Principal::NamedToken(_)) => PRINCIPAL_TOKEN_HOLDER,
            None => {
                if context.exposed() || context.behind_gateway() {
                    PRINCIPAL_TOKEN_HOLDER
                } else {
                    PRINCIPAL_OS_USER
                }
            }
        };
        Self {
            principal,
            account_id: None,
        }
    }
}

/// Checks whether `caller` is authorized to read or mutate the batch described
/// by `meta`. Refuses foreign, missing, or principal-mismatched batches with
/// `run_not_found` before revealing any batch details or cursor state.
///
/// # Errors
///
/// Returns `run_not_found` when `meta` is absent or does not match `caller`.
pub(crate) fn authorize_batch(
    run_id: &RunId,
    meta: Option<&BatchMeta>,
    caller: &CallerAuthority,
) -> Result<(), CallError> {
    let Some(meta) = meta else {
        return Err(batch_not_found(run_id));
    };
    if meta.owner_principal != caller.principal {
        return Err(batch_not_found(run_id));
    }
    if meta.owner_account_id.is_some() && meta.owner_account_id != caller.account_id {
        return Err(batch_not_found(run_id));
    }
    Ok(())
}

/// Uniform non-disclosing `run_not_found` refusal for absent, non-batch,
/// erased, or foreign batches.
#[must_use]
pub(crate) fn batch_not_found(run_id: &RunId) -> CallError {
    CallError::new(
        &RUN_NOT_FOUND,
        format!("No accessible batch Run `{run_id}` was found."),
        &RunDetails {
            run_id: run_id.clone(),
            path: None,
        },
    )
}
