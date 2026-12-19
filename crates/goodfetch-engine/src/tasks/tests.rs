use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::{CountedWork, Row};
use rstest::rstest;
use tokio::sync::{mpsc, oneshot};

use super::{BlockingPolicy, OwnerKind, TaskOwner, TaskStarter};

#[test]
fn stopping_an_owner_cancels_its_tasks_and_waits_for_them() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (finished, observed) = oneshot::channel();
        let token = owner.token().clone();
        owner.spawn(async move {
            token.cancelled().await;
            let _ = finished.send("stopped after its cancellation");
        });

        owner.stop().await;

        assert_eq!(observed.await, Ok("stopped after its cancellation"));
    });
}

#[test]
fn cancelling_a_child_leaves_its_parent_running() {
    let parent = TaskOwner::root(BlockingPolicy::Inline);
    let child = parent.child();

    child.cancel();

    assert_eq!(
        (child.token().is_cancelled(), parent.token().is_cancelled()),
        (true, false)
    );
}

#[test]
fn cancelling_a_parent_cancels_its_child() {
    let parent = TaskOwner::root(BlockingPolicy::Inline);
    let child = parent.child();

    parent.cancel();

    assert!(child.token().is_cancelled());
}

#[test]
fn a_child_made_from_the_starting_side_alone_is_a_full_owner() {
    goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(BlockingPolicy::Inline);
        let starting: &TaskStarter = &parent;
        let child = starting.child();
        let (finished, observed) = oneshot::channel();
        let token = child.token().clone();
        child.spawn(async move {
            token.cancelled().await;
            let _ = finished.send("stopped with its own owner");
        });

        child.stop().await;

        assert_eq!(
            (observed.await, parent.token().is_cancelled()),
            (Ok("stopped with its own owner"), false)
        );
    });
}

#[test]
fn the_starting_sides_token_cancels_itself_alone() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let starting: &TaskStarter = &owner;
    let token = starting.child_token();

    token.cancel();

    assert_eq!(
        (token.is_cancelled(), owner.token().is_cancelled()),
        (true, false)
    );
}

#[test]
fn the_starting_sides_token_is_cancelled_with_its_owner() {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let starting: &TaskStarter = &owner;
    let token = starting.child_token();

    owner.cancel();

    assert!(token.is_cancelled());
}

#[rstest]
#[case::threads(BlockingPolicy::Threads, false)]
#[case::inline(BlockingPolicy::Inline, true)]
fn a_child_keeps_its_parents_blocking_policy(
    #[case] policy: BlockingPolicy,
    #[case] runs_on_caller: bool,
) {
    let on_caller = goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(policy);
        let child = parent.child();
        let caller = std::thread::current().id();
        let on_caller = child
            .blocking(move || std::thread::current().id() == caller)
            .await;
        parent.stop().await;
        on_caller
    });

    assert_eq!(on_caller, runs_on_caller);
}

#[rstest]
#[case::on_a_blocking_thread(BlockingPolicy::Threads)]
#[case::inline(BlockingPolicy::Inline)]
fn blocking_work_answers_what_it_returns(#[case] policy: BlockingPolicy) {
    let answer = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        let answer = owner.blocking(|| 6 * 7).await;
        owner.stop().await;
        answer
    });

    assert_eq!(answer, 42);
}

#[rstest]
#[case::on_a_blocking_thread(BlockingPolicy::Threads)]
#[case::inline(BlockingPolicy::Inline)]
#[should_panic(expected = "the work's own panic")]
fn a_panic_in_blocking_work_resumes_in_its_caller(#[case] policy: BlockingPolicy) {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        owner.blocking(|| panic!("the work's own panic")).await
    });
}

