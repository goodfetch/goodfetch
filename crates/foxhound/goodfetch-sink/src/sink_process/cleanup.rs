//! Pure retry-classification and bounded backoff policy for removing a private
//! Sink process `work_dir` during shutdown.

use std::io;
use std::time::Duration;

/// Bounded backoff delays when retrying private `work_dir` removal after a
/// transient OS error (for example, Windows handle closure after
/// `TerminateJobObject` or a dying process-group descendant).
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(25),
    Duration::from_millis(50),
    Duration::from_millis(100),
];

/// Outcome of classifying a failed `work_dir` removal attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CleanupDecision {
    /// The directory is already absent; cleanup is complete.
    Done,
    /// A transient OS error occurred and retry budget remains; wait before retrying.
    RetryAfter(Duration),
    /// The error is non-retryable or the retry budget is exhausted.
    GiveUp,
}

fn is_retryable_remove_dir_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::ResourceBusy
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(32 | 33)) {
        // `ERROR_SHARING_VIOLATION` (32) and `ERROR_LOCK_VIOLATION` (33) can
        // appear briefly after `TerminateJobObject` while Windows releases
        // handles held by terminated child or grandchild processes.
        return true;
    }
    false
}

/// Decides whether removing a private Sink process `work_dir` succeeded
/// vacuously (`NotFound`), should be retried after a bounded backoff delay,
/// or should stop retrying.
pub(super) fn classify_remove_error(attempt: usize, err: &io::Error) -> CleanupDecision {
    if err.kind() == io::ErrorKind::NotFound {
        return CleanupDecision::Done;
    }
    if is_retryable_remove_dir_error(err)
        && let Some(&delay) = RETRY_DELAYS.get(attempt)
    {
        return CleanupDecision::RetryAfter(delay);
    }
    CleanupDecision::GiveUp
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use rstest::rstest;

    use super::{CleanupDecision, classify_remove_error};

    #[rstest]
    #[case::first_attempt(0)]
    #[case::after_prior_retries(5)]
    fn classify_remove_error_treats_not_found_as_done(#[case] attempt: usize) {
        let err = io::Error::new(io::ErrorKind::NotFound, "already removed");
        assert_eq!(classify_remove_error(attempt, &err), CleanupDecision::Done);
    }

    #[rstest]
    #[case::attempt_0_directory_not_empty(
        0,
        io::ErrorKind::DirectoryNotEmpty,
        CleanupDecision::RetryAfter(Duration::from_millis(5))
    )]
    #[case::attempt_1_permission_denied(
        1,
        io::ErrorKind::PermissionDenied,
        CleanupDecision::RetryAfter(Duration::from_millis(10))
    )]
    #[case::attempt_2_resource_busy(
        2,
        io::ErrorKind::ResourceBusy,
        CleanupDecision::RetryAfter(Duration::from_millis(25))
    )]
    #[case::attempt_3_permission_denied(
        3,
        io::ErrorKind::PermissionDenied,
        CleanupDecision::RetryAfter(Duration::from_millis(50))
    )]
    #[case::attempt_4_directory_not_empty(
        4,
        io::ErrorKind::DirectoryNotEmpty,
        CleanupDecision::RetryAfter(Duration::from_millis(100))
    )]
    #[case::attempt_5_exhausts_retry_budget(
        5,
        io::ErrorKind::PermissionDenied,
        CleanupDecision::GiveUp
    )]
    #[case::attempt_6_remains_exhausted(6, io::ErrorKind::ResourceBusy, CleanupDecision::GiveUp)]
    fn classify_remove_error_retries_transient_errors_with_bounded_backoff(
        #[case] attempt: usize,
        #[case] kind: io::ErrorKind,
        #[case] expected: CleanupDecision,
    ) {
        let err = io::Error::new(kind, "transient cleanup error");
        assert_eq!(classify_remove_error(attempt, &err), expected);
    }

    #[rstest]
    #[case::invalid_input(io::ErrorKind::InvalidInput)]
    #[case::other(io::ErrorKind::Other)]
    fn classify_remove_error_gives_up_immediately_on_non_retryable_errors(
        #[case] kind: io::ErrorKind,
    ) {
        let err = io::Error::new(kind, "non-retryable cleanup error");
        assert_eq!(classify_remove_error(0, &err), CleanupDecision::GiveUp);
    }

    #[cfg(windows)]
    #[rstest]
    #[case::sharing_violation_first_attempt(
        0,
        32,
        CleanupDecision::RetryAfter(Duration::from_millis(5))
    )]
    #[case::lock_violation_second_attempt(
        1,
        33,
        CleanupDecision::RetryAfter(Duration::from_millis(10))
    )]
    #[case::sharing_violation_exhausted(5, 32, CleanupDecision::GiveUp)]
    #[case::invalid_parameter_gives_up(0, 87, CleanupDecision::GiveUp)]
    fn classify_remove_error_handles_windows_sharing_and_lock_violations(
        #[case] attempt: usize,
        #[case] raw_os_error: i32,
        #[case] expected: CleanupDecision,
    ) {
        let err = io::Error::from_raw_os_error(raw_os_error);
        assert_eq!(classify_remove_error(attempt, &err), expected);
    }

    #[cfg(not(windows))]
    #[rstest]
    #[case::unix_errno_32_epipe(32)]
    #[case::unix_errno_33_edom(33)]
    fn classify_remove_error_does_not_retry_unix_errno_32_or_33(#[case] raw_os_error: i32) {
        let err = io::Error::from_raw_os_error(raw_os_error);
        assert_eq!(classify_remove_error(0, &err), CleanupDecision::GiveUp);
    }
}
