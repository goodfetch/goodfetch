//! An uncapped peer can keep reading requests without ever answering them.

use std::collections::BTreeMap;
use std::time::Duration;

use goodfetch_protocol::engine::ENGINE_INFO;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use super::{Outgoing, OutgoingParams, start};
use crate::call_bounds::CallBounds;
use crate::handler::Streams;
use crate::transport::Link;

#[test]
fn abandoning_an_uncapped_call_releases_its_waiter_without_a_reply() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, peer) = tokio::io::duplex(8192);
        let (reader, writer) = tokio::io::split(client);
        let mut lines = BufReader::new(peer).lines();
        let tracker = TaskTracker::new();
        let settings = json!({"connection": {"max_pending_calls": 1}});
        let sender = start(
            Link::new(reader, writer),
            &tokio::runtime::Handle::current(),
            &tracker,
            Streams::new(None, BTreeMap::new()),
            CallBounds::of(settings.as_object().unwrap()).unwrap(),
            None,
        );

        for _ in 0..3 {
            let (reply, replied) = oneshot::channel();
            let call = Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({})),
                timeout: None,
                reply,
                notified: None,
                on_sent: None,
                streams_itself: false,
            };
            let id = sender.call_noted(call, false);
            let admitted = id.get().expect("the preceding call released its place");
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], ENGINE_INFO.name);
            assert_eq!(request["id"], admitted);
            sender.cancel_call(&id);
            assert!(
                tokio::time::timeout(Duration::from_secs(1), replied)
                    .await
                    .expect("an abandoned call waited for the peer")
                    .is_err()
            );
        }

        sender.close();
        tracker.close();
        tracker.wait().await;
        assert!(lines.next_line().await.unwrap().is_none());
    });
}
