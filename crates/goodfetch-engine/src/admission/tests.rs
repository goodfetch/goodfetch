//! A Run's rate cap through its interface (spec #213's Seam 4): a pure
//! function of the monotonic readings the tests give it; and the room a
//! second copy of an admitted request takes, from an in-memory Politeness
//! on the paused test runtime; and a key its Run refuses until the time its
//! site asked for.
#![expect(
    clippy::disallowed_methods,
    reason = "a pure rule's readings may start from any moment (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::sync::Mutex;

use proptest::prelude::*;
use rstest::rstest;
use rusqlite::Connection;
use tokio::time::Instant;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Product;

use super::{
    Admission, Admitted, BesideShared, Ended, Gate, Held, Journal, Keys, PermitAnswer, Placement,
    RateCap, Refill, Room, SecondCopies, Waiting, rate_cap_of,
};

impl Admission {
    /// Admission through `gate` under the rate cap `settings` give.
    fn new(gate: Box<dyn Gate>, settings: &Resolved) -> Self {
        Self {
            gate,
            rate: Arc::new(Mutex::new(rate_cap_of(settings).map(RateCap::per_minute))),
            effective_settings: settings.clone(),
            reclaim_check: settings.waits().politeness_reclaim_check,
            permit_after_hooks: false,
            shared: None,
            deferred_sharing: None,
            refused: BTreeMap::new(),
        }
    }
}
use crate::clock::Clock;
use crate::politeness::{
    Ending, Hold, Holder, KeyState, MemoryTables, PermitRule, Politeness, PolitenessOptions,
    SharedRule, Step, Taken, Verdict,
};
use crate::settings::{Layers, Resolved, resolve};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// Offers `cap` a request at each of `offsets` from `start`, in order, and
/// answers the offsets it admitted.
fn admitted(cap: &mut RateCap, start: Instant, offsets: &[Duration]) -> Vec<Duration> {
    offsets
        .iter()
        .filter(|offset| cap.admit(start + **offset).is_ok())
        .copied()
        .collect()
}

/// Covers: `story:3-51`
#[test]
fn sixty_a_minute_admit_one_request_a_second() {
    let start = Instant::now();
    let mut cap = RateCap::per_minute(60);
    let offsets: Vec<Duration> = (0..=6)
        .map(|tenth| Duration::from_millis(tenth * 500))
        .collect();

    let admitted = admitted(&mut cap, start, &offsets);

    assert_eq!(
        admitted,
        [0, 1_000, 2_000, 3_000].map(Duration::from_millis)
    );
}

/// Covers: `story:3-51`
#[test]
fn a_refused_request_learns_when_the_cap_admits_again() {
    let start = Instant::now();
    let mut cap = RateCap::per_minute(4);
    cap.admit(start).unwrap();

    let refused = cap.admit(start + Duration::from_secs(1));

    assert_eq!(refused, Err(Some(start + Duration::from_secs(15))));
}

/// Covers: `story:3-51`
#[test]
fn a_cap_of_zero_admits_nothing() {
    let start = Instant::now();
    let mut cap = RateCap::per_minute(0);

    assert_eq!((cap.admit(start), cap.ready_at(start)), (Err(None), None));
}

proptest! {
    /// However requests arrive, no minute admits more than the cap, and a
    /// request offered once the cap is ready is admitted.
    ///
    /// Covers: `story:3-51`
    #[test]
    fn no_minute_admits_more_than_the_cap(
        per_minute in 1_u64..=600,
        gaps in proptest::collection::vec(0_u64..=2_000, 1..400),
    ) {
        let start = Instant::now();
        let mut cap = RateCap::per_minute(per_minute);
        let mut at = start;
        let mut admitted = Vec::new();
        for gap in gaps {
            at += Duration::from_millis(gap);
            let ready = cap.ready_at(at).unwrap();
            let outcome = cap.admit(at);
            prop_assert_eq!(outcome.is_ok(), ready <= at);
            if outcome.is_ok() {
                admitted.push(at);
            }
        }
        let limit = usize::try_from(per_minute).unwrap();
        for (index, first) in admitted.iter().enumerate() {
            let in_minute = admitted[index..]
                .iter()
                .take_while(|moment| **moment < *first + Duration::from_mins(1))
                .count();
            prop_assert!(in_minute <= limit, "{in_minute} admitted in a minute under a cap of {per_minute}");
        }
    }
}

/// What a key admits in the second-copy tests: up to `cap` requests in
/// flight, each start then held for `delay` of wall time.
struct Rule {
    cap: u64,
    delay: Option<Duration>,
}

/// The state of a test rule that keeps none.
struct Stateless;

impl KeyState for Stateless {
    type Key = str;
    type Reads = ();
    type Writes = ();

    fn load(_: &Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
        Ok(Self)
    }

    fn save(&self, _: &Connection, _: &str, (): &()) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(_: &MemoryTables, _: &str, (): ()) -> Self {
        Self
    }

    fn save_to(&self, _: &mut MemoryTables, _: &str, (): &()) {}
}

impl PermitRule for Rule {
    type State = Stateless;

    fn reads(&self, _: Step) {}

    fn concurrency(&self) -> Option<u64> {
        Some(self.cap)
    }

    fn admit(&self, _: &Stateless, in_flight: u64, now: SystemTime) -> Verdict {
        match self.delay {
            _ if in_flight >= self.cap => Verdict::Busy,
            Some(delay) => Verdict::Until(now + delay, Hold::Delay),
            None => Verdict::Go,
        }
    }

    fn started(&self, _: &mut Stateless, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut Stateless,
        _: u64,
        _: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }
}

/// What a second copy's take answered, by name: `taken`, `full`, or the
/// time from `now` it holds the copy until.
fn named(room: &Room, now: Instant) -> String {
    match room {
        Room::Taken(_) => "taken".to_owned(),
        Room::Full => "full".to_owned(),
        Room::Until(until) => format!("until +{:?}", until.duration_since(now)),
    }
}

/// Second copies of a Run sharing an in-memory Politeness under `rule`,
/// whose first request of `shop.test` already holds its Permit, taken
/// before the delay began, under the rate cap `rate`.
async fn beside_a_first(owner: &TaskOwner, rule: Rule, rate: Option<RateCap>) -> SecondCopies {
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
    let holder = Holder {
        run_id: "crawl".to_owned(),
        epoch: 1,
        run_folder: "crawl".into(),
        delegates: true,
    };
    let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
    let before_the_delay = SharedRule::new(Rule {
        cap: rule.cap,
        delay: None,
    });
    let first = politeness
        .take("shop.test", &holder, before_the_delay, clock.wall())
        .await
        .unwrap();
    assert!(matches!(first, Taken::Granted(_)), "{first:?}");
    SecondCopies {
        shared: Some(BesideShared {
            politeness,
            holder,
            rule: SharedRule::new(rule),
            clock,
        }),
        rate: Arc::new(Mutex::new(rate)),
    }
}

fn on_the_runtime<T>(test: impl AsyncFnOnce(&TaskOwner) -> T) -> T {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let answer = test(&owner).await;
        owner.cancel();
        answer
    })
}

/// A second copy is governed as a request of its own: a key that admits
/// one request at a time, which its first holds, has no room for it, and
/// one that admits two has (ADR 0086); a key whose delay has not passed
/// holds it until it has.
///
/// Covers: `story:3-63`
#[rstest]
#[case::one_at_a_time(Rule { cap: 1, delay: None }, "full")]
#[case::two_at_a_time(Rule { cap: 2, delay: None }, "taken")]
#[case::within_the_delay(Rule { cap: 2, delay: Some(Duration::from_millis(500)) }, "until +500ms")]
fn a_second_copy_takes_a_permit_of_its_key_beside_its_first(
    #[case] rule: Rule,
    #[case] expected: &str,
) {
    let room = on_the_runtime(async |owner| {
        let copies = beside_a_first(owner, rule, None).await;
        let now = Instant::now();
        named(&copies.take("shop.test", now).await, now)
    });

    assert_eq!(room, expected);
}

/// A second copy takes its share of the Run's rate cap, as its first did:
/// at 60 a minute, a copy sent with its first waits a second for its turn,
/// and goes once the second passed.
///
/// Covers: `story:3-63`
#[test]
fn a_second_copy_takes_its_share_of_the_rate_cap() {
    let rooms = on_the_runtime(async |owner| {
        let start = Instant::now();
        let mut rate = RateCap::per_minute(60);
        rate.admit(start).unwrap();
        let copies = beside_a_first(
            owner,
            Rule {
                cap: 2,
                delay: None,
            },
            Some(rate),
        )
        .await;
        [
            named(&copies.take("shop.test", start).await, start),
            named(
                &copies
                    .take("shop.test", start + Duration::from_secs(1))
                    .await,
                start,
            ),
        ]
    });

    assert_eq!(rooms, ["until +1s", "taken"]);
}

