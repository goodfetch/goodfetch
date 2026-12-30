//! A crawl paused or moved, then resumed, through the engine's public
//! interface over the in-memory network (spec #213's Seam 3; ADRs 0002,
//! 0003 and 0102): the resume takes the next run epoch and starts the
//! crawl's delivery again on the resuming Client, so the work items its
//! committed state left undone are delivered again, an attempt that state
//! shows in flight counting as `handler_lost`, and those it committed are
//! not, so each Record is committed once.

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::secrets::{SECRET_PROVIDER_NOT_SHARED, SECRETS_RESOLVE_EACH_USE};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{
    POLICY, Reply, answer_all, configure, crawl, crawl_connected, crawl_on, default_dependencies,
    delivered, page_of, paused_after_its_first_page, records, run_file, seeds, tiers, work_items,
};
use crate::policy::CrawlPolicy;

/// One handler at a time, so the work items go one after another.
const ONE_AT_A_TIME: CrawlPolicy = CrawlPolicy {
    handler_concurrency: 1,
    ..POLICY
};

/// The Run's settings at the Durability level `level` (ADR 0142): a stop
/// writes everything at each one, so its resume fetches no page that had
/// ended.
fn at(level: &str) -> Value {
    json!({ "run_state": { "durability": level } })
}

/// Both machines' folders lie in memory (`TestEnv::in_memory`): on a busy
/// disk their two run files, the Checkpoint and its copy took it past half
/// the Quick kill (fix-queue 123).
///
/// Covers: `story:3-34`, `operation:run.resume`, `setting:run_state.durability`
#[rstest]
fn a_crawl_resumed_elsewhere_from_its_checkpoint_redoes_only_the_work_since_and_commits_each_record_once(
    #[values("batch", "full", "fast", "periodic", "off")] level: &str,
) {
    let (first, second) = (TestEnv::in_memory(), TestEnv::in_memory());
    let taken = first.folder().join("moved.sqlite");
    let location = taken.display().to_string();
    let checkpoint = location.clone();
    crawl(
        || {
            configure(&first, ONE_AT_A_TIME);
            default_dependencies(&first, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if page_of(params).ends_with("/1") {
                    answer_all(params)
                } else {
                    Reply::Silent
                }
            };
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "moved", "seeds": seeds(3), "settings": at(level), "labels": { "page": {} } }),
                    &mut handler,
                )
                .await;
            // Checkpoint until page 1 is committed and page 2 is in flight,
            // each call answering the handler requests that came meanwhile.
            loop {
                client
                    .call(
                        "run.checkpoint",
                        json!({ "run_id": "moved", "location": location }),
                        &mut handler,
                    )
                    .await;
                let file = rusqlite::Connection::open(&taken).unwrap();
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states == ["succeeded", "leased", "pending"] {
                    break;
                }
            }
        },
    );

    let (resumed, finished, handled) = crawl(
        || {
            configure(&second, ONE_AT_A_TIME);
            default_dependencies(&second, RunStateOptions::default())
        },
        async |client| {
            let resumed = client
                .call(
                    "run.resume",
                    json!({ "run_id": "moved", "checkpoint": checkpoint }),
                    &mut answer_all,
                )
                .await;
            let finished = client
                .call("run.finish", json!({ "run_id": "moved" }), &mut answer_all)
                .await;
            (resumed, finished, delivered(client))
        },
    );

    let file = run_file(&second, "moved");
    let pages: Vec<Value> = records(&file)
        .into_iter()
        .map(|(_, _, _, data)| data)
        .collect();
    assert_eq!(
        (
            resumed["result"]["started_as"].clone(),
            handled,
            finished["result"]["lifecycle"].clone(),
            finished["result"]["completeness"].clone(),
            pages,
            work_items(&file),
        ),
        (
            json!("resumed"),
            vec![
                ("https://shop.test/page/2".to_owned(), 2),
                ("https://shop.test/page/3".to_owned(), 1),
            ],
            json!("finished"),
            json!("complete"),
            vec![
                json!({ "page": "https://shop.test/page/1" }),
                json!({ "page": "https://shop.test/page/2" }),
                json!({ "page": "https://shop.test/page/3" }),
            ],
            vec![
                ("1".to_owned(), "succeeded".to_owned(), 1, None),
                ("2".to_owned(), "succeeded".to_owned(), 2, None),
                ("3".to_owned(), "succeeded".to_owned(), 1, None),
            ],
        )
    );
}

