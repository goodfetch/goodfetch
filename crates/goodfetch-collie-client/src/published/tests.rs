//! The copy each other reader of the Subscription gets of the failure that
//! ended it (ADR 0078): the same error as the last reader's, so a close's
//! own failure stays the runtime's, never one the engine answered. And the
//! readers whose own calls ended, each let go of a Subscription others read.
//! Covers: story:11-19

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::task::Poll;
use std::time::Duration;

use goodfetch_protocol::connection::{CallCancelledDetails, CancelledBy, ClosedValue};
use goodfetch_protocol::error_code::ErrorCode;
use serde_json::{Map, json};
use tokio::io::duplex;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::{Interest, Membership, Published, Received, copied};
use crate::call_bounds::CallBounds;
use crate::error::Error;
use crate::handler::Streams;
use crate::listener_queue::ListenerQueue;
use crate::rpc;
use crate::transport::Link;

#[test]
fn a_copy_of_the_closes_cancellation_is_the_runtimes_as_the_original() {
    let copy = copied(&Error::cancelled_by_close());

    assert_eq!(
        (copy.code(), copy.is_answer(), copy.is_ended_by_close()),
        (ErrorCode::CALL_CANCELLED, false, true)
    );
    assert_eq!(
        copy.details::<CallCancelledDetails>(),
        Some(CallCancelledDetails {
            by: CancelledBy::Program,
            closed: Some(ClosedValue::Connection),
            person: None,
        })
    );
}

#[test]
fn readers_that_finished_together_all_end_while_another_still_reads() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, _engine) = duplex(1024);
        let published = published_over(client);
        let (_reading, mut open) = join(&published);
        let (first, mut first_taken) = join(&published);
        let (dropped, _) = join(&published);
        let (last, mut last_taken) = join(&published);

        // The Subscription's task runs only once this test waits, so it
        // finds all three at once, one of them already gone.
        first.finish();
        dropped.finish();
        drop(dropped);
        last.finish();
        let ends = tokio::time::timeout(Duration::from_secs(1), async {
            let first = poll_fn(|context| first_taken.poll_recv(context)).await;
            let last = poll_fn(|context| last_taken.poll_recv(context)).await;
            (first, last)
        })
        .await
        .expect("each finished reader is let go");

        assert!(matches!(ends, (None, None)), "{ends:?}");
        let still_open = poll_fn(|context| Poll::Ready(open.poll_recv(context))).await;
        assert!(still_open.is_pending(), "{still_open:?}");
    });
}

/// The published events of a Connection over `io`, whose engine says nothing.
fn published_over(io: tokio::io::DuplexStream) -> Published {
    let (reader, writer) = tokio::io::split(io);
    let (handle, tasks) = (Handle::current(), TaskTracker::new());
    let sender = rpc::start(
        Link::new(reader, writer),
        &handle,
        &tasks,
        Streams::new(None, BTreeMap::new()),
        CallBounds::of(&Map::new()).expect("the default bounds"),
        None,
    );
    Published::new(sender, handle, tasks, ListenerQueue::DEFAULT)
}

/// Joins a reader of one Session's pages.
fn join(published: &Published) -> (Membership, Received) {
    published.join(Interest {
        event: "session.page",
        field: "session_id",
        id: json!("session-1"),
    })
}
