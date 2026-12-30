use futures_util::FutureExt as _;
use goodfetch_protocol::connection::EngineInstance;
use goodfetch_protocol::governor::SYSTEM_INFO;
use serde_json::Value;
use tokio::sync::oneshot;

use super::{Command, Events, EventsOptions, Publish};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// A publish whose command reached the stream's mailbox under a permit
/// taken just before the stream stopped, as a publisher on another worker
/// sends one while the engine's owner stops, lands after the mailbox was
/// emptied: the stream never reads it, and the channel keeps it while any
/// handle lives. Waiting for its acceptance still ends with the stream, so
/// a task that publishes, such as the governor's sample reports, lets the
/// engine's owner stop.
#[test]
fn waiting_for_a_command_the_stopped_stream_never_read_ends_with_the_stream() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("0123456789abcdef"),
            &owner,
            goodfetch_counted_work::CountedWork::default(),
        );
        let permit = events.commands.reserve().await.unwrap();
        owner.stop().await;
        let (accepted, acceptance) = oneshot::channel();
        permit.send(Command::Publish(Publish {
            event: &SYSTEM_INFO,
            scope: None,
            coalesce_key: None,
            data: super::NonModelPayload::Encoded(super::EventData::encode(
                &Value::Null,
                &goodfetch_counted_work::CountedWork::default(),
            )),
            model_data: super::ModelPayload::Same,
            fold: None,
            accepted,
        }));

        assert_eq!(events.answered(acceptance).now_or_never(), Some(None));
    });
}

/// While a scope (such as a paused Page ID) is held from model Clients,
/// events published on that scope reach non-model subscribers and never reach
/// model subscribers (live or on `after` replay), and withheld events when no
/// non-model subscriber listens are never encoded (`E1.encodes`).
#[test]
fn held_scope_withholds_events_from_model_subscribers_without_extra_encodes() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::events::{LastRead, Position};
    use goodfetch_protocol::page::PAGE_DOWNLOAD;

    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work = CountedWork::default();
        let instance = EngineInstance::new("0123456789abcdef");
        let events = Events::start(
            EventsOptions::default(),
            instance.clone(),
            &owner,
            work.clone(),
        );

        let mut model = events
            .subscribe_for_run(None, None, false, true)
            .await
            .unwrap();
        let mut program = events
            .subscribe_for_run(None, None, false, false)
            .await
            .unwrap();

        // Publish a marker before the hold so we have a known `after` position.
        events
            .publish(
                &PAGE_DOWNLOAD,
                Some("page-1"),
                &serde_json::json!({ "seq": 1 }),
            )
            .await;
        let before_model = model.next(4).await.unwrap();
        let before_program = program.next(4).await.unwrap();
        assert_eq!(before_model.len(), 1);
        assert_eq!(before_program.len(), 1);
        let before_pos = before_model[0].position;

        // Hold `page-1` from models: `program` receives it, `model` does not.
        let hold = events.hold_scope_from_models("page-1");
        events
            .publish(
                &PAGE_DOWNLOAD,
                Some("page-1"),
                &serde_json::json!({ "seq": 2, "secret": "during-pause" }),
            )
            .await;
        let got_program = program.next(4).await.unwrap();
        assert_eq!(got_program.len(), 1);
        assert!(got_program[0].data.json().contains("during-pause"));

        // Release hold and publish after-pause event: `model` sees ONLY seq 3.
        let withheld = hold.finish();
        assert_eq!(withheld, 1);
        events
            .publish(
                &PAGE_DOWNLOAD,
                Some("page-1"),
                &serde_json::json!({ "seq": 3 }),
            )
            .await;
        let after_model = model.next(4).await.unwrap();
        assert_eq!(after_model.len(), 1);
        assert!(after_model[0].data.json().contains("\"seq\":3"));
        assert!(!after_model[0].data.json().contains("during-pause"));

        // A model replaying from `before_pos` also skips the withheld event.
        let mut replayed_model = events
            .subscribe_for_run(
                Some(LastRead {
                    engine_instance: instance,
                    position: Position(before_pos.0),
                }),
                None,
                false,
                true,
            )
            .await
            .unwrap();
        let replayed = replayed_model.next(4).await.unwrap();
        assert_eq!(replayed.len(), 1);
        assert!(replayed[0].data.json().contains("\"seq\":3"));

        // With ONLY model subscribers and a held scope, a telemetry event is
        // never encoded (`Row::MessageEncodes` stays unchanged).
        drop(program);
        let _ = events
            .non_model_subscribed
            .clone()
            .wait_for(|&sub| !sub)
            .await;
        let encodes_before = work.read(Row::MessageEncodes);
        let hold2 = events.hold_scope_from_models("page-1");
        events
            .publish(
                &goodfetch_protocol::run::RUN_PROGRESS,
                Some("page-1"),
                &serde_json::json!({ "step": 1 }),
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes), encodes_before);
        let _ = hold2.finish();

        owner.stop().await;
    });
}

