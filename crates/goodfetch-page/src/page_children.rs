//! A page's out-of-process frames and dedicated workers (ADRs 0014 and
//! 0085): the browser attaches the engine to each one before it runs, on
//! the page's target and on each of its frames' in turn, and each is
//! handed to every handler the page gave, in order, then let run. A
//! frame's own requests pass no interception of its page's target, so the
//! interception holds each before its first request leaves; a dedicated
//! worker's pass its page's, but it waits, as every target the browser
//! attaches does, until the engine lets it run. A child a handler could
//! not hold is never let run: the domain policy fails closed (ADR 0014).
//!
//! One task of the Page's owner follows them all (ADR 0146), so the
//! Page's close ends it, and marks each child gone with it. A page's
//! popups are its browser's to follow, not its own.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::stream::{self, FuturesUnordered, SelectAll, Stream, StreamExt as _};
use goodfetch_engine::CallError;
use goodfetch_engine::tasks::TaskStarter;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

pub(crate) use crate::cdp::ChildKind;
use crate::cdp::{AttachedChild, CdpPage, ChildEvent, ChildEvents, TargetSession};

/// A child of a page the browser attached the engine to, waiting to run.
pub(crate) struct Child {
    pub(crate) kind: ChildKind,
    /// The session of the target it is a child of: the page's, or a frame's.
    pub(crate) parent: TargetSession,
    /// Its own session.
    pub(crate) session: TargetSession,
    /// Its target.
    pub(crate) target: String,
    /// The URL the browser named when it attached it.
    pub(crate) url: String,
    /// Cancelled once the browser detached it, or its page closed.
    pub(crate) gone: CancellationToken,
}

/// What one of a page's parts does with each child before it runs: it
/// answers whether it holds the child as it must, so it may run.
pub(crate) type OnChild =
    Arc<dyn Fn(&Child) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// What one of a page's targets tells of its children, each told with the
/// session of the target that told it.
type Told = Pin<Box<dyn Stream<Item = (TargetSession, ChildEvent)> + Send>>;

/// Follows the out-of-process frames and dedicated workers of the page
/// `cdp` drives from now on, as a task of `tasks`, its owner's, in `span`:
/// each, attached before it runs, is handed to `handlers` in order, then
/// let run once every one of them held it.
///
/// # Errors
///
/// The code of opening a page when the browser refuses to attach.
pub(crate) async fn follow(
    cdp: &CdpPage,
    (tasks, span): (&TaskStarter, &tracing::Span),
    handlers: Vec<OnChild>,
) -> Result<(), CallError> {
    if !cdp.attaches_children() {
        return Ok(());
    }
    let (page, events) = cdp.main_child_events();
    let main_session = page.clone();
    let told = told_by(page, events);
    tasks.spawn(
        following(
            cdp.clone(),
            main_session,
            told,
            handlers.into(),
            tasks.child_token(),
        )
        .instrument(span.clone()),
    );
    cdp.attach_children_opening().await
}

/// What `parent`'s `events` tell, each with `parent`.
fn told_by(parent: TargetSession, events: ChildEvents) -> Told {
    Box::pin(stream::unfold(
        (parent, events),
        |(parent, mut events)| async move {
            let event = events.next().await?;
            Some(((parent.clone(), event), (parent, events)))
        },
    ))
}