/// The actor gets what its mailbox holds at once, in order, and its owner
/// waits for it to end once every sender is gone.
#[rstest]
#[case::on_a_dedicated_thread(BlockingPolicy::Threads)]
#[case::as_a_task(BlockingPolicy::Inline)]
fn an_actor_handles_its_mailbox_in_groups_and_ends_with_its_senders(
    #[case] policy: BlockingPolicy,
) {
    let groups = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        let (sender, mailbox) = mpsc::channel(8);
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen, mut groups) = mpsc::unbounded_channel();
        for message in [1, 2, 3] {
            sender.send(message).await.unwrap();
        }
        owner
            .actor("test-actor", mailbox, move |group: Vec<i32>| {
                let _ = seen.send(group);
            })
            .unwrap();

        drop(sender);
        owner.wait().await;

        let mut all = Vec::new();
        while let Ok(group) = groups.try_recv() {
            all.push(group);
        }
        all
    });

    assert_eq!(groups, [vec![1, 2, 3]]);
}

/// Stopping an owner ends its actor once its tasks have ended, whoever
/// still holds a sender (#1763): the actor handles what was queued before,
/// a task's own send during its clean-up included, and a later send is
/// refused.
#[rstest]
#[case::on_a_dedicated_thread(BlockingPolicy::Threads)]
#[case::as_a_task(BlockingPolicy::Inline)]
fn stopping_an_owner_ends_its_actor_after_its_tasks_though_a_sender_remains(
    #[case] policy: BlockingPolicy,
) {
    let (stopped, handled, refused) = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        let (sender, mailbox) = mpsc::channel(8);
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (seen, mut groups) = mpsc::unbounded_channel();
        owner
            .actor("test-actor", mailbox, move |group: Vec<i32>| {
                let _ = seen.send(group);
            })
            .unwrap();
        let (token, cleaning_up) = (owner.token().clone(), sender.clone());
        owner.spawn(async move {
            token.cancelled().await;
            cleaning_up.send(2).await.unwrap();
        });
        sender.send(1).await.unwrap();

        let stopped = match policy {
            // Inline, every step runs on the paused runtime, whose clock
            // moves on only once nothing is left to run.
            BlockingPolicy::Inline => tokio::time::timeout(Duration::from_mins(1), owner.stop())
                .await
                .is_ok(),
            BlockingPolicy::Threads => {
                owner.stop().await;
                true
            }
        };
        let refused = sender.send(3).await.is_err();
        let mut handled = Vec::new();
        while let Ok(group) = groups.try_recv() {
            handled.extend(group);
        }
        (stopped, handled, refused)
    });

    assert_eq!((stopped, handled, refused), (true, vec![1, 2], true));
}

/// Issues 1763 and 2594: when an actor breaks out of its loop while a send
/// permit is still held, the actor stops (so `owner.wait()` completes without
/// blocking on the permit) and its mailbox closes so a caller racing
/// `sender.closed()` resolves immediately even if the permit is sent while
/// other senders remain alive.
#[rstest]
#[case::on_a_dedicated_thread(BlockingPolicy::Threads)]
#[case::as_a_task(BlockingPolicy::Inline)]
fn an_actor_closes_its_mailbox_on_break_while_a_permit_is_held(#[case] policy: BlockingPolicy) {
    let (stopped, closed) = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        let (sender, mailbox) = mpsc::channel::<(bool, oneshot::Sender<()>)>(4);
        owner
            .actor_until(
                "break-actor",
                mailbox,
                move |group: Vec<(bool, oneshot::Sender<()>)>| {
                    let mut should_break = false;
                    for (stop, answer) in group {
                        if stop {
                            should_break = true;
                        }
                        let _ = answer.send(());
                    }
                    if should_break {
                        std::ops::ControlFlow::Break(())
                    } else {
                        std::ops::ControlFlow::Continue(())
                    }
                },
            )
            .unwrap();

        // Reserve a permit BEFORE the actor exits and hold it across `owner.wait()`.
        let permit = sender.reserve().await.unwrap();
        // Trigger the actor to break out of its loop.
        let (stop_tx, stop_rx) = oneshot::channel();
        sender.send((true, stop_tx)).await.unwrap();
        stop_rx.await.unwrap();

        let stopped = match policy {
            BlockingPolicy::Inline => tokio::time::timeout(Duration::from_secs(1), owner.wait())
                .await
                .is_ok(),
            BlockingPolicy::Threads => {
                owner.wait().await;
                true
            }
        };

        // Now send through the previously reserved permit while `sender` still lives,
        // and race `sender.closed()` as `RunState` callers do.
        let (late_tx, late_rx) = oneshot::channel();
        permit.send((false, late_tx));

        let closed = tokio::select! {
            biased;
            res = late_rx => res.is_err(),
            () = sender.closed() => true,
        };
        drop(sender);
        (stopped, closed)
    });

    assert_eq!(
        (stopped, closed),
        (true, true),
        "actor break must stop while a permit is held and close the mailbox for racing callers"
    );
}

