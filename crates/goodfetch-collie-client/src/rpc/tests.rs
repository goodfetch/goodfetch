//! Connection bookkeeping that cannot be observed on the wire.

use std::sync::{Arc, OnceLock};

use serde_json::Value;
use tokio::sync::oneshot;

use super::{Admission, CallBounds, Calls, Outgoing, OutgoingParams, write_queue};

/// A link with no negotiated cap has no places to hold until a reply.
/// A peer can keep reading requests without ever answering them.
#[test]
fn an_uncapped_link_does_not_accumulate_abandoned_request_ids() {
    goodfetch_test_support::runtime().block_on(async {
        let (writes, mut lines) = write_queue::write_queue();
        let admission = Admission::new(CallBounds::of(&serde_json::Map::new()).unwrap(), &writes);
        let (commands, mut inbox) = admission.mailbox(Arc::new(OnceLock::new()));
        let mut calls = Calls::new(writes, admission);

        for _ in 0..3 {
            let (reply, replied) = oneshot::channel();
            let call = Outgoing {
                method: "engine.info".into(),
                params: OutgoingParams::Owned(Value::Null),
                timeout: None,
                reply,
                notified: None,
                on_sent: None,
                streams_itself: false,
            };
            let id = commands.submit(call, None, false);
            assert!(calls.command(inbox.recv().await));
            drop(lines.next().await.unwrap());
            commands.cancel(id.0.unwrap());
            assert!(calls.command(inbox.recv().await));
            assert!(replied.await.is_err());
        }

        assert_eq!(calls.in_flight, std::collections::BTreeSet::new());
    });
}