/// Reads what the page's target, `page`, and each of its frames' tell of
/// their children, until `token` is cancelled, or every one of them went
/// and every child is let run: each child attached is prepared beside the
/// others, and marked gone once the browser detaches it.
async fn following(
    cdp: CdpPage,
    main_session: TargetSession,
    page: Told,
    handlers: Arc<[OnChild]>,
    token: CancellationToken,
) {
    let mut told = SelectAll::new();
    told.push(page);
    // A frame's own children, which its preparation starts following.
    // Unbounded, yet each preparation sends at most one, and this loop, which
    // alone runs those in `attaching`, empties it each turn: it never holds
    // more than `attaching` did.
    #[expect(
        clippy::disallowed_methods,
        reason = "each in-flight frame preparation sends at most one item and this loop drains it every turn (STYLE.md)"
    )]
    let (frames, mut new_frames) = mpsc::unbounded_channel();
    let mut attaching = FuturesUnordered::new();
    let mut attached: HashMap<TargetSession, CancellationToken> = HashMap::new();
    loop {
        // A preparation hands its frame's events in before it ends.
        while let Ok(frame) = new_frames.try_recv() {
            told.push(frame);
        }
        if told.is_empty() && attaching.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            () = token.cancelled() => return,
            Some(frame) = new_frames.recv() => told.push(frame),
            Some(()) = attaching.next(), if !attaching.is_empty() => {}
            event = told.next(), if !told.is_empty() => match event {
                // Each target went.
                None => {}
                Some((_, ChildEvent::Detached(session))) => {
                    if let Some(gone) = attached.remove(&session) {
                        gone.cancel();
                        attached.retain(|_, child_gone| !child_gone.is_cancelled());
                    }
                }
                Some((parent, ChildEvent::Attached(child))) => {
                    if parent != main_session && !attached.contains_key(&parent) {
                        continue;
                    }
                    let gone = attached.get(&parent).unwrap_or(&token).child_token();
                    attached.insert(child.session.clone(), gone.clone());
                    attaching.push(attach(
                        &cdp,
                        (parent, child, gone),
                        Arc::clone(&handlers),
                        frames.clone(),
                    ));
                }
            },
        }
    }
}