/// The room a copy took goes back once it ended, so a key that admits two
/// requests has room for another copy beside the first.
///
/// Covers: `story:3-63`
#[test]
fn a_second_copy_given_back_leaves_room_for_the_next() {
    let rooms = on_the_runtime(async |owner| {
        let copies = beside_a_first(
            owner,
            Rule {
                cap: 2,
                delay: None,
            },
            None,
        )
        .await;
        let now = Instant::now();
        let first_copy = copies.take("shop.test", now).await;
        let while_held = named(&copies.take("shop.test", now).await, now);
        let Room::Taken(first_copy) = first_copy else {
            panic!("no room for the first copy");
        };
        copies.give_back(first_copy).await;
        [while_held, named(&copies.take("shop.test", now).await, now)]
    });

    assert_eq!(rooms, ["full", "taken"]);
}

/// A Politeness file whose every take fails: its rule's state cannot be
/// read, a storage error.
struct Unreadable;

/// A key's state whose every read raises a storage error.
struct UnreadableState;

impl KeyState for UnreadableState {
    type Key = str;
    type Reads = ();
    type Writes = ();

    fn load(_: &Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
        Err(rusqlite::Error::InvalidQuery)
    }

    fn save(&self, _: &Connection, _: &str, (): &()) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(_: &MemoryTables, _: &str, (): ()) -> Self {
        Self
    }

    fn save_to(&self, _: &mut MemoryTables, _: &str, (): &()) {}
}

impl PermitRule for Unreadable {
    type State = UnreadableState;

    fn reads(&self, _: Step) {}

    fn admit(&self, _: &UnreadableState, _: u64, _: SystemTime) -> Verdict {
        Verdict::Go
    }

    fn started(&self, _: &mut UnreadableState, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut UnreadableState,
        _: u64,
        _: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }
}

/// A gate of one key, `shop.test`, ready until held, which keeps each
/// hold it is given.
#[derive(Default)]
struct OneKey {
    holds: Arc<Mutex<Vec<(Instant, Held)>>>,
}

impl Gate for OneKey {
    fn key(&self, _: &str) -> String {
        "shop.test".to_owned()
    }

    fn keys(&self) -> Keys {
        Keys::new(|_| "shop.test".to_owned())
    }

    fn bound(&self) -> usize {
        1
    }

    fn enqueue(&mut self, _: Waiting) -> Placement {
        Placement::Declined
    }

    fn ready_at(&self, now: Instant) -> Option<Instant> {
        let holds = self.holds.lock();
        Some(holds.last().map_or(now, |(until, _)| *until))
    }

    fn admit(&mut self, _: Instant) -> Option<Admitted> {
        None
    }

    fn next_key(&self, _: Instant) -> Option<String> {
        Some("shop.test".to_owned())
    }

    fn hold(&mut self, _: &str, until: Instant, held: Held) {
        self.holds.lock().push((until, held));
    }

    fn wake(&mut self, _: &str) {}

    fn rule(&self, _: &Resolved) -> Option<SharedRule> {
        Some(SharedRule::new(Unreadable))
    }

    fn ended(&mut self, _: &str, _: Instant, _: Ended) {}

    fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
        None
    }
}

/// A key the Politeness file refuses a take for, as when the file is busy
/// past its timeout, is held for that refusal until its Run tries it
/// again, never as a key at its concurrency, so the Run's progress names
/// the file, not `politeness.domain.concurrency`.
///
/// Covers: `story:3-63`
#[test]
fn a_key_the_politeness_file_refuses_is_held_for_the_refusal() {
    let held = on_the_runtime(async |owner| {
        let gate = OneKey::default();
        let holds = Arc::clone(&gate.holds);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        // A file, not a Run's own store: only a file's reads can fail.
        let folder = tempfile::tempdir().unwrap();
        let politeness = Politeness::open(
            folder.path().join("politeness.sqlite"),
            &PolitenessOptions::default(),
            Vec::new(),
            |_, _| false,
            "engine".to_owned(),
            owner,
        )
        .await
        .unwrap();
        let holder = Holder {
            run_id: "crawl".to_owned(),
            epoch: 1,
            run_folder: "crawl".into(),
            delegates: true,
        };
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
        let mut admission = Admission::new(Box::new(gate), &settings).sharing(
            (politeness, None),
            holder,
            clock,
            &settings,
        );
        let now = Instant::now();
        let admitted = admission.admit(now).await;
        let held: Vec<(Duration, Held)> = holds
            .lock()
            .iter()
            .map(|(until, held)| (until.duration_since(now), *held))
            .collect();
        (admitted, held)
    });

    assert_eq!(
        held,
        (None, vec![(Duration::from_secs(30), Held::PolitenessFile)])
    );
}

/// What a key admits in the refusal test: any request, its ending holding
/// the key for half a second, a wait within any Run's bound.
struct HalfASecond;

impl PermitRule for HalfASecond {
    type State = Stateless;

    fn reads(&self, _: Step) {}

    fn admit(&self, _: &Stateless, _: u64, _: SystemTime) -> Verdict {
        Verdict::Go
    }

    fn started(&self, _: &mut Stateless, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut Stateless,
        _: u64,
        _: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (Some(now + Duration::from_millis(500)), ())
    }
}

/// A gate of one key, `shop.test`, whose requests wait in order under
/// `rule`, ready unless held until a wake, which keeps each hold it is
/// given.
struct InOrder {
    waiting: std::collections::VecDeque<&'static str>,
    holds: Arc<Mutex<Vec<(Instant, Held)>>>,
    rule: SharedRule,
    held_until: Option<Instant>,
}

impl InOrder {
    /// The requests `waiting` of a key under `rule`, each hold kept in
    /// `holds`.
    fn new(
        waiting: &[&'static str],
        rule: SharedRule,
        holds: &Arc<Mutex<Vec<(Instant, Held)>>>,
    ) -> Self {
        Self {
            waiting: waiting.iter().copied().collect(),
            holds: Arc::clone(holds),
            rule,
            held_until: None,
        }
    }
}

impl Gate for InOrder {
    fn key(&self, _: &str) -> String {
        "shop.test".to_owned()
    }

    fn keys(&self) -> Keys {
        Keys::new(|_| "shop.test".to_owned())
    }

    fn bound(&self) -> usize {
        3
    }

    fn enqueue(&mut self, _: Waiting) -> Placement {
        Placement::Declined
    }

    fn ready_at(&self, now: Instant) -> Option<Instant> {
        self.waiting
            .front()
            .map(|_| self.held_until.map_or(now, |until| until.max(now)))
    }

    fn admit(&mut self, _: Instant) -> Option<Admitted> {
        let id = self.waiting.pop_front()?;
        Some(Admitted {
            id: id.to_owned(),
            key: "shop.test".to_owned(),
            refill: if self.waiting.is_empty() {
                Refill::QueueEmpty
            } else {
                Refill::None
            },
            refused_until: None,
        })
    }

    fn next_key(&self, _: Instant) -> Option<String> {
        self.waiting.front().map(|_| "shop.test".to_owned())
    }

    fn waiting_under(&self, _: &str) -> usize {
        self.waiting.len()
    }

    fn hold(&mut self, _: &str, until: Instant, held: Held) {
        self.holds.lock().push((until, held));
        self.held_until = Some(until);
    }

    fn wake(&mut self, _: &str) {
        self.held_until = None;
    }

    fn rule(&self, _: &Resolved) -> Option<SharedRule> {
        Some(self.rule.clone())
    }

    fn ended(&mut self, key: &str, _: Instant, ended: Ended) {
        if let Ended::Until(until) = ended {
            self.hold(key, until, Held::BackOff);
        }
    }

    fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
        None
    }
}

