//! Foxhound `LazyFS` power-cut crash recovery suite (Spec `#4668`, `#4679`;
//! ADRs 0002, 0060, 0103, 0138, 0142).
//!
//! Every test lives inside `mod lazyfs` so nextest's existing
//! `kind(test) & test(/^lazyfs::/)` filter automatically selects this suite in
//! `lazyfs-smoke` / `just lazyfs-test` and excludes it from non-FUSE `T1`,
//! `T2`, and `nextest-t3` runs without altering `.config/nextest.toml`.
#![cfg(target_os = "linux")]
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous LazyFS integration tests inspect run/sink files and poll on the real clock outside async workers"
)]

mod lazyfs {
    use std::collections::{BTreeSet, VecDeque};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use goodfetch_protocol::catalog::Product;
    use goodfetch_test_client::{Attached, Hello, HomeLayout};
    use goodfetch_test_lazyfs::LazyFs;
    use goodfetch_test_support::{MESSAGE_DEADLINE, ProvingGround, TestEnv};
    use rusqlite::Connection;
    use serde_json::{Value, json};

    /// Foxhound executable under test.
    const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

    /// Deterministic Proving ground seed for Foxhound LazyFS recovery tests.
    const SEED: u64 = 4679;

    /// Environment variable naming the SQLite Sink destination path.
    const SINK_DB_ENV: &str = "LAZYFS_SINK_DATABASE";

    /// Maximum time to wait for the background SQLite Sink worker to commit
    /// already-committed Dataset Records before pulling the plug.
    const SINK_WAIT_DEADLINE: Duration = Duration::from_secs(10);

    /// Thin JSON-RPC driver over [`Attached`] for live Foxhound crawls:
    /// matches replies strictly by `id` (never confusing server-to-client
    /// requests or `$/cancel` notifications for an RPC reply) and buffers any
    /// interleaved `crawl_request.handle` requests so subsequent handler loops
    /// never drop work.
    struct CrawlClient {
        engine: Attached,
        pending_handles: VecDeque<Value>,
    }

    impl CrawlClient {
        fn new(engine: Attached) -> Self {
            Self {
                engine,
                pending_handles: VecDeque::new(),
            }
        }

        fn is_reply_to(message: &Value, id: &str) -> bool {
            message.get("method").is_none() && message["id"] == id
        }

        fn send(&mut self, message: &Value) {
            self.engine.send(message);
        }