/// The crawl a pause stopped resumes by its Run ID on the same machine and
/// finishes, each Record committed once across the pause.
/// Covers: `story:3-35`, `operation:run.pause`, `operation:run.resume`, `setting:run_state.durability`
#[rstest]
fn a_paused_crawl_resumes_by_its_run_id_and_finishes_with_each_record_once(
    #[values("batch", "full", "fast", "periodic", "off")] level: &str,
) {
    let env = TestEnv::new();
    let (paused, finished, handled) = crawl(
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let paused = paused_after_its_first_page(
                client,
                &env,
                json!({ "run_id": "paused", "seeds": seeds(2), "settings": at(level), "labels": { "page": {} } }),
            )
            .await;
            client.handled.clear();
            client
                .call("run.resume", json!({ "run_id": "paused" }), &mut answer_all)
                .await;
            let finished = client
                .call("run.finish", json!({ "run_id": "paused" }), &mut answer_all)
                .await;
            (paused, finished, delivered(client))
        },
    );

    let pages: Vec<Value> = records(&run_file(&env, "paused"))
        .into_iter()
        .map(|(_, _, _, data)| data)
        .collect();
    assert_eq!(
        (
            paused["result"]["stop_reason"].clone(),
            handled,
            finished["result"]["lifecycle"].clone(),
            pages,
        ),
        (
            json!({ "kind": "pause" }),
            vec![("https://shop.test/page/2".to_owned(), 1)],
            json!("finished"),
            vec![
                json!({ "page": "https://shop.test/page/1" }),
                json!({ "page": "https://shop.test/page/2" }),
            ],
        )
    );
}

/// A crawl its `timeout.run` stopped writes a Checkpoint at that stop, and
/// its resume, on a fresh clock with no timeout, opens its admission from
/// the per-domain journal and delivers only the work item left pending.
/// Covers: `story:3-30`, `story:3-35`, `operation:run.resume`
#[test]
fn a_crawl_its_timeout_stopped_checkpoints_then_resumes_only_its_pending_work() {
    let env = TestEnv::new();
    let seeds: Value = ["https://a.test/1", "https://b.test/1", "https://c.test/1"]
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    let (stopped, handled, finished) = crawl_connected(
        &json!({ "timeout": { "run": 15_000 } }),
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "labels": { "page": {} },
                        "run_id": "timed",
                        "seeds": seeds,
                        "settings": { "admission": { "max_requests_per_minute": 6 } },
                    }),
                    &mut answer_all,
                )
                .await;
            let stopped = client
                .call("run.finish", json!({ "run_id": "timed" }), &mut answer_all)
                .await;
            client.handled.clear();
            client
                .call("run.resume", json!({ "run_id": "timed" }), &mut answer_all)
                .await;
            let finished = client
                .call("run.finish", json!({ "run_id": "timed" }), &mut answer_all)
                .await;
            (stopped, delivered(client), finished)
        },
    );

    assert_eq!(
        (
            stopped["result"]["stop_reason"].clone(),
            stopped["result"]["checkpoint"]["run_epoch"].clone(),
            handled,
            finished["result"]["lifecycle"].clone(),
            work_items(&run_file(&env, "timed")),
        ),
        (
            json!({ "kind": "timeout" }),
            json!(1),
            vec![("https://c.test/1".to_owned(), 1)],
            json!("finished"),
            vec![
                ("1".to_owned(), "succeeded".to_owned(), 1, None),
                ("2".to_owned(), "succeeded".to_owned(), 1, None),
                ("3".to_owned(), "succeeded".to_owned(), 1, None),
            ],
        )
    );
}

fn group_engine() -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_engine::group::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution(
            tiers(),
            goodfetch_sink::Sinks::new(),
        ));
    Engine::new(identity, &composition).unwrap()
}

