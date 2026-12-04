//! The Client of the model-based tests, which drive an Attached engine
//! from outside its runtime, one message at a time, and stop it, crash it
//! and start another in the same home.

use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use goodfetch_engine::Dependencies;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use proptest::test_runner::{Config, RngSeed, TestRunner};
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::runtime::Runtime;

use super::engine;

/// The Client's end of an Attached engine's Connection, and the runtime the
/// engine runs on as a task of its own owner.
pub(super) struct BlockingClient {
    pub(super) runtime: Runtime,
    owner: TaskOwner,
    lines: Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
}

impl BlockingClient {
    /// Runs an engine on `runtime`, on the `Dependencies` that
    /// `dependencies` makes there, and says `hello` to it.
    pub(super) fn attach(runtime: Runtime, dependencies: impl FnOnce() -> Dependencies) -> Self {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (reader, writer) = runtime.block_on(async { attach(&owner, dependencies()).await });
        let mut client = Self {
            runtime,
            owner,
            lines: BufReader::new(reader).lines(),
            writer,
        };
        client.hello();
        client
    }

    /// Runs another engine, once the last one stopped, and says `hello` to
    /// it.
    pub(super) fn reattach(&mut self, dependencies: impl FnOnce() -> Dependencies) {
        self.owner = TaskOwner::root(BlockingPolicy::Inline);
        let owner = &self.owner;
        let (reader, writer) = self
            .runtime
            .block_on(async { attach(owner, dependencies()).await });
        self.lines = BufReader::new(reader).lines();
        self.writer = writer;
        self.hello();
    }

    pub(super) fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_vec(message).unwrap();
        line.push(b'\n');
        self.runtime.block_on(self.writer.write_all(&line)).unwrap();
    }

    pub(super) fn next(&mut self) -> Value {
        let line = self
            .runtime
            .block_on(self.lines.next_line())
            .unwrap()
            .expect("the engine closed early");
        serde_json::from_str(&line).unwrap()
    }

    fn hello(&mut self) {
        self.send(&json!({
            "jsonrpc": "2.0", "id": "hello", "method": "hello",
            "params": { "protocol_version": "0.1", "surface": "rust", "needs": "foxhound", "product_version": "1.4.0" },
        }));
        assert_eq!(self.next()["result"]["product"], "foxhound");
    }

    /// Closes the Connection and waits for the engine to stop.
    pub(super) fn stop(&mut self) {
        self.runtime.block_on(self.writer.shutdown()).unwrap();
        while self
            .runtime
            .block_on(self.lines.next_line())
            .unwrap()
            .is_some()
        {}
        self.runtime.block_on(self.owner.wait());
    }
}

/// Runs an Attached engine on `dependencies` as a task of `owner`, and
/// connects to it.
async fn attach(
    owner: &TaskOwner,
    dependencies: Dependencies,
) -> (ConnectionReader, ConnectionWriter) {
    let (network, dialer) = transport::in_memory();
    let engine = engine();
    owner.spawn(async move {
        engine
            .run_attached(Network::InMemory(network), dependencies)
            .await
            .unwrap();
    });
    dialer.connect().await.unwrap().split()
}

/// Runs a `StateMachineTest` across deterministic parallel shards when
/// `config.cases >= 16`, preserving exact total case count, persisted
/// regression replay (on shard 0), deterministic seeding, and full shrinking.
pub(super) fn run_state_machine_sharded<T>(
    mut config: Config,
    source_file: &'static str,
    test_name: &'static str,
    transitions: Range<usize>,
) where
    T: StateMachineTest + 'static,
    <T::Reference as ReferenceStateMachine>::State: 'static,
    <T::Reference as ReferenceStateMachine>::Transition: 'static,
{
    const MAX_SHARDS: usize = 6;
    config.source_file = Some(source_file);
    config.test_name = Some(test_name);

    let shards = if config.cases >= 16 {
        std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(MAX_SHARDS)
            .min(config.cases as usize)
    } else {
        1
    };

    if shards <= 1 {
        run_shard::<T>(&config, transitions, 0);
        return;
    }

    let count = u32::try_from(shards).unwrap();
    let base = config.cases / count;
    let rem = config.cases % count;
    let rng_seed = config.rng_seed;
    let persistence = config.failure_persistence.take();
    let first_config = Config {
        cases: base + u32::from(rem > 0),
        failure_persistence: persistence,
        ..config.clone()
    };
    let parent_name = std::thread::current()
        .name()
        .unwrap_or(test_name)
        .to_owned();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(shards - 1);
        for index in 1..shards {
            let ordinal = u32::try_from(index).unwrap();
            let worker_config = Config {
                cases: base + u32::from(ordinal < rem),
                rng_seed: derive_shard_seed(rng_seed, u64::from(ordinal)),
                failure_persistence: None,
                ..config.clone()
            };
            let transitions = transitions.clone();
            let handle = std::thread::Builder::new()
                .name(format!("{parent_name}#shard-{index}"))
                .spawn_scoped(scope, move || {
                    run_shard::<T>(&worker_config, transitions, index);
                })
                .expect("invariant: state machine test shard thread spawns");
            handles.push(handle);
        }
        let mut first_failure = catch_unwind(AssertUnwindSafe(|| {
            run_shard::<T>(&first_config, transitions, 0);
        }))
        .err();
        for handle in handles {
            if let Err(payload) = handle.join()
                && first_failure.is_none()
            {
                first_failure = Some(payload);
            }
        }
        if let Some(payload) = first_failure {
            resume_unwind(payload);
        }
    });
}

fn derive_shard_seed(seed: RngSeed, shard: u64) -> RngSeed {
    match seed {
        RngSeed::Fixed(base) if shard > 0 => {
            RngSeed::Fixed(base.wrapping_add(shard.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
        }
        other => other,
    }
}

fn run_shard<T>(config: &Config, transitions: Range<usize>, shard: usize)
where
    T: StateMachineTest,
{
    let strategy =
        <<T as StateMachineTest>::Reference as ReferenceStateMachine>::sequential_strategy(
            transitions,
        );
    let mut runner = TestRunner::new(config.clone());
    runner
        .run(&strategy, |(initial_state, seq, seen_counter)| {
            T::test_sequential(config.clone(), initial_state, seq, seen_counter);
            Ok(())
        })
        .unwrap_or_else(|error| panic!("state machine shard {shard} failed: {error}"));
}
