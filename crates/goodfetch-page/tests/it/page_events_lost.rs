//! A Page whose reader fell 4,096 events behind is closed (ADR 0146; ADR
//! 0085's note of 2026-11-10): its call in flight and every later call
//! raise `page_events_lost`, its target closes, so no request it had paused
//! stays paused, and the Run trace records the close once. The whole engine
//! runs over [`CertifiedFakeCdp`] on loopback WebSocket, which floods the
//! page's session as its navigation starts.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::{
    CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, OUTCOME_TARGET, TestEnv,
    capturing_with_exercise,
};
use serde_json::{Map, Value, json};

use crate::session_counts::session::{Client, RUN, dependencies, engine};

/// How many events the browser sends at once on the page's session: far
/// past the 4,096 its reader may hold, so the reader, which takes a share of
/// them each turn while the connection reads many more, falls behind.
const FLOOD: usize = 20_000;

/// Where the program navigates the page.
const URL: &str = "https://a.test/";

/// The request the browser pauses after its flood, whose event the engine
/// never reads.
const PAUSED: &str = "paused-after-the-flood";

/// What the browser saw of the page it flooded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// Whether the engine closed the flooded page's target, which ends the
    /// requests it paused.
    closed: bool,
    /// Whether the engine answered the request paused after the flood.
    answered: bool,
}

/// The flood, then the paused request, on `session` as individual CDP events.
fn flood_messages(session: Option<&str>, frame_id: &str) -> Vec<Value> {
    let event = json!({
        "method": "Animation.animationCanceled",
        "sessionId": session,
        "params": { "id": "animation" },
    });
    let paused = json!({
        "method": "Fetch.requestPaused",
        "sessionId": session,
        "params": {
            "requestId": PAUSED,
            "request": {
                "url": URL,
                "method": "GET",
                "headers": {},
                "initialPriority": "VeryHigh",
                "referrerPolicy": "strict-origin-when-cross-origin",
            },
            "frameId": frame_id,
            "resourceType": "Document",
        },
    });
    let mut events = vec![event; FLOOD];
    events.push(paused);
    events
}

/// What a flooded page's navigation and a later call on it raised, and the
/// codes the Run trace recorded meanwhile, one line each.
struct Flooded {
    navigation: Value,
    later: Value,
    seen: Seen,
    recorded: Vec<String>,
}

/// Opens a page, starts its navigation, which the browser answers with a
/// flood, then calls on the page once the navigation ended.
fn flooded() -> Flooded {
    let home = tempfile::tempdir().expect("the OS gives a temporary folder");
    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(|cmd, cdp| {
            if cmd.method == "Page.navigate" && cmd.params["url"] == URL {
                let frame_id = cmd
                    .session_id
                    .as_deref()
                    .and_then(|sid| cdp.frame_id_for_session(sid))
                    .unwrap_or("TARGET-2")
                    .to_owned();
                return CdpPipeAction::Respond {
                    messages: flood_messages(cmd.session_id.as_deref(), &frame_id),
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    )
    .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let engine = engine(Metrics::none(), launcher);
    let (subscriber, captured) =
        capturing_with_exercise(&[(OUTCOME_TARGET, tracing::Level::TRACE)]);
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let (navigation, later) = tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let client = async {
                let mut client = Client::connected(&dialer).await;
                let settings =
                    Map::from_iter([("browser".to_owned(), json!({ "headless": false }))]);
                client.start_run(settings).await;
                let session = client
                    .call("run.new_session", &json!({ "run_id": RUN }))
                    .await;
                let opened = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = &opened["page_id"];
                let goto = client
                    .start("page.goto", &json!({ "page_id": page_id, "url": URL }))
                    .await;
                let navigation = client.answer(goto).await;
                let evaluate = client
                    .start(
                        "page.evaluate",
                        &json!({ "page_id": page_id, "function": "() => 1" }),
                    )
                    .await;
                let later = client.answer(evaluate).await;
                client.close().await;
                (navigation["error"].clone(), later["error"].clone())
            };
            let dependencies = Dependencies {
                clock: Clock::system(),
                ..dependencies(home.path())
            };
            let (ended, errors) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client,
            );
            ended.expect("the engine got its Connection");
            errors
        })
    });
    let received = fake.received();
    let seen = Seen {
        closed: received
            .iter()
            .any(|cmd| cmd.method == "Target.closeTarget"),
        answered: received
            .iter()
            .any(|cmd| cmd.method.starts_with("Fetch.") && cmd.params["requestId"] == PAUSED),
    };
    fake.shutdown();
    let written = String::from_utf8(captured.written()).expect("the log is UTF-8");
    let recorded = written
        .lines()
        .filter_map(|line| line.split("error_code=").nth(1))
        .map(|code| code.trim_matches('"').to_owned())
        .collect();
    Flooded {
        navigation,
        later,
        seen,
        recorded,
    }
}

/// A Page whose reader fell 4,096 events behind is closed: its navigation in
/// flight and its later call raise `page_events_lost`, naming the page, its
/// target closes, which ends the request it paused that the engine never
/// read, and the Run trace records the close once.
/// Covers: error:page_events_lost
#[test]
fn a_page_that_fell_behind_is_closed_with_page_events_lost() {
    let _env = TestEnv::new();
    let Flooded {
        navigation,
        later,
        seen,
        recorded,
    } = flooded();

    assert_eq!(
        (
            &navigation["data"]["code"],
            &later["data"]["code"],
            &later["data"]["page_id"],
        ),
        (
            &json!("page_events_lost"),
            &json!("page_events_lost"),
            &navigation["data"]["page_id"],
        ),
        "{navigation} {later}"
    );
    assert!(later["data"]["page_id"].is_string(), "{later}");
    assert_eq!(
        (seen.closed, seen.answered),
        (true, false),
        "the page's target closes: {seen:?}"
    );
    assert_eq!(recorded, ["page_events_lost"]);
}