/// A key its Run refuses until a moment, its site having asked, when it
/// asked, for a time further away than the Run waits, ends each request it
/// admits before then unsent however late, naming the time the site asked,
/// though the Politeness it shares would by then only hold the key; its
/// ending holds the key for nothing, and once the moment passed its
/// requests go (ADR 0118).
///
/// Covers: `story:3-160`, `setting:politeness.retry_after.max`
#[test]
fn a_key_its_run_refuses_ends_its_requests_unsent_until_the_moment_however_late() {
    let start = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
    let asked = start + Duration::from_secs(2);
    let (admitted, holds) = on_the_runtime(async |owner| {
        let holds = Arc::new(Mutex::new(Vec::new()));
        let gate = InOrder::new(&["1", "2", "3"], SharedRule::new(HalfASecond), &holds);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let holder = Holder {
            run_id: "crawl".to_owned(),
            epoch: 1,
            run_folder: "crawl".into(),
            delegates: true,
        };
        let clock = Clock::paused(start);
        let mut admission = Admission::new(Box::new(gate), &settings).sharing(
            (politeness, None),
            holder,
            clock,
            &settings,
        );
        let now = Instant::now();
        let first = admission.admit(now).await.unwrap();
        let mut admitted = vec![(first.id.clone(), first.refused_until)];
        admission.refuse("shop.test", now + Duration::from_secs(2), asked);
        admission
            .ended(
                &first.id,
                "shop.test",
                None,
                now,
                Ended::BackOff(Some(now + Duration::from_secs(2))),
            )
            .await;
        for at in [Duration::from_millis(1_999), Duration::from_secs(2)] {
            let next = admission.admit(now + at).await.unwrap();
            admitted.push((next.id, next.refused_until));
        }
        let holds: Vec<Held> = holds.lock().iter().map(|(_, held)| *held).collect();
        (admitted, holds)
    });

    assert_eq!(
        (admitted, holds),
        (
            vec![
                ("1".to_owned(), None),
                ("2".to_owned(), Some(asked)),
                ("3".to_owned(), None),
            ],
            Vec::new()
        )
    );
}

/// A Run whose grant fills its key's concurrency while another of its
/// requests waits under the key keeps its turn with that grant, which
/// makes it the key's waiter in turn (ADR 0053), and holds the key without
/// asking the Politeness file until one of its requests ends, whatever
/// wakes it meanwhile: with `politeness.delegation: false`, one request at
/// a time costs its take and its give back (ADR 0140's E6, #1899).
///
/// Covers: `story:3-63`, `setting:politeness.domain.concurrency`
#[test]
fn a_run_whose_grant_fills_its_keys_concurrency_keeps_its_turn_and_asks_nothing_meanwhile() {
    let work = CountedWork::default();
    let (admitted, holds) = on_the_runtime(async |owner| {
        let holds = Arc::new(Mutex::new(Vec::new()));
        let one_at_a_time = SharedRule::new(Rule {
            cap: 1,
            delay: None,
        });
        let gate = InOrder::new(&["1", "2"], one_at_a_time, &holds);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let politeness = Politeness::open(
            folder.path().join("politeness.sqlite"),
            &PolitenessOptions {
                work: work.clone(),
                ..PolitenessOptions::default()
            },
            Vec::new(),
            |_, _| false,
            "engine".to_owned(),
            owner,
        )
        .await
        .unwrap();
        let holder = Holder {
            run_id: "crawl".to_owned(),
            epoch: 1,
            run_folder: "crawl".into(),
            delegates: false,
        };
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
        let mut admission = Admission::new(Box::new(gate), &settings).sharing(
            (politeness, None),
            holder,
            clock,
            &settings,
        );
        let now = Instant::now();
        let first = admission.admit(now).await.unwrap();
        let while_in_flight = admission.admit(now).await.map(|admitted| admitted.id);
        admission.wake(Some("shop.test"));
        let woken_in_flight = admission.admit(now).await.map(|admitted| admitted.id);
        admission
            .ended(&first.id, "shop.test", None, now, Ended::Done)
            .await;
        let next = admission.admit(now).await.map(|admitted| admitted.id);
        let holds: Vec<Held> = holds.lock().iter().map(|(_, held)| *held).collect();
        (
            [Some(first.id), while_in_flight, woken_in_flight, next],
            holds,
        )
    });

    assert_eq!(
        (admitted, holds),
        (
            [Some("1".to_owned()), None, None, Some("2".to_owned())],
            vec![Held::Concurrency, Held::Concurrency]
        )
    );
    assert_eq!(
        work.read(Row::PolitenessTransactions),
        3,
        "a take that keeps its turn, its give back and the next take"
    );
}

/// A Run whose own request in flight fills its key's concurrency keeps the
/// turn its next request began to wait for, ahead of another engine's Run
/// that waits after it: the give back of its request wakes it, and its
/// next request is admitted while the other's still waits (ADR 0053's
/// turns, #1899).
///
/// Covers: `story:3-81`, `setting:politeness.domain.concurrency`
#[test]
fn a_run_whose_own_request_fills_its_key_keeps_its_turn_ahead_of_a_later_waiter() {
    let admitted = on_the_runtime(async |owner| {
        let folder = tempfile::tempdir().unwrap();
        let one_at_a_time = SharedRule::new(Rule {
            cap: 1,
            delay: None,
        });
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
        let mut admissions = Vec::new();
        for (engine, waiting) in [("first", &["1", "2"][..]), ("second", &["3"][..])] {
            let politeness = Politeness::open(
                folder.path().join("politeness.sqlite"),
                &PolitenessOptions::default(),
                Vec::new(),
                |_, _| false,
                engine.to_owned(),
                owner,
            )
            .await
            .unwrap();
            let holder = Holder {
                run_id: engine.to_owned(),
                epoch: 1,
                run_folder: engine.into(),
                delegates: false,
            };
            let gate = InOrder::new(waiting, one_at_a_time.clone(), &Arc::default());
            admissions.push(Admission::new(Box::new(gate), &settings).sharing(
                (politeness, None),
                holder,
                clock,
                &settings,
            ));
        }
        let [mut first, mut second] = <[Admission; 2]>::try_from(admissions).unwrap();
        let now = Instant::now();
        let one = first.admit(now).await.unwrap();
        let first_waits = first.admit(now).await.map(|admitted| admitted.id);
        let second_waits = second.admit(now).await.map(|admitted| admitted.id);
        first
            .ended(&one.id, "shop.test", None, now, Ended::Done)
            .await;
        let first_next = first.admit(now).await.map(|admitted| admitted.id);
        second.wake(Some("shop.test"));
        let second_next = second.admit(now).await.map(|admitted| admitted.id);
        [
            Some(one.id),
            first_waits,
            second_waits,
            first_next,
            second_next,
        ]
    });

    assert_eq!(
        admitted,
        [Some("1".to_owned()), None, None, Some("2".to_owned()), None]
    );
}

/// What a Run asking for a request's Permit was answered, by name.
fn answered(answer: &PermitAnswer, now: Instant) -> String {
    match answer {
        PermitAnswer::Granted(_) => "granted".to_owned(),
        PermitAnswer::Wait { until, wakes } => format!(
            "wait +{:?}{}",
            until.duration_since(now),
            if wakes.is_some() { " or a wake" } else { "" }
        ),
        PermitAnswer::Refused(_) => "refused".to_owned(),
    }
}

/// A Run whose requests go through before-request Hooks takes each one's
/// Permit only once its Hooks returned, in a second ask (#2905): it admits
/// a request while its key is free, holding no Permit, so another Run
/// sharing the Politeness may take the Permit meanwhile; its own ask then
/// waits for that Run's request to end, whose give back wakes it, and is
/// granted; and its next request waits for the first, as a Permit held
/// would make it.
///
/// Covers: `story:3-168`, `setting:politeness.domain.concurrency`
#[test]
fn a_run_with_before_request_hooks_takes_each_permit_after_its_hooks() {
    let answers = on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let one_at_a_time = SharedRule::new(Rule {
            cap: 1,
            delay: None,
        });
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
        let mut admissions = Vec::new();
        for (run, waiting) in [("hooked", &["1", "2"][..]), ("plain", &["3"][..])] {
            let holder = Holder {
                run_id: run.to_owned(),
                epoch: 1,
                run_folder: run.into(),
                delegates: true,
            };
            let gate = InOrder::new(waiting, one_at_a_time.clone(), &Arc::default());
            admissions.push(Admission::new(Box::new(gate), &settings).sharing(
                (politeness.clone(), None),
                holder,
                clock,
                &settings,
            ));
        }
        let [mut hooked, mut plain] = <[Admission; 2]>::try_from(admissions).unwrap();
        hooked.permit_after_hooks();
        let now = Instant::now();
        let one = hooked.admit(now).await.map(|admitted| admitted.id);
        let two = hooked.admit(now).await.map(|admitted| admitted.id);
        let three = plain.admit(now).await.map(|admitted| admitted.id);
        let mut waits = hooked.permit("1", "shop.test", now).await;
        let waited = answered(&waits, now);
        plain.ended("3", "shop.test", None, now, Ended::Done).await;
        let woken = match &mut waits {
            PermitAnswer::Wait {
                wakes: Some(wakes), ..
            } => wakes.next().await,
            _ => None,
        };
        let granted = answered(&hooked.permit("1", "shop.test", now).await, now);
        let still = hooked.admit(now).await.map(|admitted| admitted.id);
        hooked.ended("1", "shop.test", None, now, Ended::Done).await;
        let next = hooked.admit(now).await.map(|admitted| admitted.id);
        ([one, two, three, still, next], [waited, granted], woken)
    });

    assert_eq!(
        answers,
        (
            [
                Some("1".to_owned()),
                None,
                Some("3".to_owned()),
                None,
                Some("2".to_owned())
            ],
            ["wait +30s or a wake".to_owned(), "granted".to_owned()],
            Some("shop.test".to_owned()),
        )
    );
}