/// What an analysis on the CPU pool told the test.
#[derive(Debug)]
enum Analysed {
    Started(usize),
    Ended(usize),
}

/// On the paused runtime, a CPU pool of two threads runs two of three
/// analyses at once: the third waits in its queue, and starts only once
/// one of the first two returned.
#[test]
fn no_more_analyses_than_the_cpu_pools_threads_run_at_once() {
    let (waiting, most) = goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root_on_cores(
            BlockingPolicy::Threads,
            NonZeroUsize::new(2).unwrap(),
        ));
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (told, mut events) = mpsc::unbounded_channel();
        let mut releases = Vec::new();
        for analysis in 0..3 {
            let (release, go_on) = oneshot::channel::<()>();
            releases.push(Some(release));
            let (on, told) = (Arc::clone(&owner), told.clone());
            owner.spawn(async move {
                on.analysis(&CountedWork::default(), move || {
                    let _ = told.send(Analysed::Started(analysis));
                    let _ = go_on.blocking_recv();
                    let _ = told.send(Analysed::Ended(analysis));
                })
                .await;
            });
        }
        drop(told);
        let (mut running, mut most) = (Vec::new(), 0);
        while running.len() < 2 {
            if let Some(Analysed::Started(analysis)) = events.recv().await {
                running.push(analysis);
            }
        }
        // A third analysis that a pool let through starts within this
        // short real wait; one the pool holds never does.
        #[expect(
            clippy::disallowed_methods,
            reason = "the analyses run on the pool's threads, which this real wait gives the time to start one the pool should hold"
        )]
        std::thread::sleep(Duration::from_millis(100));
        let mut waiting = true;
        while let Ok(event) = events.try_recv() {
            if let Analysed::Started(analysis) = event {
                waiting = false;
                running.push(analysis);
            }
        }
        most = most.max(running.len());
        for analysis in running.clone() {
            if let Some(release) = releases[analysis].take() {
                let _ = release.send(());
            }
        }
        while let Some(event) = events.recv().await {
            match event {
                Analysed::Started(analysis) => {
                    running.push(analysis);
                    most = most.max(running.len());
                    if let Some(release) = releases[analysis].take() {
                        let _ = release.send(());
                    }
                }
                Analysed::Ended(analysis) => running.retain(|other| *other != analysis),
            }
        }
        owner.stop().await;
        (waiting, most)
    });

    assert_eq!((waiting, most), (true, 2));
}

/// How long a test on real threads waits for an analysis to start: a
/// test that passes never waits it out.
const STARTED: Duration = Duration::from_secs(10);

/// Analyses run on the CPU pool's own threads, never on Tokio's blocking
/// ones (#2200): with the runtime's one blocking thread taken, as many
/// analyses as the pool has threads all start.
#[test]
fn analyses_never_wait_behind_the_runtimes_blocking_threads() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("the test runtime starts");
    let started = runtime.block_on(async {
        let owner = Arc::new(TaskOwner::root_on_cores(
            BlockingPolicy::Threads,
            NonZeroUsize::new(3).unwrap(),
        ));
        let (unblock, unblocked) = std::sync::mpsc::channel::<()>();
        let (blocking, blocked) = oneshot::channel();
        let on = Arc::clone(&owner);
        owner.spawn(async move {
            on.blocking(move || {
                let _ = blocking.send(());
                let _ = unblocked.recv();
            })
            .await;
        });
        blocked.await.expect("the blocking work starts");
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness channel collecting finite observations"
        )]
        let (told, mut events) = mpsc::unbounded_channel();
        let mut releases = Vec::new();
        for analysis in 0..3 {
            let (release, go_on) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let (on, told) = (Arc::clone(&owner), told.clone());
            owner.spawn(async move {
                on.analysis(&CountedWork::default(), move || {
                    let _ = told.send(analysis);
                    let _ = go_on.recv();
                })
                .await;
            });
        }
        let mut started = Vec::new();
        while started.len() < 3 {
            match tokio::time::timeout(STARTED, events.recv()).await {
                Ok(Some(analysis)) => started.push(analysis),
                Ok(None) | Err(_) => break,
            }
        }
        drop((unblock, releases));
        owner.stop().await;
        started.sort_unstable();
        started
    });

    assert_eq!(started, [0, 1, 2]);
}

