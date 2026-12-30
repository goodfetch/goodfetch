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
            run: None,
            data: super::EventData::encode(
                &Value::Null,
                &goodfetch_counted_work::CountedWork::default(),
            ),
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

/// Decoupling owning `Run ID` matching from `scope` lets `session.page`
/// (`SessionId` scope) and `page.download` (`PageId` scope) reach
/// `events.subscribe { run_id }` live and on `after` replay, stay isolated
/// from other Runs, preserve ADR 0092 `hold_scope_from_models` on their
/// `scope`, preserve telemetry coalescing by `scope`, and preserve
/// `Row::MessageEncodes` (one encode per published event; zero when telemetry
/// is withheld with no non-model subscriber).
#[test]
fn publish_for_run_decouples_run_matching_from_scope_holds_coalescing_and_encodes() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::events::{LastRead, Position};
    use goodfetch_protocol::page::session_pages::SESSION_PAGE;
    use goodfetch_protocol::page::{PAGE_DOWNLOAD, PageDownload, PageId, PageOpened, SessionId};
    use goodfetch_protocol::run::{RUN_PROGRESS, RunId};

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

        let run_a = RunId::parse("run-events-a").unwrap();
        let run_b = RunId::parse("run-events-b").unwrap();
        let session_a = SessionId("sess-a".to_owned());
        let page_a = PageId("page-a".to_owned());

        let mut run_a_program = events
            .subscribe_for_run(None, Some(run_a.clone()), false, false)
            .await
            .unwrap();
        let mut run_a_model = events
            .subscribe_for_run(None, Some(run_a.clone()), false, true)
            .await
            .unwrap();
        let mut other_run_program = events
            .subscribe_for_run(None, Some(run_b.clone()), false, false)
            .await
            .unwrap();

        // Marker before Run-child events for `after` replay.
        events
            .publish(
                &PAGE_DOWNLOAD,
                Some(run_a.as_str()),
                &serde_json::json!({ "marker": 0 }),
            )
            .await;
        let marker = run_a_program.next(4).await.unwrap();
        let _ = run_a_model.next(4).await.unwrap();
        let before_pos = marker[0].position;

        // 1. `session.page` published with `SessionId` scope and owning `run_a`.
        let encodes_before = work.read(Row::MessageEncodes);
        events
            .publish_for_run(
                &SESSION_PAGE,
                &run_a,
                Some(&session_a.0),
                &PageOpened {
                    page_id: page_a.clone(),
                    session_id: session_a.clone(),
                },
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);

        let prog_ev = run_a_program.next(4).await.unwrap();
        assert_eq!(prog_ev.len(), 1);
        assert_eq!(prog_ev[0].event, SESSION_PAGE.name);
        let model_ev = run_a_model.next(4).await.unwrap();
        assert_eq!(model_ev.len(), 1);
        assert_eq!(model_ev[0].event, SESSION_PAGE.name);

        // 2. ADR 0092 model hold on `PageId` withholds `page.download` from
        // model subscribers while still delivering to non-model `run_a` subscribers.
        let hold = events.hold_scope_from_models(&page_a.0);
        let encodes_before = work.read(Row::MessageEncodes);
        events
            .publish_for_run(
                &PAGE_DOWNLOAD,
                &run_a,
                Some(&page_a.0),
                &PageDownload {
                    page_id: page_a.clone(),
                    download_id: goodfetch_protocol::download::DownloadId("dl-secret".to_owned()),
                    url: "https://example.test/secret.pdf".to_owned(),
                    suggested_filename: "secret.pdf".to_owned(),
                },
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes), encodes_before + 1);
        let prog_dl = run_a_program.next(4).await.unwrap();
        assert_eq!(prog_dl.len(), 1);
        assert_eq!(prog_dl[0].event, PAGE_DOWNLOAD.name);
        assert!(prog_dl[0].data.json().contains("secret.pdf"));

        assert_eq!(hold.finish(), 1);

        events
            .publish_for_run(
                &PAGE_DOWNLOAD,
                &run_a,
                Some(&page_a.0),
                &PageDownload {
                    page_id: page_a.clone(),
                    download_id: goodfetch_protocol::download::DownloadId("dl-public".to_owned()),
                    url: "https://example.test/public.pdf".to_owned(),
                    suggested_filename: "public.pdf".to_owned(),
                },
            )
            .await;
        let prog_dl2 = run_a_program.next(4).await.unwrap();
        assert_eq!(prog_dl2.len(), 1);
        assert!(prog_dl2[0].data.json().contains("public.pdf"));
        let model_dl2 = run_a_model.next(4).await.unwrap();
        assert_eq!(model_dl2.len(), 1);
        assert!(model_dl2[0].data.json().contains("public.pdf"));
        assert!(!model_dl2[0].data.json().contains("secret.pdf"));

        // Publish a marker for `run_b` to prove `other_run_program` received none of `run_a`'s events.
        events
            .publish(
                &PAGE_DOWNLOAD,
                Some(run_b.as_str()),
                &serde_json::json!({ "run": "b" }),
            )
            .await;
        let b_evs = other_run_program.next(4).await.unwrap();
        assert_eq!(b_evs.len(), 1);
        assert!(b_evs[0].data.json().contains("\"run\":\"b\""));

        // 3. `after` replay for `run_a` (program vs model) and `run_b`.
        let after = Some(LastRead {
            engine_instance: instance,
            position: Position(before_pos.0),
        });
        let mut replay_prog = events
            .subscribe_for_run(after.clone(), Some(run_a.clone()), false, false)
            .await
            .unwrap();
        let replayed = replay_prog.next(8).await.unwrap();
        let names: Vec<&str> = replayed.iter().map(|e| e.event).collect();
        assert_eq!(
            names,
            vec![SESSION_PAGE.name, PAGE_DOWNLOAD.name, PAGE_DOWNLOAD.name]
        );

        let mut replay_model = events
            .subscribe_for_run(after.clone(), Some(run_a.clone()), false, true)
            .await
            .unwrap();
        let replayed_model = replay_model.next(8).await.unwrap();
        let model_names: Vec<&str> = replayed_model.iter().map(|e| e.event).collect();
        assert_eq!(model_names, vec![SESSION_PAGE.name, PAGE_DOWNLOAD.name]);
        assert!(replayed_model[1].data.json().contains("public.pdf"));

        let mut replay_b = events
            .subscribe_for_run(after, Some(run_b.clone()), false, false)
            .await
            .unwrap();
        let replayed_b = replay_b.next(8).await.unwrap();
        assert_eq!(replayed_b.len(), 1);
        assert!(replayed_b[0].data.json().contains("\"run\":\"b\""));

        // 4. Telemetry coalesces strictly by `scope`, not by `run_id`.
        events
            .publish_for_run(
                &RUN_PROGRESS,
                &run_a,
                Some("scope-1"),
                &serde_json::json!({ "n": 1 }),
            )
            .await;
        events
            .publish_for_run(
                &RUN_PROGRESS,
                &run_a,
                Some("scope-2"),
                &serde_json::json!({ "n": 2 }),
            )
            .await;
        events
            .publish_for_run(
                &RUN_PROGRESS,
                &run_a,
                Some("scope-1"),
                &serde_json::json!({ "n": 3 }),
            )
            .await;
        let coalesced = run_a_program.next(4).await.unwrap();
        assert_eq!(coalesced.len(), 2);
        assert_eq!(coalesced[0].dropped, 0);
        assert!(coalesced[0].data.json().contains("\"n\":2"));
        assert_eq!(coalesced[1].dropped, 1);
        assert!(coalesced[1].data.json().contains("\"n\":3"));

        // 5. With only model subscribers and a held scope, telemetry via
        // `publish_for_run` performs zero `Row::MessageEncodes`.
        drop((run_a_program, other_run_program, replay_prog, replay_b));
        let _ = events
            .non_model_subscribed
            .clone()
            .wait_for(|&sub| !sub)
            .await;
        let encodes_before = work.read(Row::MessageEncodes);
        let hold2 = events.hold_scope_from_models("scope-held");
        events
            .publish_for_run(
                &RUN_PROGRESS,
                &run_a,
                Some("scope-held"),
                &serde_json::json!({ "k": 1 }),
            )
            .await;
        assert_eq!(work.read(Row::MessageEncodes), encodes_before);
        let _ = hold2.finish();

        owner.stop().await;
    });
}