struct RecordingGate {
    waiting: std::collections::VecDeque<(&'static str, &'static str)>,
    rule: SharedRule,
    ended_calls: Arc<Mutex<Vec<(String, bool)>>>,
    recorded_endings: Arc<Mutex<Vec<(String, bool)>>>,
}

impl Gate for RecordingGate {
    fn key(&self, url: &str) -> String {
        url.to_owned()
    }
    fn keys(&self) -> Keys {
        Keys::new(ToOwned::to_owned)
    }
    fn bound(&self) -> usize {
        4
    }
    fn enqueue(&mut self, _: Waiting) -> Placement {
        Placement::Declined
    }
    fn ready_at(&self, now: Instant) -> Option<Instant> {
        self.waiting.front().map(|_| now)
    }
    fn admit(&mut self, _: Instant) -> Option<Admitted> {
        let (id, key) = self.waiting.pop_front()?;
        Some(Admitted {
            id: id.to_owned(),
            key: key.to_owned(),
            refill: if self.waiting.is_empty() {
                Refill::QueueEmpty
            } else {
                Refill::None
            },
            refused_until: None,
        })
    }
    fn next_key(&self, _: Instant) -> Option<String> {
        self.waiting.front().map(|(_, key)| (*key).to_owned())
    }
    fn waiting_under(&self, key: &str) -> usize {
        self.waiting.iter().filter(|(_, k)| *k == key).count()
    }
    fn hold(&mut self, _: &str, _: Instant, _: Held) {}
    fn wake(&mut self, _: &str) {}
    fn rule(&self, _: &Resolved) -> Option<SharedRule> {
        Some(self.rule.clone())
    }
    fn ended(&mut self, key: &str, _: Instant, ended: Ended) {
        self.ended_calls
            .lock()
            .push((key.to_owned(), !matches!(ended, Ended::Done)));
    }
    fn record_ending(&mut self, key: &str, _: Instant, ended: Ended) {
        self.recorded_endings
            .lock()
            .push((key.to_owned(), !matches!(ended, Ended::Done)));
    }
    fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
        None
    }
}

struct BackOffRule;

impl PermitRule for BackOffRule {
    type State = Stateless;

    fn reads(&self, _: Step) {}

    fn concurrency(&self) -> Option<u64> {
        Some(1)
    }

    fn admit(&self, _: &Stateless, in_flight: u64, _: SystemTime) -> Verdict {
        if in_flight >= 1 {
            Verdict::Busy
        } else {
            Verdict::Go
        }
    }

    fn started(&self, _: &mut Stateless, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut Stateless,
        _: u64,
        ending: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        match ending {
            Ending::BackOff(until) => (until, ()),
            _ => (None, ()),
        }
    }
}

/// A cross-domain `before_request` rewrite admits under domain A, takes its
/// shared Politeness permit under domain B, and on `ended` releases A cleanly
/// while attributing backoff/delay and wakeups to domain B.
#[test]
fn cross_domain_rewrite_attributes_backoff_and_wakeup_to_rewritten_domain() {
    let (ended_calls, recorded_endings, woken) = on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let rule = SharedRule::new(BackOffRule);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));
        let ended_calls = Arc::new(Mutex::new(Vec::new()));
        let recorded_endings = Arc::new(Mutex::new(Vec::new()));
        let gate = RecordingGate {
            waiting: [("1", "orig.test")].into_iter().collect(),
            rule: rule.clone(),
            ended_calls: Arc::clone(&ended_calls),
            recorded_endings: Arc::clone(&recorded_endings),
        };
        let mut hooked = Admission::new(Box::new(gate), &settings).sharing(
            (politeness.clone(), None),
            Holder {
                run_id: "hooked".to_owned(),
                epoch: 1,
                run_folder: "hooked".into(),
                delegates: true,
            },
            clock,
            &settings,
        );
        hooked.permit_after_hooks();

        let peer_gate = RecordingGate {
            waiting: [("2", "target.test")].into_iter().collect(),
            rule,
            ended_calls: Arc::default(),
            recorded_endings: Arc::default(),
        };
        let mut peer = Admission::new(Box::new(peer_gate), &settings).sharing(
            (politeness, None),
            Holder {
                run_id: "peer".to_owned(),
                epoch: 1,
                run_folder: "peer".into(),
                delegates: true,
            },
            clock,
            &settings,
        );
        peer.permit_after_hooks();

        let now = Instant::now();
        let first = hooked.admit(now).await.unwrap();
        assert_eq!(first.key, "orig.test");
        // Rewrite orig.test -> target.test: permit is acquired on target.test.
        assert!(matches!(
            hooked.permit(&first.id, "target.test", now).await,
            PermitAnswer::Granted(_)
        ));
        let second = peer.admit(now).await.unwrap();
        let mut peer_wait = peer.permit(&second.id, "target.test", now).await;
        hooked
            .ended(
                &first.id,
                "orig.test",
                Some("target.test"),
                now,
                Ended::BackOff(Some(now + Duration::from_secs(5))),
            )
            .await;
        let woken = match &mut peer_wait {
            PermitAnswer::Wait {
                wakes: Some(wakes), ..
            } => wakes.next().await,
            _ => None,
        };
        (
            ended_calls.lock().clone(),
            recorded_endings.lock().clone(),
            woken,
        )
    });

    assert_eq!(ended_calls, vec![("orig.test".to_owned(), false)]);
    assert_eq!(recorded_endings, vec![("target.test".to_owned(), true)]);
    assert_eq!(woken, Some("target.test".to_owned()));
}