#[test]
fn an_analysis_runs_on_a_thread_of_the_cpu_pools_own() {
    let name = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let name = owner
            .analysis(&CountedWork::default(), || {
                std::thread::current().name().map(str::to_owned)
            })
            .await;
        owner.stop().await;
        name
    });

    assert_eq!(name.as_deref(), Some(super::cpu_pool::THREAD_NAME));
}

#[test]
fn an_analysis_runs_inline_under_the_inline_policy() {
    let answer = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let caller = std::thread::current().id();
        owner
            .analysis(&CountedWork::default(), move || {
                std::thread::current().id() == caller
            })
            .await
    });

    assert!(answer);
}

/// Each analysis is one hand-off to the analysis pool, counted on the
/// Counted work it is given under either policy, a page's own on
/// `F1.analysis_handoffs` and a handler's read apart, on
/// `F1.analysis_handoffs.handler`: under the Inline one its work runs in
/// place, and the hand-off is still counted.
#[rstest]
#[case::inline(BlockingPolicy::Inline)]
#[case::threads(BlockingPolicy::Threads)]
fn each_analysis_counts_one_handoff(#[case] policy: BlockingPolicy) {
    let work = CountedWork::default();

    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(policy);
        owner.analysis(&work, || ()).await;
        owner.analysis(&work, || ()).await;
        owner.handler_analysis(&work, || ()).await;
        owner.stop().await;
    });

    assert_eq!(work.read(Row::PageAnalysisHandoffs), 2);
    assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 1);
}

/// How long an Inline test waits, on the paused clock, for what an owner
/// owes: never once means the test fails rather than hangs. A test on
/// threads waits without it, since the paused clock moves on while a
/// thread of its own still runs.
const OWED: Duration = Duration::from_mins(1);

/// Awaits `owed` within [`OWED`] under [`BlockingPolicy::Inline`], and
/// without a limit under [`BlockingPolicy::Threads`]: whether it came.
async fn within<F: Future<Output = ()>>(policy: BlockingPolicy, owed: F) -> bool {
    match policy {
        BlockingPolicy::Inline => tokio::time::timeout(OWED, owed).await.is_ok(),
        BlockingPolicy::Threads => {
            owed.await;
            true
        }
    }
}

/// A child owner's task that panics is told to its parent, which can also
/// read it at once, and then stops the child: the stop ends, a sibling task
/// that waits for its cancellation included (ADR 0148).
#[rstest]
#[case::on_threads(BlockingPolicy::Threads)]
#[case::inline(BlockingPolicy::Inline)]
fn a_child_task_that_panics_is_told_to_its_parent_which_stops_the_child(
    #[case] policy: BlockingPolicy,
) {
    let (told, stopped) = goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(policy);
        let child = parent.child();
        let token = child.token().clone();
        child.spawn(async move { token.cancelled().await });
        child.spawn(async { panic!("the task's own panic") });

        let told = within(policy, child.panicked()).await && child.has_panicked();
        let stopped = within(policy, child.stop()).await;
        parent.stop().await;
        (told, stopped)
    });

    assert_eq!((told, stopped), (true, true));
}

