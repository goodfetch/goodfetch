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
            data: super::EventData::encode(
                &Value::Null,
                &goodfetch_counted_work::CountedWork::default(),
            ),
            model_data: None,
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