#[test]
fn credits_try_spend_returns_zero_when_semaphore_closed_with_permits() {
    let credits = super::Credits::new();
    credits.grant(5);
    assert_eq!(credits.try_spend(2), 2);
    // Closing the underlying semaphore leaves `available_permits() == 3`,
    // which previously caused an infinite spin loop in `try_spend`.
    credits.0.close();
    assert_eq!(credits.try_spend(2), 0);
}

/// Regression test for B2 (`publish_with_model_redaction`):
/// 1. When `!model_subscribed`, `OmitForModels` skips racing `for_model`
///    subscribers (never falling back to unredacted `data`) with 0 extra encodes.
/// 2. When ONLY `for_model` subscriber(s) exist, only 1 E1 encode occurs.
/// 3. `EventClass::Lossless` is explicitly rejected (0 encodes, 0 delivery).
/// 4. `scope = run_id` matches `subscribe_for_run(Some(run_id))`, while
///    `coalesce_key = session_id` coalesces per Session within the same Run.
#[test]
fn publish_with_model_redaction_prevents_toctou_leak_avoids_double_encode_rejects_lossless_and_matches_run_filter()
 {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::page::PAGE_DOWNLOAD;
    use goodfetch_protocol::page::attended::SESSION_CONTROL_EVENT;
    use goodfetch_protocol::run::RunId;

    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work = CountedWork::default();
        let events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("0123456789abcdef"),
            &owner,
            work.clone(),
        );

        let run1 = RunId::parse("run-b2-1").unwrap();
        let run2 = RunId::parse("run-b2-2").unwrap();

        // 1) TOCTOU guard: even if a `for_model` subscriber is present when a
        // `Publish` with `ModelPayload::OmitForModels` reaches the stream
        // (simulating a model subscribing between publish-time check and
        // `Stream::accept_telemetry`), the model subscriber MUST NOT receive
        // unredacted `data`, while the non-model subscriber receives it.
        let mut program_run1 = events
            .subscribe_for_run(None, Some(run1.clone()), false, false)
            .await
            .unwrap();
        let mut racing_model = events
            .subscribe_for_run(None, Some(run1.clone()), false, true)
            .await
            .unwrap();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        events
            .commands
            .send(Command::Publish(Publish {
                event: &SESSION_CONTROL_EVENT,
                scope: Some(super::EventScope::Shared(std::sync::Arc::from("run-b2-1"))),
                coalesce_key: Some(std::sync::Arc::from("s-1")),
                data: super::NonModelPayload::Encoded(super::EventData::encode(
                    &serde_json::json!({ "holder": "alice-secret", "acting": "person" }),
                    &work,
                )),
                model_data: super::ModelPayload::OmitForModels,
                fold: None,
                accepted: accepted_tx,
            }))
            .await
            .unwrap();
        accepted_rx.await.unwrap();

        let got_program = program_run1.next(4).await.unwrap();
        assert_eq!(got_program.len(), 1);
        assert!(got_program[0].data.json().contains("alice-secret"));

        // Publish a normal redacted event afterwards and verify `racing_model`
        // NEVER received the omitted unredacted payload before it.
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-1"),
                &serde_json::json!({ "holder": "alice-secret", "acting": "person", "pos": 2 }),
                &serde_json::json!({ "acting": "person", "pos": 2 }),
            )
            .await;
        let got_model = racing_model.next(4).await.unwrap();
        assert_eq!(got_model.len(), 1);
        assert!(!got_model[0].data.json().contains("alice-secret"));
        assert!(got_model[0].data.json().contains("\"pos\":2"));
        let _ = program_run1.next(4).await.unwrap();

        // 2) Only non-model subscriber: exactly 1 E1 encode (0 extra for model).
        drop(racing_model);
        let _ = events.model_subscribed.clone().wait_for(|&sub| !sub).await;
        let encodes_before = work.read(Row::MessageEncodes);
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-1"),
                &serde_json::json!({ "holder": "alice", "pos": 3 }),
                &serde_json::json!({ "pos": 3 }),
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes) - encodes_before, 1);
        let _ = program_run1.next(4).await.unwrap();

        // 3) Only model subscriber: exactly 1 E1 encode (NO double-encode!).
        drop(program_run1);
        let _ = events
            .non_model_subscribed
            .clone()
            .wait_for(|&sub| !sub)
            .await;
        let mut model_only = events
            .subscribe_for_run(None, Some(run1.clone()), false, true)
            .await
            .unwrap();
        let encodes_before = work.read(Row::MessageEncodes);
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-1"),
                &serde_json::json!({ "holder": "bob-secret", "pos": 4 }),
                &serde_json::json!({ "acting": "person", "pos": 4 }),
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes) - encodes_before, 1);
        let got = model_only.next(4).await.unwrap();
        assert_eq!(got.len(), 1);
        assert!(!got[0].data.json().contains("bob-secret"));
        assert!(got[0].data.json().contains("\"pos\":4"));

        // 4) Lossless event is explicitly rejected (0 encodes, 0 delivery).
        let encodes_before = work.read(Row::MessageEncodes);
        events
            .publish_with_model_redaction(
                &PAGE_DOWNLOAD,
                Some("run-b2-1"),
                None,
                &serde_json::json!({ "secret": "leak" }),
                &serde_json::json!({ "safe": true }),
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes), encodes_before);

        // 5) `run_id` filter matches `run1`, excludes `run2`, and coalesces per
        // `session_id` without clobbering another Session in the same Run.
        let mut sub_run1 = events
            .subscribe_for_run(None, Some(run1), false, false)
            .await
            .unwrap();
        let mut sub_run2 = events
            .subscribe_for_run(None, Some(run2), false, false)
            .await
            .unwrap();
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-1"),
                &serde_json::json!({ "session_id": "s-1", "pos": 10 }),
                &serde_json::json!({ "session_id": "s-1", "pos": 10 }),
            )
            .await;
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-1"),
                &serde_json::json!({ "session_id": "s-1", "pos": 11 }),
                &serde_json::json!({ "session_id": "s-1", "pos": 11 }),
            )
            .await;
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-1"),
                Some("s-2"),
                &serde_json::json!({ "session_id": "s-2", "pos": 1 }),
                &serde_json::json!({ "session_id": "s-2", "pos": 1 }),
            )
            .await;
        let batch = sub_run1.next(8).await.unwrap();
        assert_eq!(batch.len(), 2, "two Sessions in one Run must not coalesce");
        assert!(batch[0].data.json().contains("\"session_id\":\"s-1\""));
        assert!(batch[0].data.json().contains("\"pos\":11"));
        assert_eq!(batch[0].dropped, 1);
        assert!(batch[1].data.json().contains("\"session_id\":\"s-2\""));
        assert_eq!(batch[1].dropped, 0);

        // `run2` received nothing from `run1`.
        events
            .publish_with_model_redaction(
                &SESSION_CONTROL_EVENT,
                Some("run-b2-2"),
                Some("s-other"),
                &serde_json::json!({ "session_id": "s-other", "pos": 1 }),
                &serde_json::json!({ "session_id": "s-other", "pos": 1 }),
            )
            .await;
        let run2_batch = sub_run2.next(4).await.unwrap();
        assert_eq!(run2_batch.len(), 1);
        assert!(
            run2_batch[0]
                .data
                .json()
                .contains("\"session_id\":\"s-other\"")
        );

        owner.stop().await;
    });
}