/// The panic of a task whose owner's parent has no reaction yet, a Run's,
/// is logged at `error` with the owner's kind, its only trace (ADR 0148).
#[test]
fn a_task_that_panics_is_logged_at_error_with_its_owners_kind() {
    let (told, logged) = goodfetch_test_support::logged(|| {
        goodfetch_test_support::runtime().block_on(async {
            let parent = TaskOwner::root(BlockingPolicy::Inline);
            let run = parent.child_for(OwnerKind::Run);
            run.spawn(async { panic!("the task's own panic") });
            let told = within(BlockingPolicy::Inline, run.panicked()).await;
            run.stop().await;
            parent.stop().await;
            told
        })
    });

    let logged = String::from_utf8_lossy(&logged);
    let told_lines: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains("goodfetch_engine::tasks"))
        .collect();
    assert_eq!(
        (
            told,
            told_lines.len(),
            told_lines
                .iter()
                .all(|line| line.contains("ERROR") && line.contains(r#"owner="run""#)),
        ),
        (true, 1, true),
        "{logged}"
    );
}

/// A stop whose tasks still run well after it cancelled them logs so once
/// at `warn`, with the owner's kind and how many still run, and keeps
/// waiting for them: an answer that never comes, such as a Run's
/// `run.finish` (issue 2525), then says which wait it is.
#[test]
fn a_stop_whose_tasks_outlive_its_cancellation_logs_how_many_and_keeps_waiting() {
    let ((ended_early, ended), logged) = goodfetch_test_support::logged(|| {
        goodfetch_test_support::runtime().block_on(async {
            let parent = TaskOwner::root(BlockingPolicy::Inline);
            let run = parent.child_for(OwnerKind::Run);
            let (release, released) = oneshot::channel::<()>();
            run.spawn(async move {
                let _ = released.await;
            });
            let token = run.token().clone();
            run.spawn(async move { token.cancelled().await });

            let stopping = run.stop();
            tokio::pin!(stopping);
            let stop_told_after = crate::waits::Waits::catalog_defaults().task_stop_told_after;
            let ended_early = tokio::time::timeout(stop_told_after * 2, &mut stopping)
                .await
                .is_ok();
            drop(release);
            let ended = within(BlockingPolicy::Inline, stopping).await;
            parent.stop().await;
            (ended_early, ended)
        })
    });

    let logged = String::from_utf8_lossy(&logged);
    let told_lines: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains("goodfetch_engine::tasks"))
        .collect();
    assert_eq!(
        (
            ended_early,
            ended,
            told_lines.len(),
            told_lines.iter().all(|line| line.contains("WARN")
                && line.contains(r#"owner="run""#)
                && line.contains("running=1")),
        ),
        (false, true, 1, true),
        "{logged}"
    );
}

/// A child owner's actor whose handler panics is told to its parent, which
/// then stops the child, on the actor's own thread as when it runs as a
/// task.
#[rstest]
#[case::on_a_dedicated_thread(BlockingPolicy::Threads)]
#[case::as_a_task(BlockingPolicy::Inline)]
fn a_child_actor_that_panics_is_told_to_its_parent_which_stops_the_child(
    #[case] policy: BlockingPolicy,
) {
    let (told, stopped) = goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(policy);
        let child = parent.child();
        let (sender, mailbox) = mpsc::channel(8);
        child
            .actor("test-actor", mailbox, |_: Vec<i32>| {
                panic!("the actor's own panic")
            })
            .unwrap();
        sender.send(1).await.unwrap();

        let told = within(policy, child.panicked()).await;
        let stopped = within(policy, child.stop()).await;
        parent.stop().await;
        (told, stopped)
    });

    assert_eq!((told, stopped), (true, true));
}

/// A panic under the engine's own owner reaches it through every owner of
/// the engine's kind between them, as one of a part every Run shares does
/// (ADR 0148); one under a Run's, a Connection's or the Live view's owner
/// is told to its own owner only, whose holder reacts.
#[rstest]
#[case::engine(OwnerKind::Engine, (true, true, true))]
#[case::run(OwnerKind::Run, (true, false, false))]
#[case::connection(OwnerKind::Connection, (true, false, false))]
#[case::live_view(OwnerKind::LiveView, (true, false, false))]
fn a_panic_reaches_the_engines_own_owner_only_through_owners_of_the_engines_kind(
    #[case] kind: OwnerKind,
    #[case] expected: (bool, bool, bool),
) {
    let told = goodfetch_test_support::runtime().block_on(async {
        let engine = TaskOwner::root(BlockingPolicy::Inline);
        let part = engine.child_for(kind);
        let under = part.child();
        under.spawn(async { panic!("the task's own panic") });
        let reached_under = within(BlockingPolicy::Inline, under.panicked()).await;
        under.stop().await;
        part.stop().await;
        let told = (reached_under, part.has_panicked(), engine.has_panicked());
        engine.stop().await;
        told
    });

    assert_eq!(told, expected);
}