/// Prepares the child `attached` of `parent`, marked gone by `gone`, and
/// lets it run: a frame's own children are followed first, its events
/// handed to `frames`, then every handler takes it in turn.
async fn attach(
    cdp: &CdpPage,
    (parent, attached, gone): (TargetSession, AttachedChild, CancellationToken),
    handlers: Arc<[OnChild]>,
    frames: mpsc::UnboundedSender<Told>,
) {
    let AttachedChild {
        kind,
        session,
        target,
        url,
        waiting,
    } = attached;
    if kind == ChildKind::Frame {
        // Its loop outlives every preparation.
        let _ = frames.send(told_by(session.clone(), cdp.child_events(&session)));
        if let Err(failure) = cdp.attach_children(&session).await {
            tracing::debug!(%failure, "an out-of-process frame went before its own children were followed");
        }
    }
    let child = Child {
        kind,
        parent,
        session,
        target,
        url,
        gone,
    };
    let mut held = true;
    for handler in handlers.iter() {
        held &= handler(&child).await;
    }
    if !held {
        tracing::warn!(
            kind = ?child.kind,
            "a page's child the interception could not hold does not run"
        );
        return;
    }
    if waiting && let Err(failure) = cdp.let_run(&child.session).await {
        tracing::debug!(%failure, "a page's child went before it was let run");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_test_support::runtime;
    use serde_json::{Value, json};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::{Child, OnChild, follow};
    use crate::cdp::CdpPage;
    use crate::cdp::driver::replay::{self, answer};
    use crate::live_run::played_page;
    use crate::sync::Mutex;

    fn attached_iframe(parent_session: &str, child_session: &str, target_id: &str) -> Value {
        json!({
            "sessionId": parent_session,
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": child_session,
                "targetInfo": {
                    "targetId": target_id,
                    "type": "iframe",
                    "title": "",
                    "url": "https://child.test/",
                    "attached": true,
                    "canAccessOpener": false,
                },
                "waitingForDebugger": true,
            },
        })
    }

    fn detached_target(parent_session: &str, child_session: &str) -> Value {
        json!({
            "sessionId": parent_session,
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": child_session },
        })
    }

    /// Detaching a parent OOPIF cancels a mid-attach nested child's derived
    /// `child.gone` token immediately and causes any subsequent attach event
    /// whose parent OOPIF is already gone to be skipped (ADR 0033; #4400).
    #[test]
    fn parent_oopif_detach_cascades_gone_token_and_skips_orphaned_grandchild_attach() {
        runtime().block_on(async {
            let (driver, mut played, mut connection) = played_page();
            let cdp = CdpPage::of(&driver);
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let span = tracing::Span::none();

            let seen_sessions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let child_entered = Arc::new(Notify::new());
            let child_release = Arc::new(Notify::new());
            let child_gone_slot: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));

            let handler: OnChild = {
                let seen = Arc::clone(&seen_sessions);
                let entered = Arc::clone(&child_entered);
                let release = Arc::clone(&child_release);
                let gone_slot = Arc::clone(&child_gone_slot);
                Arc::new(move |child: &Child| {
                    let session = child.session.0.clone();
                    let gone = child.gone.clone();
                    seen.lock().push(session.clone());
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    let gone_slot = Arc::clone(&gone_slot);
                    Box::pin(async move {
                        if session == "S-CHILD" {
                            *gone_slot.lock() = Some(gone);
                            entered.notify_one();
                            release.notified().await;
                        }
                        true
                    })
                })
            };

            let body = async {
                // 1. Start `follow` -> answer main `Target.setAutoAttach`.
                let (follow_res, ()) =
                    tokio::join!(follow(&cdp, (&owner, &span), vec![handler]), async {
                        let cmd = played.command().await;
                        assert_eq!(cmd["method"], "Target.setAutoAttach");
                        assert!(played.send(&[answer(&cmd, json!({}))]).await);
                    });
                follow_res.expect("follow starts");

                // 2. Attach `S-PARENT` under main session.
                assert!(
                    played
                        .send(&[attached_iframe(replay::SESSION, "S-PARENT", "T-PARENT")])
                        .await
                );
                let attach_parent = played.command().await;
                assert_eq!(attach_parent["method"], "Target.setAutoAttach");
                assert_eq!(attach_parent["sessionId"], "S-PARENT");
                assert!(played.send(&[answer(&attach_parent, json!({}))]).await);
                let run_parent = played.command().await;
                assert_eq!(run_parent["method"], "Runtime.runIfWaitingForDebugger");
                assert_eq!(run_parent["sessionId"], "S-PARENT");
                assert!(played.send(&[answer(&run_parent, json!({}))]).await);

                // 3. Attach `S-CHILD` under `S-PARENT`; hold it mid-attach in the handler.
                assert!(
                    played
                        .send(&[attached_iframe("S-PARENT", "S-CHILD", "T-CHILD")])
                        .await
                );
                let attach_child = played.command().await;
                assert_eq!(attach_child["method"], "Target.setAutoAttach");
                assert_eq!(attach_child["sessionId"], "S-CHILD");
                assert!(played.send(&[answer(&attach_child, json!({}))]).await);
                tokio::time::timeout(Duration::from_secs(2), child_entered.notified())
                    .await
                    .expect("S-CHILD handler must start");

                let child_gone = child_gone_slot.lock().clone().expect("child gone captured");
                assert!(!child_gone.is_cancelled());

                // 4. Detach `S-PARENT` while `S-CHILD` is still mid-attach:
                //    `S-CHILD`'s derived `gone` token must cancel immediately!
                assert!(
                    played
                        .send(&[detached_target(replay::SESSION, "S-PARENT")])
                        .await
                );
                tokio::time::timeout(Duration::from_secs(2), child_gone.cancelled())
                    .await
                    .expect("parent OOPIF detach must cancel mid-attach child's gone token");

                // 5. An orphaned grandchild attach arriving for already-detached `S-PARENT`
                //    (or `S-CHILD`) must be skipped without invoking handlers.
                assert!(
                    played
                        .send(&[attached_iframe("S-PARENT", "S-ORPHAN", "T-ORPHAN")])
                        .await
                );
                assert!(
                    played
                        .send(&[attached_iframe("S-CHILD", "S-ORPHAN-2", "T-ORPHAN-2")])
                        .await
                );
                child_release.notify_one();
                // Drain `let_run` for `S-CHILD` if emitted, and yield so loop processes events.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                if let Ok(cmd) =
                    tokio::time::timeout(Duration::from_millis(50), played.command()).await
                {
                    assert_eq!(cmd["sessionId"], "S-CHILD");
                    assert!(played.send(&[answer(&cmd, json!({}))]).await);
                }
                owner.stop().await;
            };

            tokio::select! {
                biased;
                () = body => {}
                () = &mut connection => panic!("played connection ended early"),
            }
            drop((cdp, driver, played));
            connection.await;

            let seen = seen_sessions.lock().clone();
            assert_eq!(
                seen,
                vec!["S-PARENT".to_owned(), "S-CHILD".to_owned()],
                "orphaned attaches under detached parent/child OOPIFs must be skipped"
            );
        });
    }
}