        /// Sends a JSON-RPC request `method` under `id` and reads from the
        /// wire until its matching reply arrives, buffering any interleaved
        /// `crawl_request.handle` requests for later delivery and skipping
        /// notifications such as `$/cancel`.
        fn ask_reply(&mut self, id: &str, method: &str, params: &Value) -> Value {
            self.engine.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }));
            loop {
                let msg = self
                    .engine
                    .next()
                    .unwrap_or_else(|| panic!("engine closed while waiting for {method} ({id})"));
                if Self::is_reply_to(&msg, id) {
                    return msg;
                }
                if msg["method"] == "crawl_request.handle" {
                    self.pending_handles.push_back(msg);
                } else if msg.get("method").is_none() {
                    panic!("unexpected JSON-RPC reply while waiting for {method} ({id}): {msg}");
                }
            }
        }

        /// Returns the next buffered `crawl_request.handle` if one arrived
        /// during an earlier RPC, otherwise reads the next message from the
        /// engine.
        fn next_message(&mut self, context: &str) -> Value {
            if let Some(buffered) = self.pending_handles.pop_front() {
                return buffered;
            }
            self.engine
                .next()
                .unwrap_or_else(|| panic!("engine closed while {context}"))
        }

        /// Reads the next message directly from the engine wire (used by
        /// streaming calls such as `run.records`).
        fn next_wire(&mut self, context: &str) -> Value {
            self.engine
                .next()
                .unwrap_or_else(|| panic!("engine closed while {context}"))
        }

        fn kill(self) {
            self.engine.kill();
        }

        fn finished(self) -> bool {
            self.engine.finished()
        }
    }

    /// Starts an Attached Foxhound engine with `SINK_DB_ENV` optionally set,
    /// performs the `hello` handshake, and declares the `pages` Dataset by
    /// default.
    fn start_foxhound(env: &TestEnv, sink_db: Option<&Path>) -> CrawlClient {
        let sink_path = sink_db.map(Path::to_path_buf);
        let mut engine = Attached::start_with(env, FOXHOUND, MESSAGE_DEADLINE, |cmd| {
            if let Some(path) = &sink_path {
                cmd.env(SINK_DB_ENV, path);
            }
        });
        let opened = engine.open(&Hello::needing(Product::Foxhound).id("hello"));
        assert_eq!(opened["result"]["product"], json!("foxhound"), "{opened}");
        CrawlClient::new(engine.declaring_by_default(&["pages"]))
    }

    /// Builds Proving ground `network.resolve` + `egress.private_ranges`
    /// settings merged with `extra`.
    fn pg_settings(proving_ground: &ProvingGround, extra: &Value) -> Value {
        let resolve: serde_json::Map<String, Value> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), json!([address])))
            .collect();
        let mut settings = json!({
            "network": { "resolve": resolve },
            "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
            "site_preferences": { "respect_robots_txt": false },
            "crawl": { "handler": { "concurrency": 1 } },
        });
        if let (Some(base), Some(more)) = (settings.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        settings
    }

    /// Checks `PRAGMA integrity_check` on a SQLite file and returns `"ok"` on
    /// an intact database.
    fn sqlite_integrity(path: &Path) -> String {
        Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap()
    }

    /// Reads all `(delivery_id, record_number, url)` rows from a SQLite Sink
    /// database if its `records` table and `url` column exist, propagating
    /// transient SQLite errors so callers can retry `SQLITE_BUSY`/`LOCKED`.
    fn try_sqlite_sink_rows(path: &Path) -> rusqlite::Result<Vec<(String, i64, String)>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_millis(200))?;
        // The SQLite sink creates `records` before the first record's
        // `ALTER TABLE records ADD COLUMN url` commits; wait until the column
        // exists rather than failing mid-poll.
        let has_url_column: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('records') WHERE name = 'url')",
            [],
            |row| row.get(0),
        )?;
        if !has_url_column {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT _goodfetch_delivery_id, _goodfetch_record_number, url \
             FROM records ORDER BY _goodfetch_record_number",
        )?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect()
    }

    /// Reads all `(delivery_id, record_number, url)` rows from a quiescent
    /// SQLite Sink database once the writer has stopped.
    fn sqlite_sink_rows(path: &Path) -> Vec<(String, i64, String)> {
        try_sqlite_sink_rows(path).unwrap()
    }

    fn is_sqlite_busy(error: &rusqlite::Error) -> bool {
        matches!(
            error,
            rusqlite::Error::SqliteFailure(err, _)
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }

    /// Polls `sink_path` until at least `expected` rows are committed.
    fn wait_for_sink_rows(sink_path: &Path, expected: usize) -> Vec<(String, i64, String)> {
        let deadline = Instant::now() + SINK_WAIT_DEADLINE;
        loop {
            let rows = match try_sqlite_sink_rows(sink_path) {
                Ok(rows) => rows,
                Err(error) if is_sqlite_busy(&error) => Vec::new(),
                Err(error) => panic!(
                    "reading SQLite sink {} while polling for {expected} rows: {error}",
                    sink_path.display()
                ),
            };
            if rows.len() >= expected {
                return rows;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} rows in SQLite sink {}; currently has {} rows: {rows:?}",
                sink_path.display(),
                rows.len()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Reads all committed Dataset Records from `run_id`'s `pages` Dataset
    /// through the public `run.records` streaming protocol.
    fn read_all_records(engine: &mut CrawlClient, run_id: &str) -> Vec<Value> {
        let call_id = format!("read-{run_id}");
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": call_id,
            "method": "run.records",
            "params": { "run_id": run_id, "dataset": "pages" },
        }));
        engine.send(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": call_id, "credits": 128 },
        }));
        let mut records = Vec::new();
        loop {
            let msg = engine.next_wire("reading records");
            if msg["method"] == "$/record" && msg["params"]["id"] == call_id {
                records.push(msg["params"]["record"].clone());
            } else if CrawlClient::is_reply_to(&msg, &call_id) {
                assert!(
                    msg.get("result").is_some(),
                    "run.records failed for {run_id}: {msg}"
                );
                return records;
            }
        }
    }

    /// Helper driving an interactive handler session until `stop_after` pages
    /// have been pushed & answered, and then waits for the next in-flight
    /// `crawl.handle` request (returning it without answering so the caller can
    /// pause/checkpoint/kill mid-attempt).
    fn handle_until_inflight(
        engine: &mut CrawlClient,
        stop_after: usize,
        mut on_page: impl FnMut(&mut CrawlClient, &Value, usize),
    ) -> Value {
        let mut completed = 0usize;
        loop {
            let msg = engine.next_message("waiting for crawl_request.handle");
            if msg["method"] == "crawl_request.handle" {
                let params = msg["params"].clone();
                if completed >= stop_after {
                    return msg;
                }
                completed += 1;
                on_page(engine, &params, completed);
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {},
                }));
            }
        }
    }

    /// Pushes a single `{ "url": ... }` Record into `pages` for the current
    /// `crawl.handle` attempt and asserts acknowledgement.
    fn push_page_record(engine: &mut CrawlClient, params: &Value, seq: usize) {
        let push_id = format!("push-{seq}");
        let url = params["crawl_request"]["url"].clone();
        let reply = engine.ask_reply(
            &push_id,
            "crawl_request.push",
            &json!({
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "dataset": "pages",
                "records": [{ "url": url }],
            }),
        );
        assert!(reply.get("result").is_some(), "push failed: {reply}");
    }

    /// Enqueues `url` into the Frontier from the active `crawl.handle` attempt.
    fn enqueue_from_attempt(engine: &mut CrawlClient, params: &Value, url: &str, seq: usize) {
        let enq_id = format!("enq-{seq}");
        let reply = engine.ask_reply(
            &enq_id,
            "crawl_request.enqueue",
            &json!({
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "url": url,
                "label": "page",
            }),
        );
        assert!(reply.get("result").is_some(), "enqueue failed: {reply}");
    }

    /// Drives `run.finish` while answering every remaining `crawl.handle`
    /// request by pushing its URL to the `pages` Dataset.
    fn finish_handling_remaining(engine: &mut CrawlClient, run_id: &str) -> Value {
        let finish_id = format!("finish-{run_id}");
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": finish_id,
            "method": "run.finish",
            "params": { "run_id": run_id },
        }));
        let mut seq = 100usize;
        loop {
            let msg = engine.next_message("waiting for run.finish");
            if msg["method"] == "crawl_request.handle" {
                seq += 1;
                let params = msg["params"].clone();
                push_page_record(engine, &params, seq);
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {},
                }));
            } else if CrawlClient::is_reply_to(&msg, &finish_id) {
                return msg;
            }
        }
    }

    /// Starts a new `pages` crawl for `run_id` and asserts `started_as == "new"`.
    fn start_pages_crawl(
        engine: &mut CrawlClient,
        run_id: &str,
        seeds: &[Value],
        settings: &Value,
    ) {
        let started = engine.ask_reply(
            "start",
            "crawl.start",
            &json!({
                "run_id": run_id,
                "seeds": seeds,
                "labels": { "page": {} },
                "datasets": [{ "name": "pages" }],
                "settings": settings,
            }),
        );
        assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
    }

    /// Resumes `run_id` on a fresh engine, finishes all remaining Frontier
    /// URLs, returns all committed `pages` Dataset Records, and asserts clean
    /// engine exit.
    fn resume_and_finish_records(
        env: &TestEnv,
        sink_db: Option<&Path>,
        run_id: &str,
        settings: &Value,
        checkpoint: Option<&str>,
    ) -> Vec<Value> {
        let mut engine = start_foxhound(env, sink_db);
        let mut params = json!({ "run_id": run_id, "settings": settings });
        if let Some(ckpt) = checkpoint {
            params["checkpoint"] = json!(ckpt);
        }
        let resumed = engine.ask_reply("resume", "run.resume", &params);
        assert_eq!(
            resumed["result"]["started_as"],
            json!("resumed"),
            "{resumed}"
        );
        let finished = finish_handling_remaining(&mut engine, run_id);
        assert_eq!(
            finished["result"]["lifecycle"],
            json!("finished"),
            "{finished}"
        );
        let records = read_all_records(&mut engine, run_id);
        assert!(engine.finished());
        records
    }

    /// Commits `commit_before_pause` pages cleanly (pushing each Record),
    /// holds the next page in-flight so the crawl cannot either auto-finish or
    /// dispatch another page while `run.pause` is in flight, then pauses
    /// cleanly and verifies `lifecycle == "stopped"`.
    fn run_pages_and_pause(
        env: &TestEnv,
        run_id: &str,
        seeds: &[Value],
        settings: &Value,
        commit_before_pause: usize,
    ) {
        assert!(
            commit_before_pause < seeds.len(),
            "need at least one remaining seed to hold in-flight across run.pause"
        );
        let mut engine = start_foxhound(env, None);
        start_pages_crawl(&mut engine, run_id, seeds, settings);
        // With `crawl.handler.concurrency == 1`, receiving the next in-flight
        // `crawl_request.handle` proves all `commit_before_pause` prior pages
        // have committed, and holding it unanswered keeps the crawl live until
        // `run.pause` cancels and releases it back to pending.
        let _inflight =
            handle_until_inflight(&mut engine, commit_before_pause, |eng, params, seq| {
                push_page_record(eng, params, seq);
            });
        let paused = engine.ask_reply("pause", "run.pause", &json!({ "run_id": run_id }));
        assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        assert!(engine.finished());
    }

    /// Full power cut under `run_state.durability = "full"` and `per_attempt = true`:
    /// Frontier state (seeds + dynamically enqueued URL), Dataset commits, and
    /// fenced SQLite Sink delivery all sit on a `LazyFS`-mounted home. Pulling
    /// power (`kill()` + `clear_cache()`) mid-attempt leaves both `run.sqlite`
    /// and `sink.sqlite` intact (`PRAGMA integrity_check == "ok"`), preserves
    /// all committed Records and Sink rows, and `run.resume` completes the
    /// remaining Frontier URLs with zero duplicates.
    #[test]
    fn power_cut_preserves_frontier_dataset_and_sink_and_resumes_cleanly() {
        let env = TestEnv::for_lazyfs();
        let proving_ground = ProvingGround::start(&env, SEED).unwrap();
        let home = LazyFs::mount(&env, env.home()).unwrap();
        let sink_db = env.home().join("sink.sqlite");

        let seed_urls: Vec<String> = (1..=4)
            .map(|n| proving_ground.url("scale.test", &format!("/items/{n}")))
            .collect();
        let dynamic_url = proving_ground.url("scale.test", "/items/5");
        let seeds: Vec<Value> = seed_urls
            .iter()
            .map(|url| json!({ "url": url, "label": "page" }))
            .collect();
        let crawl_settings = pg_settings(
            &proving_ground,
            &json!({
                "run_state": { "durability": "full", "batch": { "per_attempt": true } },
                "crawl": { "handler": { "concurrency": 1 }, "min_sink_guarantee": "fenced" },
                "sinks": {
                    "local_sqlite": {
                        "type": "sqlite",
                        "datasets": ["pages"],
                        "destination": format!("env:{SINK_DB_ENV}"),
                    },
                },
            }),
        );

        let mut engine = start_foxhound(&env, Some(&sink_db));
        start_pages_crawl(&mut engine, "foxhound-power-cut", &seeds, &crawl_settings);

        // Commit pages 1 and 2 (enqueuing /items/5 on page 1), hold page 3 in-flight.
        let _inflight = handle_until_inflight(&mut engine, 2, |eng, params, seq| {
            push_page_record(eng, params, seq);
            if seq == 1 {
                enqueue_from_attempt(eng, params, &dynamic_url, seq);
            }
        });
        assert_eq!(wait_for_sink_rows(&sink_db, 2).len(), 2);

        // Simulate power loss: kill engine, drop unsynced LazyFS cache, remount.
        engine.kill();
        home.clear_cache().unwrap();
        drop(home);
        let _home = LazyFs::mount(&env, env.home()).unwrap();

        let run_file = HomeLayout::of(env.home()).run_file("foxhound-power-cut");
        assert_eq!(sqlite_integrity(&run_file), "ok");
        assert_eq!(sqlite_integrity(&sink_db), "ok");
        assert_eq!(sqlite_sink_rows(&sink_db).len(), 2);

        let records = resume_and_finish_records(
            &env,
            Some(&sink_db),
            "foxhound-power-cut",
            &crawl_settings,
            None,
        );
        let expected_urls: BTreeSet<String> = seed_urls
            .into_iter()
            .chain(std::iter::once(dynamic_url))
            .collect();
        let record_urls: Vec<String> = records
            .iter()
            .map(|r| r["value"]["url"].as_str().unwrap().to_owned())
            .collect();
        let unique_record_urls: BTreeSet<String> = record_urls.iter().cloned().collect();
        assert_eq!(record_urls.len(), 5, "{record_urls:?}");
        assert_eq!(unique_record_urls, expected_urls);

        let final_sink_rows = sqlite_sink_rows(&sink_db);
        let sink_urls: BTreeSet<String> =
            final_sink_rows.iter().map(|(_, _, u)| u.clone()).collect();
        assert_eq!(final_sink_rows.len(), 5, "{final_sink_rows:?}");
        assert_eq!(sink_urls, expected_urls);
        assert_eq!(sqlite_integrity(&run_file), "ok");
        assert_eq!(sqlite_integrity(&sink_db), "ok");
    }

    /// Separates three distinct failure/stop classes at the effective policy
    /// (`run_state.durability = "fast"`):
    /// 1. Clean stop (`run.pause` + clean shutdown): all committed state
    ///    persists and resumes cleanly.
    /// 2. Abrupt process death (`kill()` WITHOUT `clear_cache()`): OS page
    ///    cache retains writes, `run.sqlite` passes `integrity_check`, and
    ///    resumption completes the crawl with zero corruption.
    /// 3. Power loss (`kill()` WITH `clear_cache()`): unsynced commits under
    ///    `fast` may be dropped, never corrupting `run.sqlite` (`integrity_check
    ///    == "ok"`).
    #[test]
    fn separates_clean_stop_abrupt_death_and_power_loss_under_effective_policy() {
        let env = TestEnv::for_lazyfs();
        let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
        let home = LazyFs::mount(&env, env.home()).unwrap();
        let fast_settings = pg_settings(
            &proving_ground,
            &json!({ "run_state": { "durability": "fast", "batch": { "per_attempt": true } } }),
        );
        let make_seeds = |prefix: u64| -> Vec<Value> {
            (0..3)
                .map(|i| {
                    json!({
                        "url": proving_ground.url("scale.test", &format!("/items/{}", prefix + i)),
                        "label": "page",
                    })
                })
                .collect()
        };

        // 1. Clean stop (`run.pause`).
        run_pages_and_pause(&env, "clean-stop-fast", &make_seeds(10), &fast_settings, 2);
        let clean_records =
            resume_and_finish_records(&env, None, "clean-stop-fast", &fast_settings, None);
        assert_eq!(clean_records.len(), 3);

        // 2. Abrupt process death (`kill()` WITHOUT `clear_cache()`): OS cache survives.
        {
            let mut engine = start_foxhound(&env, None);
            start_pages_crawl(
                &mut engine,
                "abrupt-death-fast",
                &make_seeds(20),
                &fast_settings,
            );
            let _inflight = handle_until_inflight(&mut engine, 1, |eng, params, seq| {
                push_page_record(eng, params, seq);
            });
            engine.kill();
        }
        drop(home);
        let home = LazyFs::mount(&env, env.home()).unwrap();
        assert_eq!(
            sqlite_integrity(&HomeLayout::of(env.home()).run_file("abrupt-death-fast")),
            "ok"
        );
        let abrupt_records =
            resume_and_finish_records(&env, None, "abrupt-death-fast", &fast_settings, None);
        assert_eq!(abrupt_records.len(), 3);

        // 3. Power loss (`kill()` WITH `clear_cache()`) under `fast`: may drop unsynced
        // writes, must NEVER corrupt `run.sqlite`.
        {
            let mut engine = start_foxhound(&env, None);
            start_pages_crawl(
                &mut engine,
                "power-loss-fast",
                &make_seeds(30),
                &fast_settings,
            );
            let _inflight = handle_until_inflight(&mut engine, 1, |eng, params, seq| {
                push_page_record(eng, params, seq);
            });
            engine.kill();
            home.clear_cache().unwrap();
        }
        drop(home);
        let _home = LazyFs::mount(&env, env.home()).unwrap();
        let power_loss_file = HomeLayout::of(env.home()).run_file("power-loss-fast");
        if power_loss_file.exists() {
            assert_eq!(sqlite_integrity(&power_loss_file), "ok");
        }
    }

    /// An explicit `run.checkpoint` acknowledged before a power cut is synced
    /// and survives `clear_cache()`. After deleting the live run folder,
    /// `run.resume` restores the crawl independently from the Checkpoint and
    /// finishes the remaining Frontier URLs cleanly.
    #[test]
    fn explicit_checkpoint_restores_independently_after_power_cut() {
        let env = TestEnv::for_lazyfs();
        let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
        let home = LazyFs::mount(&env, env.home()).unwrap();
        let checkpoint = env.home().join("checkpoints").join("foxhound-ckpt.sqlite");
        let ckpt_location = checkpoint.display().to_string();

        let seed_urls: Vec<String> = (40..44)
            .map(|n| proving_ground.url("scale.test", &format!("/items/{n}")))
            .collect();
        let seeds: Vec<Value> = seed_urls
            .iter()
            .map(|url| json!({ "url": url, "label": "page" }))
            .collect();
        let crawl_settings = pg_settings(
            &proving_ground,
            &json!({ "run_state": { "durability": "full", "batch": { "per_attempt": true } } }),
        );

        let mut engine = start_foxhound(&env, None);
        start_pages_crawl(&mut engine, "ckpt-power-cut", &seeds, &crawl_settings);
        let _inflight = handle_until_inflight(&mut engine, 2, |eng, params, seq| {
            push_page_record(eng, params, seq);
        });
        let checkpointed = engine.ask_reply(
            "ckpt",
            "run.checkpoint",
            &json!({ "run_id": "ckpt-power-cut", "location": ckpt_location }),
        );
        let expected_size = checkpointed["result"]["size"]
            .as_u64()
            .unwrap_or_else(|| panic!("run.checkpoint failed: {checkpointed}"));

        engine.kill();
        home.clear_cache().unwrap();
        drop(home);
        let _home = LazyFs::mount(&env, env.home()).unwrap();

        assert_eq!(std::fs::metadata(&checkpoint).unwrap().len(), expected_size);
        assert_eq!(sqlite_integrity(&checkpoint), "ok");

        // Delete the live run folder so restore comes strictly from the Checkpoint.
        let live_folder = HomeLayout::of(env.home()).run_folder("ckpt-power-cut");
        if live_folder.exists() {
            std::fs::remove_dir_all(&live_folder).unwrap();
        }

        let records = resume_and_finish_records(
            &env,
            None,
            "ckpt-power-cut",
            &crawl_settings,
            Some(&ckpt_location),
        );
        let record_urls: BTreeSet<String> = records
            .iter()
            .map(|r| r["value"]["url"].as_str().unwrap().to_owned())
            .collect();
        let expected_urls: BTreeSet<String> = seed_urls.into_iter().collect();
        assert_eq!(records.len(), 4);
        assert_eq!(record_urls, expected_urls);
    }

    /// At `run_state.durability = "off"`:
    /// - A clean stop (`run.pause`) clears the `unclean` mark so the Run
    ///   resumes cleanly on restart.
    /// - A power cut (`kill()` + `clear_cache()`) leaves the synced `unclean`
    ///   mark, so `run.resume` discards the unclean file (`run_not_found`) and
    ///   a fresh `crawl.start` begins anew (`started_as == "new"`).
    /// - External acknowledgements already written to an external Sink before
    ///   the crash remain intact (we never promise external acknowledgements
    ///   disappear on restart).
    #[test]
    fn durability_off_discards_unclean_file_on_power_cut_and_keeps_external_sink_acks() {
        let env = TestEnv::for_lazyfs();
        let proving_ground = ProvingGround::start(&env, SEED + 3).unwrap();
        let external_sink = env.folder().join("external-sink.sqlite");
        let home = LazyFs::mount(&env, env.home()).unwrap();

        let off_settings = pg_settings(
            &proving_ground,
            &json!({ "run_state": { "durability": "off", "batch": { "per_attempt": true } } }),
        );
        let off_with_external_sink = pg_settings(
            &proving_ground,
            &json!({
                "run_state": { "durability": "off", "batch": { "per_attempt": true } },
                "sinks": {
                    "external_sqlite": {
                        "type": "sqlite",
                        "datasets": ["pages"],
                        "destination": format!("env:{SINK_DB_ENV}"),
                    },
                },
            }),
        );

        // Part A: clean stop at `off` resumes cleanly.
        let clean_seeds = [
            json!({ "url": proving_ground.url("scale.test", "/items/50"), "label": "page" }),
            json!({ "url": proving_ground.url("scale.test", "/items/51"), "label": "page" }),
        ];
        run_pages_and_pause(&env, "off-clean", &clean_seeds, &off_settings, 1);
        let clean_records = resume_and_finish_records(&env, None, "off-clean", &off_settings, None);
        assert_eq!(clean_records.len(), 2);

        // Part B: power cut at `off` discards the unclean run file while
        // external Sink rows already acknowledged before the crash stay present.
        {
            let mut engine = start_foxhound(&env, Some(&external_sink));
            let crash_seeds = [
                json!({ "url": proving_ground.url("scale.test", "/items/60"), "label": "page" }),
                json!({ "url": proving_ground.url("scale.test", "/items/61"), "label": "page" }),
            ];
            start_pages_crawl(
                &mut engine,
                "off-crashed",
                &crash_seeds,
                &off_with_external_sink,
            );
            let _inflight = handle_until_inflight(&mut engine, 1, |eng, params, seq| {
                push_page_record(eng, params, seq);
            });
            assert_eq!(wait_for_sink_rows(&external_sink, 1).len(), 1);
            engine.kill();
            home.clear_cache().unwrap();
        }
        drop(home);
        let _home = LazyFs::mount(&env, env.home()).unwrap();

        let mut engine = start_foxhound(&env, Some(&external_sink));
        let resumed = engine.ask_reply(
            "resume",
            "run.resume",
            &json!({ "run_id": "off-crashed", "settings": off_settings }),
        );
        assert_eq!(
            resumed["error"]["data"]["code"],
            json!("run_not_found"),
            "unclean run file at durability=off must be discarded on resume: {resumed}"
        );

        let restart_seeds =
            [json!({ "url": proving_ground.url("scale.test", "/items/62"), "label": "page" })];
        start_pages_crawl(&mut engine, "off-crashed", &restart_seeds, &off_settings);
        let finished = finish_handling_remaining(&mut engine, "off-crashed");
        assert_eq!(
            finished["result"]["lifecycle"],
            json!("finished"),
            "{finished}"
        );
        assert!(engine.finished());

        // External Sink acknowledgement from before the crash did not vanish.
        let external_after_restart = sqlite_sink_rows(&external_sink);
        assert_eq!(
            external_after_restart.len(),
            1,
            "{external_after_restart:?}"
        );
        assert!(
            external_after_restart[0].2.ends_with("/items/60"),
            "{external_after_restart:?}"
        );
    }
}