/// The engine's own owner names the part whose task panicked first, from
/// under any owner of the engine's kind below that part, as the engine's
/// log of the panic does (ADR 0148).
#[test]
fn the_engines_own_owner_names_the_part_that_panicked() {
    let named = goodfetch_test_support::runtime().block_on(async {
        let engine = TaskOwner::root(BlockingPolicy::Inline);
        let part = engine.part("a shared part");
        let under = part.child();
        under.spawn(async { panic!("the task's own panic") });
        within(BlockingPolicy::Inline, engine.panicked()).await;
        under.stop().await;
        part.stop().await;
        let named = engine.panicked_part();
        engine.stop().await;
        named
    });

    assert_eq!(named, Some("a shared part"));
}

/// Blocking work that panics once its caller was dropped, which only a
/// blocking thread allows, is told to its owner's parent, which then stops
/// the owner.
#[test]
fn blocking_work_that_panics_after_its_caller_dropped_is_told_to_its_parent() {
    let stopped = goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(BlockingPolicy::Threads);
        let child = parent.child();
        let (started, starting) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let caller = child.blocking(move || {
            let _ = started.send(());
            let _ = released.recv();
            panic!("the work's own panic")
        });
        tokio::select! {
            () = caller => unreachable!("the work waits for its release"),
            _ = starting => {}
        }
        release.send(()).unwrap();

        child.panicked().await;
        child.stop().await;
        parent.stop().await;
        true
    });

    assert!(stopped);
}

/// Blocking work on a part of the engine that panics once its caller has
/// gone is told to that part alone, never to the engine's own owner: it
/// was its caller's work, such as a call's read on the engine's stores,
/// not a part every Run shares (ADR 0148).
#[test]
fn blocking_work_whose_caller_dropped_is_no_part_every_run_shares() {
    let told = goodfetch_test_support::runtime().block_on(async {
        let engine = TaskOwner::root(BlockingPolicy::Threads);
        let part = engine.part("a shared part");
        let (started, starting) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let caller = part.blocking(move || {
            let _ = started.send(());
            let _ = released.recv();
            panic!("the work's own panic")
        });
        tokio::select! {
            () = caller => unreachable!("the work waits for its release"),
            _ = starting => {}
        }
        release.send(()).unwrap();

        let reached_part = within(BlockingPolicy::Threads, part.panicked()).await;
        part.stop().await;
        let told = (reached_part, engine.has_panicked());
        engine.stop().await;
        told
    });

    assert_eq!(told, (true, false));
}

/// An owner none of whose tasks panicked is never told so.
#[test]
fn an_owner_whose_tasks_ended_is_not_told_of_a_panic() {
    let told = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        owner.spawn(async {});
        owner.stop().await;
        tokio::time::timeout(OWED, owner.panicked()).await.is_ok() || owner.has_panicked()
    });

    assert!(!told);
}

/// The tasks and actors that work counting its starts starts, awaited in
/// turn, count on its row, whichever owner starts them; one a task of
/// theirs starts, or one started outside the work, counts nothing there
/// (ADR 0140's `C7.page_tasks`).
#[test]
fn work_counting_its_starts_counts_the_tasks_it_starts_itself() {
    let work = CountedWork::default();

    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let child = owner.child();
        let (started_later, later) = oneshot::channel();
        super::counting_starts(work.clone(), Row::PageTasks, async {
            owner.spawn(async {});
            let starter = child.child();
            child.spawn(async move {
                starter.spawn(async {});
                starter.stop().await;
                let _ = started_later.send(());
            });
            let (_sender, mailbox) = mpsc::channel::<()>(1);
            child
                .actor("counted", mailbox, |_| {})
                .expect("an inline actor starts no thread");
        })
        .await;
        let _ = later.await;
        owner.spawn(async {});
        child.stop().await;
        owner.stop().await;
    });

    assert_eq!(work.read(Row::PageTasks), 3);
}