/// In a Daemon group, `crawl.start` with a local `checkpoint` and a
/// local-only rotating credential (`secrets.resolve_each_use`) fails with
/// `secret_provider_not_shared` before trying to open the Checkpoint file.
///
/// Covers: `operation:crawl.start`, `error:secret_provider_not_shared`, `setting:secrets.resolve_each_use`
#[rstest]
#[case::keychain("keychain:oauth/refresh", "keychain")]
#[case::secretfile("secretfile:oauth-refresh", "secretfile")]
fn crawl_start_with_local_checkpoint_refuses_local_only_rotating_secret_provider_in_daemon_group(
    #[case] raw: &str,
    #[case] expected_provider: &str,
) {
    let env = TestEnv::new();
    let missing_checkpoint = env.folder().join("missing.sqlite").display().to_string();
    let engine = group_engine();

    let (refused, _) = crawl_on(
        &engine,
        || default_dependencies(&env, RunStateOptions::default()),
        async |client| {
            let formed = client
                .call(
                    "group.init",
                    json!({ "name": "lead", "peer_address": "127.0.0.1:0" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(formed.get("result").is_some(), "group.init: {formed}");
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": format!("refused-crawl-ckpt-{expected_provider}"),
                        "checkpoint": missing_checkpoint,
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": {
                            "secrets": { "resolve_each_use": [raw] }
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(
        refused["error"]["data"]["code"],
        json!(SECRET_PROVIDER_NOT_SHARED.name),
        "crawl.start with local checkpoint and {raw} must be refused with secret_provider_not_shared: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["provider"],
        json!(expected_provider)
    );
    assert_eq!(
        refused["error"]["data"]["placeholder"],
        json!(SECRETS_RESOLVE_EACH_USE.name)
    );
    assert_eq!(refused["error"]["data"]["reference"], json!(raw));
}

/// In a Daemon group, `run.resume` of an existing paused crawl with a
/// local-only rotating credential (`secrets.resolve_each_use`) fails with
/// `secret_provider_not_shared` before reopening the Run.
///
/// Covers: `operation:run.resume`, `error:secret_provider_not_shared`, `setting:secrets.resolve_each_use`
#[rstest]
#[case::keychain("keychain:oauth/refresh", "keychain")]
#[case::secretfile("secretfile:oauth-refresh", "secretfile")]
fn run_resume_of_paused_crawl_refuses_local_only_rotating_secret_provider_in_daemon_group(
    #[case] raw: &str,
    #[case] expected_provider: &str,
) {
    let env = TestEnv::new();
    let run_id = format!("paused-group-rot-{expected_provider}");
    let engine = group_engine();

    let (refused, _) = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let formed = client
                .call(
                    "group.init",
                    json!({ "name": "lead", "peer_address": "127.0.0.1:0" }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(formed.get("result").is_some(), "group.init: {formed}");
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(1),
                        "labels": { "page": {} },
                        "settings": { "crawl": { "keep_alive": true } }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(started["result"]["started_as"], "new", "{started}");
            let paused = client
                .call("run.pause", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await;
            assert_eq!(paused["result"]["stop_reason"]["kind"], "pause", "{paused}");

            client
                .call(
                    "run.resume",
                    json!({
                        "run_id": run_id,
                        "settings": {
                            "secrets": { "resolve_each_use": [raw] }
                        }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    );

    assert_eq!(
        refused["error"]["data"]["code"],
        json!(SECRET_PROVIDER_NOT_SHARED.name),
        "run.resume of paused crawl with {raw} must be refused with secret_provider_not_shared: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["provider"],
        json!(expected_provider)
    );
    assert_eq!(
        refused["error"]["data"]["placeholder"],
        json!(SECRETS_RESOLVE_EACH_USE.name)
    );
    assert_eq!(refused["error"]["data"]["reference"], json!(raw));
    let epoch: i64 = run_file(&env, &run_id)
        .query_row("SELECT epoch FROM run", [], |row| row.get(0))
        .unwrap();
    assert_eq!(epoch, 1, "refused resume must not advance the Run's epoch");
}

fn engine_with_sinks() -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(goodfetch_sink::contribution())
        .with(crate::start::contribution(
            tiers(),
            goodfetch_sink::Sinks::new(),
        ));
    Engine::new(identity, &composition).unwrap()
}

fn sink_dataset_counts(path: &std::path::Path) -> Vec<(String, i64)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT _goodfetch_dataset, count(*) FROM records GROUP BY _goodfetch_dataset ORDER BY _goodfetch_dataset")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

/// Two competing `crawl.start` calls racing to resume the same interrupted Run
/// with distinct redeclared Datasets, Labels, and Hooks cannot overwrite or
/// drop each other's staged declarations: exactly one wins with `resumed`, the
/// loser fails with `run_in_use`, and the resumed Run records and runs only
/// the winner's declarations and Hooks (#5192).
#[test]
fn competing_concurrent_crawl_start_resumes_isolate_redeclared_datasets_labels_and_hooks() {
    let env = TestEnv::new();
    let run_id = "raced-resume";

    // Start and pause after page 1 so pages 2 and 3 remain pending.
    crawl(
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if page_of(params).ends_with("/1") {
                    Reply::Calls(
                        vec![(
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "base",
                                "records": [{ "page": page_of(params) }],
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(3),
                        "datasets": [{ "name": "base" }],
                        "labels": { "page": {} },
                        "settings": { "run_state": { "durability": "full" } },
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            loop {
                let file = run_file(&env, run_id);
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states == ["succeeded", "leased", "pending"] {
                    break;
                }
                let _ = client
                    .call("run.progress", json!({ "run_id": run_id }), &mut handler)
                    .await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": run_id }), &mut handler)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );

    let alpha_params = json!({
        "run_id": run_id,
        "seeds": seeds(3),
        "datasets": [{ "name": "base" }, { "name": "alpha_ds" }],
        "labels": { "page": {}, "alpha_label": {} },
        "hooks": [{ "name": "alpha_hook", "stage": "before_record_commit" }],
    });
    let beta_params = json!({
        "run_id": run_id,
        "seeds": seeds(3),
        "datasets": [{ "name": "base" }, { "name": "beta_ds" }],
        "labels": { "page": {}, "beta_label": {} },
        "hooks": [{ "name": "beta_hook", "stage": "before_record_commit" }],
    });

    let (first, second, report, hooked) = crawl(
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if params.get("hook").is_some() {
                    Reply::Records(Vec::new())
                } else {
                    Reply::Calls(
                        vec![(
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "base",
                                "records": [{ "page": page_of(params) }],
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                }
            };
            let (first, second) = client
                .call_pair(
                    ("crawl.start", alpha_params),
                    ("crawl.start", beta_params),
                    &mut handler,
                )
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let hooked: Vec<String> = client
                .hooked
                .iter()
                .filter_map(|p| p["hook"].as_str().map(str::to_owned))
                .collect();
            (first, second, report, hooked)
        },
    );

    let (winner, loser) = match (
        first["result"]["started_as"].as_str(),
        second["result"]["started_as"].as_str(),
    ) {
        (Some("resumed"), None) => {
            assert_eq!(
                second["error"]["data"]["code"],
                json!("run_in_use"),
                "{second}"
            );
            ("alpha", "beta")
        }
        (None, Some("resumed")) => {
            assert_eq!(
                first["error"]["data"]["code"],
                json!("run_in_use"),
                "{first}"
            );
            ("beta", "alpha")
        }
        other => panic!(
            "expected exactly one resumed and one run_in_use: {other:?}\nfirst={first}\nsecond={second}"
        ),
    };
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");

    let file = run_file(&env, run_id);
    let datasets: Vec<String> = goodfetch_dataset::Declarations::read(&file)
        .unwrap()
        .declarations()
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(
        datasets.contains(&format!("{winner}_ds")),
        "winner dataset missing: {datasets:?}"
    );
    assert!(
        !datasets.contains(&format!("{loser}_ds")),
        "loser dataset leaked: {datasets:?}"
    );

    let labels = crate::labels::read(&file).unwrap();
    assert!(
        labels.contains_key(&format!("{winner}_label")),
        "winner label missing: {labels:?}"
    );
    assert!(
        !labels.contains_key(&format!("{loser}_label")),
        "loser label leaked: {labels:?}"
    );

    let winner_hook = format!("{winner}_hook");
    let loser_hook = format!("{loser}_hook");
    assert!(
        !hooked.is_empty() && hooked.iter().all(|h| h == &winner_hook),
        "expected only winner hook {winner_hook}, got {hooked:?}"
    );
    assert!(!hooked.contains(&loser_hook));
}

/// Resuming a Crawl that adds Dataset `b` (previously only `a`) activates and
/// delivers to inherited single-Dataset, inherited multi-Dataset (`[a, b]`),
/// inherited keyed-upsert (`[a, b]` with `mode = "upsert"`, proving
/// post-`bound.record` Dataset key resolution for `b` under `SinkSettings`'s
/// `length(min = 1)` contract), and Run-declared Sinks targeting `b`, while
/// keeping an inherited Sink targeting genuinely undeclared Dataset `c`
/// `inactive` (#5192).
#[test]
fn resuming_crawl_adding_dataset_activates_effective_sinks_and_keeps_undeclared_inactive() {
    let env = TestEnv::new();
    let run_id = "resumed-sinks";
    let engine = engine_with_sinks();

    let inherited_new_db = env.folder().join("inherited-new.sqlite");
    let inherited_multi_db = env.folder().join("inherited-multi.sqlite");
    let inherited_upsert_keyed_db = env.folder().join("inherited-upsert-keyed.sqlite");
    let inherited_undeclared_db = env.folder().join("inherited-undeclared.sqlite");
    let run_new_db = env.folder().join("run-new.sqlite");

    // Initial start declares only Dataset `a`, then pauses after page 1.
    let _ = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if page_of(params).ends_with("/1") {
                    Reply::Calls(
                        vec![(
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "a",
                                "records": [{ "id": page_of(params), "kind": "a" }],
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(3),
                        "datasets": [{ "name": "a", "key": ["id"] }],
                        "labels": { "page": {} },
                        "settings": { "run_state": { "durability": "full" } },
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            loop {
                let file = run_file(&env, run_id);
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states == ["succeeded", "leased", "pending"] {
                    break;
                }
                let _ = client
                    .call("run.progress", json!({ "run_id": run_id }), &mut handler)
                    .await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": run_id }), &mut handler)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );

    // Resume on a Connection carrying inherited Sinks (user configuration layer)
    // while redeclaring Datasets `[a, b]` and adding a Run-declared Sink `run_new`.
    let ((resumed, report), _) = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            let config_path = env.home().join("1").join("configuration.toml");
            let mut content = std::fs::read_to_string(&config_path).unwrap();
            content.push_str(
                r#"
[settings.sinks.inherited_new]
type = "sqlite"
datasets = ["b"]
destination = "env:TEST_SINK_INHERITED_NEW"

[settings.sinks.inherited_multi]
type = "sqlite"
datasets = ["a", "b"]
destination = "env:TEST_SINK_INHERITED_MULTI"

[settings.sinks.inherited_upsert_keyed]
type = "sqlite"
datasets = ["a", "b"]
mode = "upsert"
destination = "env:TEST_SINK_INHERITED_UPSERT_KEYED"

[settings.sinks.inherited_undeclared]
type = "sqlite"
datasets = ["c"]
destination = "env:TEST_SINK_INHERITED_UNDECLARED"
"#,
            );
            std::fs::write(&config_path, content).unwrap();
            let mut deps = default_dependencies(&env, RunStateOptions::default());
            deps.environment.insert(
                "TEST_SINK_INHERITED_NEW".into(),
                inherited_new_db.clone().into_os_string(),
            );
            deps.environment.insert(
                "TEST_SINK_INHERITED_MULTI".into(),
                inherited_multi_db.clone().into_os_string(),
            );
            deps.environment.insert(
                "TEST_SINK_INHERITED_UPSERT_KEYED".into(),
                inherited_upsert_keyed_db.clone().into_os_string(),
            );
            deps.environment.insert(
                "TEST_SINK_INHERITED_UNDECLARED".into(),
                inherited_undeclared_db.clone().into_os_string(),
            );
            deps.environment.insert(
                "TEST_SINK_RUN_NEW".into(),
                run_new_db.clone().into_os_string(),
            );
            deps
        },
        async |client| {
            let mut handler = |params: &Value| {
                let url = page_of(params);
                Reply::Calls(
                    vec![
                        (
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "a",
                                "records": [{ "id": url, "kind": "a" }],
                            }),
                        ),
                        (
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "b",
                                "records": [{ "id": url, "kind": "b" }],
                            }),
                        ),
                    ],
                    Box::new(Reply::Records(Vec::new())),
                )
            };
            let resumed = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(3),
                        "datasets": [
                            { "name": "a", "key": ["id"] },
                            { "name": "b", "key": ["id"] },
                        ],
                        "labels": { "page": {} },
                    }),
                    &mut handler,
                )
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            (resumed, report)
        },
    );

    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");

    let sinks = report["result"]["sinks"].as_array().unwrap();
    let status_of = |name: &str| {
        sinks
            .iter()
            .find(|s| s["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing sink {name} in {sinks:#?}"))
    };
    assert_eq!(
        status_of("inherited_new")["status"],
        json!("complete"),
        "{sinks:#?}"
    );
    assert_eq!(
        status_of("inherited_multi")["status"],
        json!("complete"),
        "{sinks:#?}"
    );
    assert_eq!(
        status_of("inherited_upsert_keyed")["status"],
        json!("complete"),
        "{sinks:#?}"
    );
    assert_eq!(
        status_of("inherited_undeclared")["status"],
        json!("inactive"),
        "{sinks:#?}"
    );
    assert_eq!(
        status_of("inherited_undeclared")["undeclared_datasets"],
        json!(["c"]),
        "{sinks:#?}"
    );

    assert_eq!(
        sink_dataset_counts(&inherited_new_db),
        vec![("b".to_owned(), 2)]
    );
    assert_eq!(
        sink_dataset_counts(&inherited_multi_db),
        vec![("a".to_owned(), 3), ("b".to_owned(), 2)]
    );
    assert_eq!(
        sink_dataset_counts(&inherited_upsert_keyed_db),
        vec![("a".to_owned(), 3), ("b".to_owned(), 2)]
    );

    // Part 2: Run-declared Sink (`settings.sinks` at Run layer) targeting a
    // newly added Dataset `b` on resume stays active and delivers.
    let run_sink_id = "resumed-run-sink";
    let _ = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if page_of(params).ends_with("/1") {
                    Reply::Calls(
                        vec![(
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "a",
                                "records": [{ "id": page_of(params), "kind": "a" }],
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_sink_id,
                        "seeds": seeds(3),
                        "datasets": [{ "name": "a", "key": ["id"] }],
                        "labels": { "page": {} },
                        "settings": { "run_state": { "durability": "full" } },
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            loop {
                let file = run_file(&env, run_sink_id);
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states == ["succeeded", "leased", "pending"] {
                    break;
                }
                let _ = client
                    .call(
                        "run.progress",
                        json!({ "run_id": run_sink_id }),
                        &mut handler,
                    )
                    .await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": run_sink_id }), &mut handler)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );
    let ((run_resumed, run_report), _) = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            let mut deps = default_dependencies(&env, RunStateOptions::default());
            deps.environment.insert(
                "TEST_SINK_RUN_NEW".into(),
                run_new_db.clone().into_os_string(),
            );
            deps
        },
        async |client| {
            let mut handler = |params: &Value| {
                let url = page_of(params);
                Reply::Calls(
                    vec![(
                        "crawl_request.push",
                        json!({
                            "run_id": params["run_id"],
                            "crawl_request_id": params["crawl_request"]["id"],
                            "lease_epoch": params["lease_epoch"],
                            "dataset": "b",
                            "records": [{ "id": url, "kind": "b" }],
                        }),
                    )],
                    Box::new(Reply::Records(Vec::new())),
                )
            };
            let resumed = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_sink_id,
                        "seeds": seeds(3),
                        "datasets": [
                            { "name": "a", "key": ["id"] },
                            { "name": "b", "key": ["id"] },
                        ],
                        "labels": { "page": {} },
                        "settings": {
                            "sinks": {
                                "run_new": {
                                    "type": "sqlite",
                                    "datasets": ["b"],
                                    "destination": "env:TEST_SINK_RUN_NEW",
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": run_sink_id }), &mut handler)
                .await;
            (resumed, report)
        },
    );
    assert_eq!(
        run_resumed["result"]["started_as"],
        json!("resumed"),
        "{run_resumed}"
    );
    assert_eq!(
        run_report["result"]["lifecycle"],
        json!("finished"),
        "{run_report}"
    );
    let run_sinks = run_report["result"]["sinks"].as_array().unwrap();
    assert_eq!(
        run_sinks
            .iter()
            .find(|s| s["name"] == json!("run_new"))
            .unwrap()["status"],
        json!("complete"),
        "{run_sinks:#?}"
    );
    assert_eq!(sink_dataset_counts(&run_new_db), vec![("b".to_owned(), 2)]);
}

/// On resume, a Sink probe refusal (`sink_guarantee_unmet`, ADR 0026) ends the
/// Run `failed` without mutating prior persisted Dataset, Label, or Hook
/// declarations (#5192).
#[test]
fn resumed_crawl_sink_probe_refusal_ends_failed_without_mutating_persisted_declarations() {
    let env = TestEnv::new();
    let run_id = "refused-sink-resume";
    let engine = engine_with_sinks();

    let _ = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            default_dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if params.get("hook").is_some() {
                    Reply::Records(Vec::new())
                } else if page_of(params).ends_with("/1") {
                    Reply::Calls(
                        vec![(
                            "crawl_request.push",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "a",
                                "records": [{ "page": page_of(params) }],
                            }),
                        )],
                        Box::new(Reply::Records(Vec::new())),
                    )
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(3),
                        "datasets": [{ "name": "a" }],
                        "labels": { "page": {} },
                        "hooks": [{ "name": "initial_hook", "stage": "before_record_commit" }],
                        "settings": { "run_state": { "durability": "full" } },
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            loop {
                let file = run_file(&env, run_id);
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states == ["succeeded", "leased", "pending"] {
                    break;
                }
                let _ = client
                    .call("run.progress", json!({ "run_id": run_id }), &mut handler)
                    .await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": run_id }), &mut handler)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );

    let missing_sink = env.folder().join("does-not-exist").join("sink.sqlite");
    let ((finished, report), _) = crawl_on(
        &engine,
        || {
            configure(&env, ONE_AT_A_TIME);
            let mut deps = default_dependencies(&env, RunStateOptions::default());
            deps.environment.insert(
                "TEST_SINK_BROKEN".into(),
                missing_sink.clone().into_os_string(),
            );
            deps
        },
        async |client| {
            let mut handler = |_: &Value| Reply::Records(Vec::new());
            let resumed = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(3),
                        "datasets": [{ "name": "a" }, { "name": "b" }],
                        "labels": { "page": {}, "after_label": {} },
                        "hooks": [{ "name": "after_hook", "stage": "before_record_commit" }],
                        "settings": {
                            "crawl": { "min_sink_guarantee": "fenced" },
                            "sinks": {
                                "broken": {
                                    "type": "sqlite",
                                    "datasets": ["b"],
                                    "destination": "env:TEST_SINK_BROKEN",
                                }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(
                resumed["result"]["started_as"],
                json!("resumed"),
                "{resumed}"
            );
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            let report = client
                .call("run.report", json!({ "run_id": run_id }), &mut handler)
                .await;
            (finished, report)
        },
    );

    assert_eq!(
        finished["error"]["data"]["code"],
        json!("sink_guarantee_unmet"),
        "{finished:#?}"
    );
    assert_eq!(
        report["result"]["lifecycle"],
        json!("failed"),
        "{report:#?}"
    );
    let file = run_file(&env, run_id);
    let datasets: Vec<String> = goodfetch_dataset::Declarations::read(&file)
        .unwrap()
        .declarations()
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(
        datasets,
        vec!["a".to_owned()],
        "Sink probe refusal must not mutate persisted Dataset declarations"
    );
    let labels: Vec<String> = crate::labels::read(&file)
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        labels,
        vec!["page".to_owned()],
        "Sink probe refusal must not mutate persisted Label declarations"
    );
    let hooks: Vec<String> = file
        .prepare("SELECT declaration FROM declared_hooks ORDER BY position")
        .unwrap()
        .query_map([], |row| {
            let raw: String = row.get(0)?;
            let decl: goodfetch_protocol::foxhound::hook::CrawlHookDeclaration =
                serde_json::from_str(&raw).unwrap();
            Ok(decl.name)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        hooks,
        vec!["initial_hook".to_owned()],
        "Sink probe refusal must not mutate persisted Hook declarations"
    );
}