#[test]
fn apply_tightened_caps_tightens_rate_cap_downward_only() {
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::settings::Values;

    let read = |value: serde_json::Value| {
        let map = value.as_object().unwrap().clone();
        Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap()
    };
    let opened = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let gate = RecordingGate {
        waiting: [("1", "a.test"), ("2", "a.test"), ("3", "a.test")]
            .into_iter()
            .collect(),
        rule: SharedRule::new(BackOffRule),
        ended_calls: Arc::default(),
        recorded_endings: Arc::default(),
    };
    let mut admission = Admission::new(Box::new(gate), &opened);
    let start = Instant::now();
    // Uncapped: ready immediately.
    assert!(admission.rate_held(start).is_none());

    // Tighten to 60/min (1s spacing).
    let sixty = resolve(
        &Layers {
            run: read(json!({ "admission": { "max_requests_per_minute": 60 } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    on_the_runtime(async |_| {
        admission.apply_tightened_caps(&sixty).await;
        assert!(admission.admit(start).await.is_some());
        assert_eq!(
            admission.rate_held(start + Duration::from_millis(500)),
            Some(super::RateHeld {
                until: Some(start + Duration::from_secs(1))
            })
        );

        // Loosening to 120/min does NOT widen the tightened cap.
        let looser = resolve(
            &Layers {
                run: read(json!({ "admission": { "max_requests_per_minute": 120 } })),
                ..Layers::default()
            },
            Product::Collie,
            Product::Collie,
        )
        .unwrap();
        admission.apply_tightened_caps(&looser).await;
        assert_eq!(
            admission.rate_held(start + Duration::from_millis(500)),
            Some(super::RateHeld {
                until: Some(start + Duration::from_secs(1))
            })
        );

        // Tightening to 0 admits nothing.
        let zero = resolve(
            &Layers {
                run: read(json!({ "admission": { "max_requests_per_minute": 0 } })),
                ..Layers::default()
            },
            Product::Collie,
            Product::Collie,
        )
        .unwrap();
        admission.apply_tightened_caps(&zero).await;
        assert_eq!(
            admission.rate_held(start + Duration::from_secs(10)),
            Some(super::RateHeld { until: None })
        );
        assert!(
            admission
                .ready_at(start + Duration::from_secs(10))
                .is_none()
        );
    });
}

struct ConfigurableRule(Option<u64>);

impl PermitRule for ConfigurableRule {
    type State = Stateless;

    fn paces(&self) -> bool {
        self.0.is_some()
    }

    fn concurrency(&self) -> Option<u64> {
        self.0
    }

    fn reads(&self, _: Step) {}

    fn admit(&self, _: &Stateless, in_flight: u64, _: SystemTime) -> Verdict {
        if self.0.is_some_and(|cap| in_flight >= cap) {
            Verdict::Busy
        } else {
            Verdict::Go
        }
    }

    fn started(&self, _: &mut Stateless, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut Stateless,
        _: u64,
        _: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }
}

struct DynamicGate {
    waiting: std::collections::VecDeque<(&'static str, &'static str)>,
    held: std::collections::BTreeMap<String, Instant>,
}

impl Gate for DynamicGate {
    fn key(&self, url: &str) -> String {
        url.to_owned()
    }
    fn keys(&self) -> Keys {
        Keys::new(ToOwned::to_owned)
    }
    fn bound(&self) -> usize {
        8
    }
    fn enqueue(&mut self, _: Waiting) -> Placement {
        Placement::Declined
    }
    fn ready_at(&self, now: Instant) -> Option<Instant> {
        let (_, key) = self.waiting.front()?;
        Some(self.held.get(*key).copied().map_or(now, |u| u.max(now)))
    }
    fn admit(&mut self, now: Instant) -> Option<Admitted> {
        if self.ready_at(now)? > now {
            return None;
        }
        let (id, key) = self.waiting.pop_front()?;
        Some(Admitted {
            id: id.to_owned(),
            key: key.to_owned(),
            refill: if self.waiting.is_empty() {
                Refill::QueueEmpty
            } else {
                Refill::None
            },
            refused_until: None,
        })
    }
    fn next_key(&self, _: Instant) -> Option<String> {
        self.waiting.front().map(|(_, key)| (*key).to_owned())
    }
    fn hold(&mut self, key: &str, until: Instant, _: Held) {
        self.held.insert(key.to_owned(), until);
    }
    fn wake(&mut self, key: &str) {
        self.held.remove(key);
    }
    fn rule(&self, settings: &Resolved) -> Option<SharedRule> {
        let cap = settings
            .get::<Option<u64>>(&goodfetch_protocol::politeness::POLITENESS_PROXY_CONCURRENCY);
        Some(SharedRule::new(ConfigurableRule(cap)))
    }
    fn ended(&mut self, _: &str, _: Instant, _: Ended) {}
    fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
        None
    }
}

#[test]
fn apply_tightened_caps_activates_unpaced_politeness_and_never_widens_rule() {
    use std::collections::BTreeMap;

    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::politeness::PolitenessOptions;
    use crate::settings::Values;

    let read = |value: serde_json::Value| {
        let map = value.as_object().unwrap().clone();
        Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap()
    };
    let unpaced = resolve(
        &Layers {
            run: read(json!({ "politeness": { "proxy": { "concurrency": null } } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let cap_one = resolve(
        &Layers {
            run: read(json!({ "politeness": { "proxy": { "concurrency": 1 } } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let cap_four = resolve(
        &Layers {
            run: read(json!({ "politeness": { "proxy": { "concurrency": 4 } } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();

    on_the_runtime(async |owner| {
        let (politeness, own) = Politeness::own(&PolitenessOptions::default());
        let gate = DynamicGate {
            waiting: [("1", "a.test"), ("2", "a.test"), ("3", "a.test")]
                .into_iter()
                .collect(),
            held: BTreeMap::new(),
        };
        let mut admission = Admission::new(Box::new(gate), &unpaced).sharing(
            (politeness, Some(own)),
            Holder {
                run_id: "run-1".to_owned(),
                epoch: 1,
                run_folder: std::path::PathBuf::new(),
                delegates: false,
            },
            Clock::system(),
            &unpaced,
        );
        // Opened unpaced: `shared` is initially None.
        assert!(admission.shared.is_none());

        // Tightening `politeness.domain.concurrency` to 1 activates `shared`!
        admission.apply_tightened_caps(&cap_one).await;
        assert_eq!(
            admission.shared.as_ref().and_then(|s| s.rule.concurrency()),
            Some(1)
        );
        // Trying to loosen to 4 (or null) must NEVER widen `shared.rule`.
        admission.apply_tightened_caps(&cap_four).await;
        assert_eq!(
            admission.shared.as_ref().and_then(|s| s.rule.concurrency()),
            Some(1)
        );
        admission.apply_tightened_caps(&unpaced).await;
        assert_eq!(
            admission.shared.as_ref().and_then(|s| s.rule.concurrency()),
            Some(1)
        );

        let now = Instant::now();
        // First request admits; second is held by the newly-activated concurrency=1 cap.
        let first = admission.admit(now).await.expect("first admits");
        assert!(admission.admit(now).await.is_none());
        admission
            .ended(&first.id, &first.key, None, now, Ended::Done)
            .await;
        let _ = owner;
    });
}

fn lazy_test_politeness(
    env: &goodfetch_test_support::TestEnv,
    shared_owner: &std::sync::Arc<crate::tasks::TaskOwner>,
    run_owner: &crate::tasks::TaskOwner,
    clock: Clock,
) -> crate::politeness::RunPoliteness {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::audit::AuditLog;
    use crate::entropy::Entropy;
    use crate::home::Home;
    use crate::politeness::{
        PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use crate::secrets::{Carried, Keychain, Secrets};

    let home = Home::new(env.home().to_path_buf());
    let secrets = Secrets::new(
        Carried {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: home.clone(),
            entropy: Entropy::seeded(env.seed()),
        },
        Arc::new(AuditLog::of(&home, None, Arc::clone(shared_owner))),
        Arc::clone(shared_owner),
        clock,
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: home.politeness_file(),
        options: PolitenessOptions::default(),
        tables: Vec::new(),
        holder_gone: |_, _| false,
        engine: "test-engine".to_owned(),
        clock,
        secrets,
        owner: shared_owner.part("politeness"),
    }));
    RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: "run-cancel".to_owned(),
        epoch: 1,
        folder: env.home().join("runs").join("run-cancel"),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: run_owner.state_owner(),
    })
}

#[test]
fn apply_tightened_caps_is_cancel_safe_across_lazy_politeness_open() {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Waker};

    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::settings::Values;
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let env = goodfetch_test_support::TestEnv::new();
    let resolve_cap = |cap: serde_json::Value| {
        let map = json!({ "politeness": { "proxy": { "concurrency": cap } } })
            .as_object()
            .unwrap()
            .clone();
        resolve(
            &Layers {
                run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
                ..Layers::default()
            },
            Product::Collie,
            Product::Collie,
        )
        .unwrap()
    };
    let (unpaced, cap_one) = (resolve_cap(json!(null)), resolve_cap(json!(1)));

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::system();
        let shared_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let run_owner = TaskOwner::root(BlockingPolicy::Threads);
        let run_politeness = lazy_test_politeness(&env, &shared_owner, &run_owner, clock);
        let gate = DynamicGate {
            waiting: [("1", "a.test"), ("2", "a.test")].into_iter().collect(),
            held: BTreeMap::new(),
        };
        let mut admission = Admission::new(Box::new(gate), &unpaced)
            .with_deferred_politeness(run_politeness, clock);

        {
            let mut fut = pin!(admission.apply_tightened_caps(&cap_one));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "lazy Politeness open should suspend on first poll"
            );
        }
        assert!(
            admission.shared.is_none(),
            "dropping mid-open leaves shared uninitialized"
        );

        admission.apply_tightened_caps(&cap_one).await;
        assert_eq!(
            admission.shared.as_ref().and_then(|s| s.rule.concurrency()),
            Some(1),
            "retrying after cancel must still activate deferred Politeness"
        );

        admission.close().await;
        run_owner.stop().await;
        shared_owner.stop().await;
    });
}

/// Hop-0 `release_lead_permit` frees the lead domain's shared Permit before
/// hop 1 admits its target domain, breaking AB-BA redirect deadlocks at
/// concurrency 1 while `ended` later cleans up without double-releasing (#4851).
#[test]
fn release_lead_permit_avoids_abba_redirect_deadlock_at_concurrency_one() {
    on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let rule = SharedRule::new(BackOffRule);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000));

        let holder_a = Holder {
            run_id: "run-a".to_owned(),
            epoch: 1,
            run_folder: "run-a".into(),
            delegates: false,
        };
        let gate_a = RecordingGate {
            waiting: [("req-a", "a.test")].into_iter().collect(),
            rule: rule.clone(),
            ended_calls: Arc::default(),
            recorded_endings: Arc::default(),
        };
        let mut run_a = Admission::new(Box::new(gate_a), &settings).sharing(
            (politeness.clone(), None),
            holder_a.clone(),
            clock,
            &settings,
        );
        let holder_b = Holder {
            run_id: "run-b".to_owned(),
            epoch: 1,
            run_folder: "run-b".into(),
            delegates: false,
        };
        let gate_b = RecordingGate {
            waiting: [("req-b", "b.test")].into_iter().collect(),
            rule: rule.clone(),
            ended_calls: Arc::default(),
            recorded_endings: Arc::default(),
        };
        let mut run_b = Admission::new(Box::new(gate_b), &settings).sharing(
            (politeness.clone(), None),
            holder_b.clone(),
            clock,
            &settings,
        );

        let now = Instant::now();
        let wall = clock.wall();
        let lead_a = run_a.admit(now).await.unwrap();
        let lead_b = run_b.admit(now).await.unwrap();
        assert_eq!(lead_a.key, "a.test");
        assert_eq!(lead_b.key, "b.test");

        // Before releasing lead permits, cross-domain hops cannot proceed at concurrency 1.
        assert!(matches!(
            politeness
                .take("b.test", &holder_a, rule.clone(), wall)
                .await
                .unwrap(),
            Taken::Wait(None)
        ));
        assert!(matches!(
            politeness
                .take("a.test", &holder_b, rule.clone(), wall)
                .await
                .unwrap(),
            Taken::Wait(None)
        ));

        // Hop 0 redirects release each lead permit while keeping the request's gate slot.
        run_a.release_lead_permit(&lead_a.id, "a.test").await;
        run_b.release_lead_permit(&lead_b.id, "b.test").await;

        // Now both cross-domain hops acquire permits immediately with zero deadlock.
        let Taken::Granted(hop_a) = politeness
            .take("b.test", &holder_a, rule.clone(), wall)
            .await
            .unwrap()
        else {
            panic!("hop a->b must acquire b.test after b released its lead permit");
        };
        let Taken::Granted(hop_b) = politeness
            .take("a.test", &holder_b, rule.clone(), wall)
            .await
            .unwrap()
        else {
            panic!("hop b->a must acquire a.test after a released its lead permit");
        };

        // Ending the lead requests after lead-permit release must not double-decrement in_flight.
        run_a
            .ended(&lead_a.id, "a.test", Some("b.test"), now, Ended::Done)
            .await;
        run_b
            .ended(&lead_b.id, "b.test", Some("a.test"), now, Ended::Done)
            .await;
        // Hop permits are still held, so a third request on b.test must still see Busy.
        assert!(matches!(
            politeness
                .take("b.test", &holder_a, rule.clone(), wall)
                .await
                .unwrap(),
            Taken::Wait(None)
        ));

        let _ = politeness
            .give_back(hop_a, rule.clone(), Ending::Done, wall)
            .await;
        let _ = politeness.give_back(hop_b, rule, Ending::Done, wall).await;
        run_a.close().await;
        run_b.close().await;
    });
}

/// A 429 + `Retry-After` on a redirected answering domain records the shared
/// hold on `target.test` across sharing Runs via `record_ending` without
/// double-releasing `target.test`'s `in_flight` count (#4851).
#[test]
fn answering_domain_429_and_retry_after_shared_across_runs_without_double_release() {
    #[derive(Clone, Debug, Default)]
    struct HoldState {
        until: Option<SystemTime>,
    }
    impl KeyState for HoldState {
        type Key = str;
        type Reads = ();
        type Writes = ();

        fn load(_: &Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
            Ok(Self::default())
        }

        fn save(&self, _: &Connection, _: &str, (): &()) -> rusqlite::Result<()> {
            Ok(())
        }

        fn load_from(tables: &MemoryTables, key: &str, (): ()) -> Self {
            let until = tables
                .get::<std::collections::BTreeMap<String, SystemTime>>()
                .and_then(|map| map.get(key).copied());
            Self { until }
        }

        fn save_to(&self, tables: &mut MemoryTables, key: &str, (): &()) {
            let map = tables.get_mut::<std::collections::BTreeMap<String, SystemTime>>();
            if let Some(until) = self.until {
                map.insert(key.to_owned(), until);
            }
        }
    }
    struct HoldRule;
    impl PermitRule for HoldRule {
        type State = HoldState;
        fn reads(&self, _: Step) {}
        fn concurrency(&self) -> Option<u64> {
            Some(1)
        }
        fn admit(&self, state: &HoldState, in_flight: u64, now: SystemTime) -> Verdict {
            if let Some(until) = state.until
                && until > now
            {
                return Verdict::Until(until, Hold::BackOff);
            }
            if in_flight >= 1 {
                Verdict::Busy
            } else {
                Verdict::Go
            }
        }
        fn started(&self, _: &mut HoldState, _: SystemTime) {}
        fn ended(
            &self,
            state: &mut HoldState,
            _: u64,
            ending: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ()) {
            if let Ending::TooManyRequests(Some(until)) = ending {
                state.until = Some(until);
                (Some(until), ())
            } else {
                (None, ())
            }
        }
    }

    on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let rule = SharedRule::new(HoldRule);
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let clock = Clock::paused(wall);

        let ended_calls = Arc::new(Mutex::new(Vec::new()));
        let recorded_endings = Arc::new(Mutex::new(Vec::new()));
        let gate_1 = RecordingGate {
            waiting: [("r1", "origin.test")].into_iter().collect(),
            rule: rule.clone(),
            ended_calls: Arc::clone(&ended_calls),
            recorded_endings: Arc::clone(&recorded_endings),
        };
        let mut run_1 = Admission::new(Box::new(gate_1), &settings).sharing(
            (politeness.clone(), None),
            Holder {
                run_id: "run-1".to_owned(),
                epoch: 1,
                run_folder: "run-1".into(),
                delegates: false,
            },
            clock,
            &settings,
        );
        let holder_2 = Holder {
            run_id: "run-2".to_owned(),
            epoch: 1,
            run_folder: "run-2".into(),
            delegates: false,
        };
        let gate_2 = RecordingGate {
            waiting: [("r2", "target.test")].into_iter().collect(),
            rule: rule.clone(),
            ended_calls: Arc::default(),
            recorded_endings: Arc::default(),
        };
        let mut run_2 = Admission::new(Box::new(gate_2), &settings).sharing(
            (politeness.clone(), None),
            holder_2.clone(),
            clock,
            &settings,
        );

        let now = Instant::now();
        let lead = run_1.admit(now).await.unwrap();
        // Redirect released lead permit on origin.test before hop 1 on target.test finished.
        run_1.release_lead_permit(&lead.id, "origin.test").await;
        run_1
            .ended(
                &lead.id,
                "origin.test",
                Some("target.test"),
                now,
                Ended::TooManyRequests(Some(now + Duration::from_mins(1))),
            )
            .await;

        assert_eq!(*ended_calls.lock(), vec![("origin.test".to_owned(), false)]);
        assert_eq!(
            *recorded_endings.lock(),
            vec![("target.test".to_owned(), true)]
        );

        // Sharing Run 2 trying to admit target.test observes the 60s hold.
        let taken = politeness
            .take("target.test", &holder_2, rule, wall)
            .await
            .unwrap();
        assert!(
            matches!(taken, Taken::Wait(Some((until, Hold::BackOff))) if until == wall + Duration::from_mins(1)),
            "sharing run must observe target.test 60s hold, got {taken:?}"
        );

        run_1.close().await;
        run_2.close().await;
    });
}

/// Under `politeness.sharing: "run"` (`OwnPoliteness`, `concurrency: 1`), when
/// a redirected request releases its lead Permit and later settles `Ended::Done`
/// on the same domain, a waiter parked in `Held::Concurrency` wakes immediately
/// at `now` instead of stalling for `reclaim_check` (Spec #4754 / #4851).
#[test]
fn own_politeness_release_lead_permit_same_domain_done_wakes_waiter_immediately() {
    use std::collections::{BTreeMap, VecDeque};

    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::politeness::PolitenessOptions;
    use crate::settings::Values;

    let read = |value: serde_json::Value| {
        let map = value.as_object().unwrap().clone();
        Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap()
    };
    let cap_one = resolve(
        &Layers {
            run: read(json!({ "politeness": { "proxy": { "concurrency": 1 } } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();

    on_the_runtime(async |_owner| {
        let (politeness, own) = Politeness::own(&PolitenessOptions::default());
        let holder = Holder {
            run_id: "run-own".to_owned(),
            epoch: 1,
            run_folder: std::path::PathBuf::new(),
            delegates: false,
        };
        let gate = DynamicGate {
            waiting: VecDeque::from([("a1", "a.test"), ("a2", "a.test")]),
            held: BTreeMap::new(),
        };
        let mut admission = Admission::new(Box::new(gate), &cap_one).sharing(
            (politeness.clone(), Some(own)),
            holder.clone(),
            Clock::system(),
            &cap_one,
        );
        let now = Instant::now();
        // a1 takes the sole lead permit on a.test.
        let a1 = admission.admit(now).await.expect("a1 admits");
        // Hop 0 redirect releases a1's lead permit.
        admission.release_lead_permit(&a1.id, "a.test").await;
        // Hop 1 acquires a direct permit on a.test (simulating ChainGate taking
        // the same-domain hop permit while a1 is still in flight), while the
        // driver serves `OwnPoliteness` beside it.
        let hop_rule = SharedRule::new(ConfigurableRule(Some(1)));
        let take_hop = politeness.take("a.test", &holder, hop_rule.clone(), SystemTime::UNIX_EPOCH);
        tokio::pin!(take_hop);
        let taken = loop {
            tokio::select! {
                res = &mut take_hop => break res.unwrap(),
                () = admission.serve_politeness() => {}
            }
        };
        let Taken::Granted(hop_permit) = taken else {
            panic!("hop 1 must take a.test permit after lead permit release");
        };
        // While hop 1 holds the permit, a2 tries to admit and gets parked in
        // `self.gate.hold("a.test", now + reclaim_check, Held::Concurrency)`.
        assert!(
            admission.admit(now).await.is_none(),
            "a2 must be held while hop 1 holds the permit"
        );
        assert!(
            admission.ready_at(now).is_some_and(|at| at > now),
            "a2 must be parked past now while hop 1 holds the permit"
        );
        // Hop 1 finishes and returns its permit (OwnPoliteness emits no wake).
        let give_back_hop =
            politeness.give_back(hop_permit, hop_rule, Ending::Done, SystemTime::UNIX_EPOCH);
        tokio::pin!(give_back_hop);
        let _ = loop {
            tokio::select! {
                res = &mut give_back_hop => break res.unwrap(),
                () = admission.serve_politeness() => {}
            }
        };
        // a1 settles Ended::Done (with lead permit already released): Admission
        // must wake a.test so a2 becomes ready immediately at `now`.
        admission
            .ended(&a1.id, "a.test", Some("a.test"), now, Ended::Done)
            .await;
        assert_eq!(
            admission.ready_at(now),
            Some(now),
            "a2 must wake immediately at now after same-domain Ended::Done"
        );
        let a2 = admission
            .admit(now)
            .await
            .expect("a2 must admit immediately at now");
        assert_eq!(a2.id, "a2");
        admission.close().await;
    });
}

/// Extreme `Retry-After` deadlines passed to `Admission::ended` saturate rather
/// than panicking on `SystemTime + Duration` or `Instant + Duration` overflow.
#[test]
fn ended_saturates_extreme_retry_after_without_panicking() {
    on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let clock = Clock::paused(wall);
        let gate = DynamicGate {
            waiting: [("r1", "a.test")].into_iter().collect(),
            held: std::collections::BTreeMap::new(),
        };
        let mut admission = Admission::new(Box::new(gate), &settings).sharing(
            (politeness, None),
            Holder {
                run_id: "run-extreme".to_owned(),
                epoch: 1,
                run_folder: "run-extreme".into(),
                delegates: false,
            },
            clock,
            &settings,
        );
        let now = Instant::now();
        let far = crate::retry_after::saturating_add_instant(now, Duration::MAX);
        admission
            .ended("r1", "a.test", None, now, Ended::TooManyRequests(Some(far)))
            .await;
        admission.close().await;
    });
}

/// Under `politeness.sharing: "run"` (`OwnPoliteness`, `concurrency: 1`), when
/// `a1` on `a.test` redirects to `b.test` (`release_lead_permit("a1", "a.test")`),
/// queued `b1` on `b.test` hits `Taken::Wait(None)` (parked in `shared.waiting`
/// and `Held::Concurrency`), and `a1` later settles `Ended::Done` on `b.test`,
/// `b1` wakes immediately at `now` without waiting for `reclaim_check`
/// (Spec #4754 / #4851).
#[test]
fn own_politeness_release_lead_permit_cross_domain_done_wakes_target_waiter_immediately() {
    use std::collections::{BTreeMap, VecDeque};

    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::politeness::PolitenessOptions;
    use crate::settings::Values;

    let read = |value: serde_json::Value| {
        let map = value.as_object().unwrap().clone();
        Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap()
    };
    let cap_one = resolve(
        &Layers {
            run: read(json!({ "politeness": { "proxy": { "concurrency": 1 } } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();

    on_the_runtime(async |_owner| {
        let (politeness, own) = Politeness::own(&PolitenessOptions::default());
        let holder = Holder {
            run_id: "run-own-cross".to_owned(),
            epoch: 1,
            run_folder: std::path::PathBuf::new(),
            delegates: false,
        };
        let gate = DynamicGate {
            waiting: VecDeque::from([("a1", "a.test"), ("b1", "b.test")]),
            held: BTreeMap::new(),
        };
        let mut admission = Admission::new(Box::new(gate), &cap_one).sharing(
            (politeness.clone(), Some(own)),
            holder.clone(),
            Clock::system(),
            &cap_one,
        );
        let now = Instant::now();
        // a1 takes the sole lead permit on a.test.
        let a1 = admission.admit(now).await.expect("a1 admits");
        // Redirect from a.test -> b.test releases a1's lead permit on a.test.
        admission.release_lead_permit(&a1.id, "a.test").await;
        // Hop 1 acquires a direct permit on b.test while a1 is still in flight.
        let hop_rule = SharedRule::new(ConfigurableRule(Some(1)));
        let take_hop = politeness.take("b.test", &holder, hop_rule.clone(), SystemTime::UNIX_EPOCH);
        tokio::pin!(take_hop);
        let taken = loop {
            tokio::select! {
                res = &mut take_hop => break res.unwrap(),
                () = admission.serve_politeness() => {}
            }
        };
        let Taken::Granted(hop_permit) = taken else {
            panic!("hop 1 must take b.test permit");
        };
        // While hop 1 holds b.test's sole permit, b1 tries to admit and gets
        // parked in `shared.waiting` + `Held::Concurrency`.
        assert!(
            admission.admit(now).await.is_none(),
            "b1 must be held while hop 1 holds b.test permit"
        );
        assert!(
            admission.ready_at(now).is_some_and(|at| at > now),
            "b1 must be parked past now while hop 1 holds b.test permit"
        );
        // Hop 1 finishes and returns its b.test permit (OwnPoliteness emits no wake).
        let give_back_hop =
            politeness.give_back(hop_permit, hop_rule, Ending::Done, SystemTime::UNIX_EPOCH);
        tokio::pin!(give_back_hop);
        let _ = loop {
            tokio::select! {
                res = &mut give_back_hop => break res.unwrap(),
                () = admission.serve_politeness() => {}
            }
        };
        // a1 settles Ended::Done with effective_key = Some("b.test"): Admission
        // must wake b.test immediately at `now`.
        admission
            .ended(&a1.id, "a.test", Some("b.test"), now, Ended::Done)
            .await;
        assert_eq!(
            admission.ready_at(now),
            Some(now),
            "b1 must wake immediately at now after cross-domain Ended::Done"
        );
        let b1 = admission
            .admit(now)
            .await
            .expect("b1 must admit immediately at now");
        assert_eq!(b1.id, "b1");
        admission.close().await;
    });
}

/// Far-future `Taken::Wait(Some((until, Hold::BackOff)))` returned by shared
/// Politeness saturates cleanly in `Admission::admit`, `Admission::permit`,
/// and `SecondCopies::take` without panicking on `Instant` overflow (#4851).
#[test]
fn far_future_taken_wait_saturates_in_admit_permit_and_second_copies() {
    use std::collections::{BTreeMap, VecDeque};

    struct FarFutureRule(SystemTime);
    impl PermitRule for FarFutureRule {
        type State = Stateless;
        fn reads(&self, _: Step) {}
        fn concurrency(&self) -> Option<u64> {
            Some(1)
        }
        fn admit(&self, _: &Stateless, _: u64, _: SystemTime) -> Verdict {
            Verdict::Until(self.0, Hold::BackOff)
        }
        fn started(&self, _: &mut Stateless, _: SystemTime) {}
        fn ended(
            &self,
            _: &mut Stateless,
            _: u64,
            _: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ()) {
            (None, ())
        }
    }
    struct FixedRuleGate {
        waiting: VecDeque<(&'static str, &'static str)>,
        held: BTreeMap<String, Instant>,
        rule: SharedRule,
    }
    impl Gate for FixedRuleGate {
        fn key(&self, url: &str) -> String {
            url.to_owned()
        }
        fn keys(&self) -> Keys {
            Keys::new(ToOwned::to_owned)
        }
        fn bound(&self) -> usize {
            4
        }
        fn enqueue(&mut self, _: Waiting) -> Placement {
            Placement::Declined
        }
        fn ready_at(&self, now: Instant) -> Option<Instant> {
            let (_, key) = self.waiting.front()?;
            Some(self.held.get(*key).copied().map_or(now, |at| at.max(now)))
        }
        fn admit(&mut self, now: Instant) -> Option<Admitted> {
            let &(id, key) = self.waiting.front()?;
            if self.held.get(key).is_some_and(|&at| at > now) {
                return None;
            }
            self.waiting.pop_front();
            Some(Admitted {
                id: id.to_owned(),
                key: key.to_owned(),
                refill: if self.waiting.is_empty() {
                    Refill::QueueEmpty
                } else {
                    Refill::None
                },
                refused_until: None,
            })
        }
        fn next_key(&self, now: Instant) -> Option<String> {
            let (_, key) = self.waiting.front()?;
            if self.held.get(*key).is_some_and(|&at| at > now) {
                return None;
            }
            Some((*key).to_owned())
        }
        fn waiting_under(&self, key: &str) -> usize {
            self.waiting.iter().filter(|(_, k)| *k == key).count()
        }
        fn hold(&mut self, key: &str, until: Instant, _: Held) {
            self.held.insert(key.to_owned(), until);
        }
        fn wake(&mut self, key: &str) {
            self.held.remove(key);
        }
        fn rule(&self, _: &Resolved) -> Option<SharedRule> {
            Some(self.rule.clone())
        }
        fn ended(&mut self, _: &str, _: Instant, _: Ended) {}
        fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
            None
        }
    }

    let far_wall = crate::retry_after::saturating_add_wall(
        SystemTime::UNIX_EPOCH,
        Duration::from_secs(u64::MAX / 2),
    );
    let rule = SharedRule::new(FarFutureRule(far_wall));

    on_the_runtime(async |owner| {
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let clock = Clock::paused(wall);
        let holder = Holder {
            run_id: "run-far-wait".to_owned(),
            epoch: 1,
            run_folder: "run-far-wait".into(),
            delegates: false,
        };
        let now = Instant::now();

        // 1. Admission::admit saturates without panicking.
        let gate_admit = FixedRuleGate {
            waiting: VecDeque::from([("r1", "far.test")]),
            held: BTreeMap::new(),
            rule: rule.clone(),
        };
        let mut admit_run = Admission::new(Box::new(gate_admit), &settings).sharing(
            (politeness.clone(), None),
            holder.clone(),
            clock,
            &settings,
        );
        assert!(admit_run.admit(now).await.is_none());
        assert!(admit_run.ready_at(now).is_some_and(|at| at > now));
        admit_run.close().await;

        // 2. Admission::permit saturates without panicking.
        let gate_permit = FixedRuleGate {
            waiting: VecDeque::from([("r2", "far.test")]),
            held: BTreeMap::new(),
            rule: rule.clone(),
        };
        let mut permit_run = Admission::new(Box::new(gate_permit), &settings).sharing(
            (politeness.clone(), None),
            holder.clone(),
            clock,
            &settings,
        );
        permit_run.permit_after_hooks();
        let admitted = permit_run.admit(now).await.expect("r2 admits before hooks");
        let answer = permit_run.permit(&admitted.id, &admitted.key, now).await;
        assert!(
            matches!(answer, PermitAnswer::Wait { until, wakes: None } if until > now),
            "expected saturated PermitAnswer::Wait, got {answer:?}"
        );
        permit_run.close().await;

        // 3. SecondCopies::take saturates without panicking.
        let second = SecondCopies {
            shared: Some(BesideShared {
                politeness,
                holder,
                rule,
                clock,
            }),
            rate: Arc::new(Mutex::new(None)),
        };
        let room = second.take("far.test", now).await;
        assert!(
            matches!(room, Room::Until(until) if until > now),
            "expected saturated Room::Until, got {room:?}"
        );
    });
}

#[test]
fn admission_preserves_all_refill_variants_including_refused_and_shared_paths() {
    struct AlwaysGo;

    impl PermitRule for AlwaysGo {
        type State = Stateless;

        fn reads(&self, _: Step) {}

        fn admit(&self, _: &Stateless, _: u64, _: SystemTime) -> Verdict {
            Verdict::Go
        }

        fn started(&self, _: &mut Stateless, _: SystemTime) {}

        fn ended(
            &self,
            _: &mut Stateless,
            _: u64,
            _: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ()) {
            (None, ())
        }
    }

    struct RefillGate {
        items: std::collections::VecDeque<(&'static str, &'static str, Refill)>,
        rule: SharedRule,
    }

    impl Gate for RefillGate {
        fn key(&self, url: &str) -> String {
            url.to_owned()
        }
        fn keys(&self) -> Keys {
            Keys::new(ToOwned::to_owned)
        }
        fn bound(&self) -> usize {
            4
        }
        fn enqueue(&mut self, _: Waiting) -> Placement {
            Placement::Declined
        }
        fn ready_at(&self, now: Instant) -> Option<Instant> {
            self.items.front().map(|_| now)
        }
        fn admit(&mut self, _: Instant) -> Option<Admitted> {
            let (id, key, refill) = self.items.pop_front()?;
            Some(Admitted {
                id: id.to_owned(),
                key: key.to_owned(),
                refill,
                refused_until: None,
            })
        }
        fn next_key(&self, _: Instant) -> Option<String> {
            self.items.front().map(|(_, key, _)| (*key).to_owned())
        }
        fn waiting_under(&self, key: &str) -> usize {
            self.items.iter().filter(|(_, k, _)| *k == key).count()
        }
        fn hold(&mut self, _: &str, _: Instant, _: Held) {}
        fn wake(&mut self, _: &str) {}
        fn rule(&self, _: &Resolved) -> Option<SharedRule> {
            Some(self.rule.clone())
        }
        fn ended(&mut self, _: &str, _: Instant, _: Ended) {}
        fn journal(&mut self, _: SystemTime, _: Instant) -> Option<Journal> {
            None
        }
    }

    on_the_runtime(async |owner| {
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let politeness = Politeness::in_memory(&PolitenessOptions::default(), owner).unwrap();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_hours(100);
        let clock = Clock::paused(wall);
        let now = clock.now();
        let holder = Holder {
            run_id: "run-refill".to_owned(),
            epoch: 1,
            run_folder: "run-refill".into(),
            delegates: false,
        };
        let gate = RefillGate {
            items: std::collections::VecDeque::from([
                ("a1", "a.test", Refill::None),
                ("a2", "a.test", Refill::LaneDrained),
                ("a3", "a.test", Refill::QueueEmpty),
                ("r1", "refused.test", Refill::LaneDrained),
            ]),
            rule: SharedRule::new(AlwaysGo),
        };
        let mut admission = Admission::new(Box::new(gate), &settings).sharing(
            (politeness, None),
            holder,
            clock,
            &settings,
        );
        let asked = wall + Duration::from_secs(600);
        admission.refuse("refused.test", now + Duration::from_secs(60), asked);

        let first = admission.admit(now).await.expect("a1");
        assert_eq!(first.refill, Refill::None);
        assert!(!first.refill.needed());
        assert!(!first.refill.before_next_turn());
        admission
            .ended(&first.id, &first.key, None, now, Ended::Done)
            .await;

        let second = admission.admit(now).await.expect("a2");
        assert_eq!(second.refill, Refill::LaneDrained);
        assert!(second.refill.needed());
        assert!(second.refill.before_next_turn());
        admission
            .ended(&second.id, &second.key, None, now, Ended::Done)
            .await;

        let third = admission.admit(now).await.expect("a3");
        assert_eq!(third.refill, Refill::QueueEmpty);
        assert!(third.refill.needed());
        assert!(!third.refill.before_next_turn());
        admission
            .ended(&third.id, &third.key, None, now, Ended::Done)
            .await;

        let refused = admission.admit(now).await.expect("r1");
        assert_eq!(refused.refill, Refill::LaneDrained);
        assert_eq!(refused.refused_until, Some(asked));
        admission.close().await;
    });
}