/// A panic told to an owner keeps the name of the crash report it left,
/// which the owner's holder names in its `engine_panicked`: the first
/// panic's, as a later one's never replaces it (ADR 0148).
#[test]
fn an_owner_keeps_the_crash_report_of_the_first_panic_told_to_it() {
    let (before, after) = goodfetch_test_support::runtime().block_on(async {
        let parent = TaskOwner::root(BlockingPolicy::Inline);
        let child = parent.child();
        let before = child.panicked_crash_report().map(str::to_owned);
        child.spawn(async {
            crate::crash_report::resume_unwind(Box::new("first"), Some("crash-first.txt".into()))
        });
        within(BlockingPolicy::Inline, child.panicked()).await;
        child.spawn(async {
            crate::crash_report::resume_unwind(Box::new("second"), Some("crash-second.txt".into()))
        });
        child.stop().await;
        let after = child.panicked_crash_report().map(str::to_owned);
        parent.stop().await;
        (before, after)
    });

    assert_eq!((before, after), (None, Some("crash-first.txt".to_owned())));
}

/// A system lookup runs on a thread of the lookup pool's own, named apart
/// from Tokio's workers and blocking threads and from the CPU pool's, so
/// `/proc/<pid>/task` counts each kind apart (#2870).
#[test]
fn a_system_lookup_runs_on_a_thread_of_the_lookup_pools_own() {
    let name = goodfetch_test_support::runtime().block_on(super::on_lookup_thread(|| {
        std::thread::current().name().map(str::to_owned)
    }));

    assert_eq!(name, Some(Some(super::LOOKUP_THREAD.to_owned())));
}

/// Blocking work whose runtime shut down before it could start, awaited
/// outside any blocking work (on an async task, which the runtime then
/// drops), parks rather than panicking.
#[test]
fn a_cancelled_blocking_join_outside_blocking_work_parks_without_panicking() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("the test runtime starts");
    let handle = runtime.handle().clone();
    drop(runtime);
    let _entered = handle.enter();
    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let mut joined = std::pin::pin!(owner.blocking(|| ()));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());

    let polled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        joined.as_mut().poll(&mut context).is_pending()
    }));

    assert_eq!(polled.ok(), Some(true));
}

/// Blocking work that waits, through `Handle::block_on`, on blocking work
/// its runtime's shutdown cancelled (a Sink's operation run from its
/// driver's blocking thread) unwinds instead of parking, so the runtime's
/// drop, which waits for that thread, completes.
#[test]
fn a_runtime_drop_completes_while_blocking_work_blocks_on_cancelled_blocking_work() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("the test runtime starts");
    let (started, starting) = std::sync::mpsc::channel::<()>();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let inner = owner.blocking_threads();
        let handle = tokio::runtime::Handle::current();
        let caller = owner.blocking(move || {
            let _ = started.send(());
            // Until the runtime's shutdown refuses new blocking work, for at
            // most about 5 s.
            let probes = tokio_util::task::TaskTracker::new();
            for _ in 0..1_000 {
                if probes.spawn_blocking(|| ()).is_finished() {
                    break;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "this blocking thread waits for the runtime's shutdown, which no Tokio timer outlives"
                )]
                std::thread::sleep(Duration::from_millis(5));
            }
            handle.block_on(inner.run(|| ()));
        });
        tokio::select! {
            () = caller => unreachable!("the work waits for the runtime's shutdown"),
            () = async { while starting.try_recv().is_err() { tokio::task::yield_now().await } } => {}
        }
    });
    let (dropped, dropping) = std::sync::mpsc::channel::<()>();
    #[expect(
        clippy::disallowed_methods,
        reason = "the runtime's drop runs on a thread of its own so a hang fails the test rather than stalling it"
    )]
    std::thread::spawn(move || {
        drop(runtime);
        let _ = dropped.send(());
    });

    assert_eq!(dropping.recv_timeout(Duration::from_secs(10)), Ok(()));
}
