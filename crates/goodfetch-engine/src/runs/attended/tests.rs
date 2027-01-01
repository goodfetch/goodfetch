//! Unit tests for [`RunAttended`] aggregation and handler-latching semantics.

use std::time::Duration;

use goodfetch_protocol::page::SessionId;

use super::{RunAttended, RunConnectionId};
use crate::sync::StateOwner;

#[test]
fn multiple_attended_sessions_keep_null_or_longest_unwatched_stop() {
    let attended = RunAttended::owned(StateOwner::new(|| {}));
    let s1 = SessionId("run-1:1".to_owned());
    let s2 = SessionId("run-1:2".to_owned());

    let g1 = attended.register_session(s1.clone(), Some(Duration::from_secs(10)));
    assert_eq!(
        attended.unwatched_status().unwatched_stop,
        Some(Duration::from_secs(10))
    );

    let g2 = attended.register_session(s2.clone(), Some(Duration::from_secs(60)));
    assert_eq!(
        attended.unwatched_status().unwatched_stop,
        Some(Duration::from_secs(60))
    );

    let s3 = SessionId("run-1:3".to_owned());
    let g3 = attended.register_session(s3, None);
    assert_eq!(attended.unwatched_status().unwatched_stop, None);

    drop(g3);
    assert_eq!(
        attended.unwatched_status().unwatched_stop,
        Some(Duration::from_secs(60))
    );

    drop(g2);
    assert_eq!(
        attended.unwatched_status().unwatched_stop,
        Some(Duration::from_secs(10))
    );

    drop(g1);
    assert!(!attended.has_open_sessions());
    assert_eq!(
        attended.unwatched_status().unwatched_stop,
        Some(Duration::from_secs(10))
    );
}

#[test]
fn handler_latches_only_when_still_armed_at_connection_closing() {
    let attended = RunAttended::owned(StateOwner::new(|| {}));
    let conn1 = RunConnectionId(1);
    let conn2 = RunConnectionId(2);

    // Armed and cancelled BEFORE closing -> not latched.
    let g1 = attended.arm_program_handler(Some(conn1));
    drop(g1);
    attended.mark_connection_closing(conn1.0);
    assert!(!attended.had_program_handler_on(conn1.0));

    // Armed when closing runs, then dropped during cancel_in_flight -> latched.
    let g2 = attended.arm_program_handler(Some(conn2));
    attended.mark_connection_closing(conn2.0);
    drop(g2);
    assert!(attended.had_program_handler_on(conn2.0));
    assert!(!attended.had_program_handler_on(conn2.0));
}
