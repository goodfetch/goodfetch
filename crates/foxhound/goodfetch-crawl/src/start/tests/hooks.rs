//! A crawl's Hooks in code at the Record stage (ADR 0104): each Record an
//! attempt is about to commit goes to each `before_record_commit` Hook its
//! Label and Dataset reach, one `crawl_hook.handle` call at a time, under
//! `timeout.hook`; a Hook that raises or overruns fails the attempt, which
//! then commits nothing it staged and is retried as its failure says.

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{Client, Reply, crawl, dependencies, page_of, records, run_file, seeds, work_items};

/// Whether `params` are a Hook call's, not a handler request's.
fn is_hook(params: &Value) -> bool {
    params.get("hook").is_some()
}

/// Each failed attempt's number, Error code and details, null for none,
/// in order.
fn attempt_errors(connection: &Connection) -> Vec<(i64, String, Value)> {
    connection
        .prepare("SELECT attempt, code, details FROM attempt_errors ORDER BY work_item, attempt")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<String>>(2)?
                    .map_or(Value::Null, |details| {
                        serde_json::from_str(&details).unwrap()
                    }),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Starts the crawl `run_id` of one seed of the Label `page`, set as
/// `label`, under `settings`, with `hooks`, and finishes it, answering
/// every handler request and Hook call with `handler`.
async fn crawled(
    client: &mut Client,
    run_id: &str,
    (label, settings, hooks): (Value, Value, Value),
    mut handler: impl FnMut(&Value) -> Reply,
) {
    let start = json!({
        "run_id": run_id,
        "seeds": seeds(1),
        "labels": { "page": label },
        "datasets": [{ "name": "pages" }, { "name": "reviews" }],
        "settings": settings,
        "hooks": hooks,
    });
    let started = client.call("crawl.start", start, &mut handler).await;
    assert!(started.get("result").is_some(), "{started}");
    client
        .call("run.finish", json!({ "run_id": run_id }), &mut handler)
        .await;
}

/// The one Record-stage Hook `stamp`.
fn stamp() -> Value {
    json!([{ "name": "stamp", "stage": "before_record_commit" }])
}

/// Each Record the attempt is about to commit, those it pushed and then
/// those its handler answered, goes to each Record-stage Hook its Dataset
/// reaches, in the order declared, with the attempt it belongs to; one
/// scoped to another Dataset gets none.
///
/// Covers: `story:3-168`
#[test]
fn each_record_about_to_commit_goes_through_its_hooks_in_order() {
    let env = TestEnv::new();

    let hooked = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let hooks = json!([
                { "name": "stamp", "stage": "before_record_commit" },
                { "name": "reviews_only", "stage": "before_record_commit", "datasets": ["reviews"] },
                { "name": "sign", "stage": "before_record_commit", "labels": ["page"] },
            ]);
            crawled(client, "ordered", (json!({}), json!({}), hooks), |params| {
                if is_hook(params) {
                    return Reply::Records(Vec::new());
                }
                let push = json!({
                    "run_id": params["run_id"],
                    "crawl_request_id": params["crawl_request"]["id"],
                    "lease_epoch": params["lease_epoch"],
                    "dataset": "pages",
                    "records": [{ "n": 1 }],
                });
                Reply::Calls(
                    vec![("crawl_request.push", push)],
                    Box::new(Reply::Records(vec![json!({ "n": 2 })])),
                )
            })
            .await;
            client.hooked.clone()
        },
    );

    let calls: Vec<_> = hooked
        .iter()
        .map(|params| {
            (
                params["hook"].as_str().unwrap().to_owned(),
                params["stage"].clone(),
                params["record"].clone(),
                (params["attempt"].clone(), page_of(params)),
            )
        })
        .collect();
    let call = |hook: &str, n| {
        (
            hook.to_owned(),
            json!("before_record_commit"),
            json!({ "dataset": "pages", "data": { "n": n } }),
            (json!(1), "https://shop.test/page/1".to_owned()),
        )
    };
    let committed: Vec<_> = records(&run_file(&env, "ordered"))
        .into_iter()
        .map(|(_, _, _, data)| data)
        .collect();
    assert_eq!(
        (calls, committed),
        (
            vec![
                call("stamp", 1),
                call("sign", 1),
                call("stamp", 2),
                call("sign", 2)
            ],
            vec![json!({ "n": 1 }), json!({ "n": 2 })],
        )
    );
}

/// A Hook's call waits under its Label's own `timeout.hook`, lower than
/// the Run's: past it the call is cancelled and the attempt fails with
/// `deadline_exceeded`, naming the setting, the Label's value and the
/// stage it waited for, and is retried, its next attempt committing once.
///
/// Covers: `story:3-169`, `setting:timeout.hook`, `error:deadline_exceeded`
#[test]
fn a_hook_past_its_labels_timeout_fails_the_attempt_which_is_retried() {
    let env = TestEnv::new();

    let cancels = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let label = json!({ "settings": { "timeout": { "hook": 100 } } });
            let settings = json!({ "timeout": { "hook": 5_000 } });
            crawled(client, "slow", (label, settings, stamp()), |params| match (
                is_hook(params),
                params["attempt"].as_u64(),
            ) {
                (true, Some(1)) => Reply::Silent,
                _ => Reply::Records(vec![json!({ "attempt": params["attempt"] })]),
            })
            .await;
            client
                .arrivals
                .iter()
                .filter(|(message, _)| message["method"] == "$/cancel")
                .count()
        },
    );

    let file = run_file(&env, "slow");
    let (_, code, details) = attempt_errors(&file).remove(0);
    assert_eq!(
        (
            cancels,
            code,
            details["limit"].clone(),
            details["waited_for"].clone(),
            records(&file).len(),
            work_items(&file),
        ),
        (
            1,
            "deadline_exceeded".to_owned(),
            json!({ "key": "timeout.hook", "value": 100, "layer": "run", "origin": "settings" }),
            json!("answer of a `before_record_commit` Hook"),
            1,
            vec![("1".to_owned(), "succeeded".to_owned(), 2, None)],
        )
    );
}

/// A Hook that raises fails the attempt with `hook_failed`, naming the
/// stage, the Hook and the Label with the program's exception. Its own
/// exception, a bug, is retried only where `crawl.retry.handler_failed`
/// says, a Label's own value before the Run's.
///
/// Covers: `story:3-170`, `error:hook_failed`, `setting:crawl.retry.handler_failed`
#[rstest]
#[case::not_retried_by_default(json!({}), ("failed", 1, Some("hook_failed")))]
#[case::retried_where_its_label_says(
    json!({ "settings": { "crawl": { "retry": { "handler_failed": true } } } }),
    ("succeeded", 2, None)
)]
fn a_hooks_own_exception_is_retried_only_where_its_label_says(
    #[case] label: Value,
    #[case] (status, attempts, code): (&str, i64, Option<&str>),
) {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            crawled(client, "raises", (label, json!({}), stamp()), |params| {
                match (is_hook(params), params["attempt"].as_u64()) {
                    (true, Some(1)) => Reply::FailsWith(
                        "hook_failed",
                        true,
                        json!({ "exception_type": "TypeError", "exception_message": "no price", "exception_stack": "at stamp" }),
                    ),
                    _ => Reply::Records(vec![json!({ "attempt": params["attempt"] })]),
                }
            })
            .await;
        },
    );

    let file = run_file(&env, "raises");
    assert_eq!(
        (
            attempt_errors(&file),
            records(&file).len(),
            work_items(&file)
        ),
        (
            vec![(
                1,
                "hook_failed".to_owned(),
                json!({
                    "stage": "before_record_commit",
                    "hook": "stamp",
                    "label": "page",
                    "exception_type": "TypeError",
                    "exception_message": "no price",
                    "exception_stack": "at stamp",
                    "wrapped_code": null,
                }),
            )],
            usize::try_from(attempts - 1).unwrap(),
            vec![(
                "1".to_owned(),
                status.to_owned(),
                attempts,
                code.map(str::to_owned)
            )],
        )
    );
}

/// A Goodfetch Error code raised inside a Hook is retried as its own
/// retryable flag says, and draws on `crawl.retry.max` with the handler's
/// failures: a handler failure and then two Hook failures use the Run's two
/// retries up.
///
/// Covers: `story:3-170`, `setting:crawl.retry.max`
#[test]
fn a_hooks_wrapped_code_is_retried_by_its_flag_on_the_runs_retries() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            crawled(client, "wrapped", (json!({}), json!({}), stamp()), |params| {
                match (is_hook(params), params["attempt"].as_u64()) {
                    (false, Some(1)) => Reply::Fails("retry_requested", true),
                    (false, _) => Reply::Records(vec![json!({ "attempt": params["attempt"] })]),
                    (true, _) => Reply::FailsWith(
                        "hook_failed",
                        true,
                        json!({ "exception_type": "GoodfetchError", "exception_message": "busy", "wrapped_code": "retry_requested" }),
                    ),
                }
            })
            .await;
        },
    );

    let file = run_file(&env, "wrapped");
    let errors: Vec<_> = attempt_errors(&file)
        .into_iter()
        .map(|(attempt, code, details)| (attempt, code, details["wrapped_code"].clone()))
        .collect();
    assert_eq!(
        (errors, records(&file), work_items(&file)),
        (
            vec![
                (1, "retry_requested".to_owned(), Value::Null),
                (2, "hook_failed".to_owned(), json!("retry_requested")),
                (3, "hook_failed".to_owned(), json!("retry_requested")),
            ],
            Vec::new(),
            vec![(
                "1".to_owned(),
                "failed".to_owned(),
                3,
                Some("hook_failed".to_owned())
            )],
        )
    );
}

/// A Record-stage Hook that raises discards everything its attempt staged:
/// the Records it pushed and answered, its enqueue and its Key-value store
/// write commit nothing, and the retried attempt, which stages none of
/// them, commits only its own Record.
///
/// Covers: `story:3-171`
#[test]
fn a_failed_record_stage_commits_nothing_its_attempt_staged() {
    let env = TestEnv::new();

    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            crawled(client, "discard", (json!({}), json!({}), stamp()), |params| {
                let attempt = params["attempt"].clone();
                if is_hook(params) {
                    return if attempt == 1 {
                        Reply::Fails("retry_requested", true)
                    } else {
                        Reply::Records(Vec::new())
                    };
                }
                if attempt != 1 {
                    return Reply::Records(vec![json!({ "attempt": attempt })]);
                }
                let run_id = &params["run_id"];
                let id = &params["crawl_request"]["id"];
                let epoch = &params["lease_epoch"];
                let staged = vec![
                    (
                        "crawl_request.push",
                        json!({ "run_id": run_id, "crawl_request_id": id, "lease_epoch": epoch, "dataset": "pages", "records": [{ "pushed": 1 }] }),
                    ),
                    (
                        "crawl_request.enqueue",
                        json!({ "run_id": run_id, "crawl_request_id": id, "lease_epoch": epoch, "url": "https://shop.test/discarded", "label": "page" }),
                    ),
                    (
                        "key_value_store.set",
                        json!({ "run_id": run_id, "key": "discarded", "value": 1, "attempt": { "crawl_request_id": id, "lease_epoch": epoch } }),
                    ),
                ];
                Reply::Calls(staged, Box::new(Reply::Records(vec![json!({ "attempt": 1 })])))
            })
            .await;
        },
    );

    let file = run_file(&env, "discard");
    let kept: i64 = file
        .query_row("SELECT COUNT(*) FROM key_values", [], |row| row.get(0))
        .unwrap();
    let committed: Vec<_> = records(&file)
        .into_iter()
        .map(|(_, _, _, data)| data)
        .collect();
    let items: Vec<_> = work_items(&file)
        .into_iter()
        .map(|(_, status, attempts, _)| (status, attempts))
        .collect();
    assert_eq!(
        (committed, kept, items),
        (
            vec![json!({ "attempt": 2 })],
            0,
            vec![("succeeded".to_owned(), 2)],
        )
    );
}

/// Each request and page stage Hook and handler request the engine sent,
/// in order, as `(method, hook, stage, attempt)`: the hook and stage are
/// null on a handler request.
fn stages_sent(client: &Client) -> Vec<(String, Value, Value, Value)> {
    client
        .arrivals
        .iter()
        .map(|(message, _)| message)
        .filter(|message| {
            message["method"] == "crawl_hook.handle" || message["method"] == "crawl_request.handle"
        })
        .map(|message| {
            let params = &message["params"];
            (
                message["method"].as_str().unwrap().to_owned(),
                params["hook"].clone(),
                params["stage"].clone(),
                params["attempt"].clone(),
            )
        })
        .collect()
}

/// A Hook call of `hook` at `stage` on attempt `attempt`, as
/// [`stages_sent`] lists it.
fn hook_call(hook: &str, stage: &str, attempt: u32) -> (String, Value, Value, Value) {
    (
        "crawl_hook.handle".to_owned(),
        json!(hook),
        json!(stage),
        json!(attempt),
    )
}

/// The handler request of attempt `attempt`, as [`stages_sent`] lists it.
fn handler_call(attempt: u32) -> (String, Value, Value, Value) {
    (
        "crawl_request.handle".to_owned(),
        Value::Null,
        Value::Null,
        json!(attempt),
    )
}

/// On the `http` tier, a request goes through its before-request Hooks,
/// then its after-response Hooks once its document arrived, then its
/// page-ready Hooks just before its handler: each Hook its Label reaches
/// called once, in the order declared, before the next stage. A Hook
/// scoped to another Label, and a navigation Hook on a tier that does not
/// navigate, are sent nothing.
///
/// Covers: `story:3-168`
#[test]
fn a_requests_hooks_run_per_stage_in_the_order_declared_before_its_handler() {
    let env = TestEnv::new();

    let sent = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let start = json!({
                "run_id": "staged",
                "seeds": seeds(1),
                "labels": {
                    "page": {},
                    "detail": { "settings": { "fetch": { "tier": "auto" } } },
                },
                "hooks": [
                    { "name": "sign", "stage": "before_request" },
                    { "name": "detail_only", "stage": "before_request", "labels": ["detail"] },
                    { "name": "look", "stage": "after_response" },
                    { "name": "steer", "stage": "before_navigation" },
                    { "name": "ready", "stage": "page_ready", "labels": ["page"] },
                    { "name": "seal", "stage": "before_request", "labels": ["page"] },
                    { "name": "landed", "stage": "after_navigation" },
                ],
            });
            let mut handler = |_: &Value| Reply::Records(vec![json!({ "n": 1 })]);
            let started = client.call("crawl.start", start, &mut handler).await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call("run.finish", json!({ "run_id": "staged" }), &mut handler)
                .await;
            stages_sent(client)
        },
    );

    assert_eq!(
        (sent, records(&run_file(&env, "staged")).len()),
        (
            vec![
                hook_call("sign", "before_request", 1),
                hook_call("seal", "before_request", 1),
                hook_call("look", "after_response", 1),
                hook_call("ready", "page_ready", 1),
                handler_call(1),
            ],
            1,
        )
    );
}

/// Before request is also the stage before a retry: an attempt the
/// handler failed is fetched again after its before-request Hook ran once
/// more, with the new attempt's number.
///
/// Covers: `story:3-168`
#[test]
fn a_before_request_hook_runs_again_before_each_retry() {
    let env = TestEnv::new();

    let sent = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let hooks = json!([{ "name": "sign", "stage": "before_request" }]);
            crawled(
                client,
                "retried",
                (json!({}), json!({}), hooks),
                |params| match (is_hook(params), params["attempt"].as_u64()) {
                    (false, Some(1)) => Reply::Fails("retry_requested", true),
                    _ => Reply::Records(vec![json!({ "attempt": params["attempt"] })]),
                },
            )
            .await;
            stages_sent(client)
        },
    );

    assert_eq!(
        sent,
        vec![
            hook_call("sign", "before_request", 1),
            handler_call(1),
            hook_call("sign", "before_request", 2),
            handler_call(2),
        ]
    );
}

/// A Hook at a request or page stage that raises fails its attempt with
/// `hook_failed`, naming its stage and the Hook, and the handler is never
/// sent the request.
///
/// Covers: `story:3-170`, `error:hook_failed`
#[rstest]
#[case::before_request("before_request")]
#[case::after_response("after_response")]
#[case::page_ready("page_ready")]
fn a_request_stage_hook_that_raises_fails_its_attempt_before_the_handler(#[case] stage: &str) {
    let env = TestEnv::new();

    let sent = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let hooks = json!([{ "name": "check", "stage": stage }]);
            crawled(client, "raises", (json!({}), json!({}), hooks), |params| {
                if is_hook(params) {
                    Reply::FailsWith(
                        "hook_failed",
                        true,
                        json!({ "exception_type": "TypeError", "exception_message": "no token" }),
                    )
                } else {
                    Reply::Records(vec![json!({ "n": 1 })])
                }
            })
            .await;
            stages_sent(client)
        },
    );

    let file = run_file(&env, "raises");
    let errors: Vec<_> = attempt_errors(&file)
        .into_iter()
        .map(|(attempt, code, details)| {
            (
                attempt,
                code,
                details["stage"].clone(),
                details["hook"].clone(),
            )
        })
        .collect();
    assert_eq!(
        (sent, errors, records(&file).len()),
        (
            vec![hook_call("check", stage, 1)],
            vec![(1, "hook_failed".to_owned(), json!(stage), json!("check"))],
            0,
        )
    );
}

/// Answers a Hook's call with no change and a handler request with its
/// page's Record.
fn answer_hooked(params: &Value) -> Reply {
    if is_hook(params) {
        Reply::Records(Vec::new())
    } else {
        Reply::Records(vec![json!({ "page": page_of(params) })])
    }
}

/// The Error code and details of the refusal `answer`.
fn refusal(answer: &Value) -> (Value, Value) {
    let mut details = answer["error"]["data"].clone();
    let code = details["code"].take();
    if let Some(fields) = details.as_object_mut() {
        fields.retain(|field, _| field != "code" && field != "retryable");
    }
    (code, details)
}

/// `hook_undeclared`'s code and details for the Run `run_id` whose crawl
/// declared the Hook [`stamp`].
fn stamp_undeclared(run_id: &str) -> (Value, Value) {
    (
        json!("hook_undeclared"),
        json!({
            "run_id": run_id,
            "hooks": [{ "name": "stamp", "stage": "before_record_commit" }],
        }),
    )
}

/// The start under the ID `run_id` of the one-seed crawl of the Label
/// `page` with the Hook [`stamp`].
fn stamped_start(run_id: &str) -> Value {
    json!({
        "run_id": run_id,
        "seeds": seeds(1),
        "labels": { "page": {} },
        "hooks": stamp(),
    })
}

/// `run.retry_failed` alone never reopens an ended crawl whose start
/// declared Hooks in code, which would commit Records its Hooks never saw:
/// it is refused with `hook_undeclared`, naming the Hooks, and nothing is
/// re-admitted. Once a start under its ID declares them again, the retry
/// reopens it and its Record goes through them (ADR 0104's note of #2912).
///
/// Covers: `error:hook_undeclared`, `operation:run.retry_failed`
#[test]
fn a_retry_of_a_crawl_with_hooks_waits_for_a_start_to_declare_them() {
    let env = TestEnv::new();

    let (refused, before, after, retried, hooked) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            crawled(
                client,
                "retried",
                (json!({}), json!({}), stamp()),
                |params| {
                    if is_hook(params) {
                        Reply::Records(Vec::new())
                    } else {
                        Reply::Fails("handler_failed", false)
                    }
                },
            )
            .await;
            let retry = json!({ "run_id": "retried" });
            let before = work_items(&run_file(&env, "retried"));
            let refused = client
                .call("run.retry_failed", retry.clone(), &mut answer_hooked)
                .await;
            let after = work_items(&run_file(&env, "retried"));
            client
                .call("crawl.start", stamped_start("retried"), &mut answer_hooked)
                .await;
            let retried = client
                .call("run.retry_failed", retry.clone(), &mut answer_hooked)
                .await;
            client.call("run.finish", retry, &mut answer_hooked).await;
            let hooked: Vec<_> = client
                .hooked
                .iter()
                .map(|params| params["hook"].clone())
                .collect();
            (refused, before, after, retried, hooked)
        },
    );

    assert_eq!(
        (
            refusal(&refused),
            after,
            retried["result"].clone(),
            hooked,
            records(&run_file(&env, "retried")).len(),
        ),
        (
            stamp_undeclared("retried"),
            before,
            json!({ "readmitted": 1 }),
            vec![json!("stamp")],
            1,
        ),
        "{refused}\n{retried}"
    );
}

/// Two concurrent `run.retry_failed` calls after one `crawl.start` of an ended
/// crawl with a `before_record_commit` Hook: at most one reopens with its
/// Hooks active and the other is refused (`hook_undeclared` or
/// `run_interrupted`), so no Record ever commits without passing through the
/// Hook (#3542).
///
/// Covers: `operation:run.retry_failed`
#[test]
fn two_concurrent_retries_after_one_start_never_reopen_without_hooks() {
    let env = TestEnv::new();

    let (first, second, hooked, committed) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            crawled(client, "raced", (json!({}), json!({}), stamp()), |params| {
                if is_hook(params) {
                    Reply::Records(Vec::new())
                } else {
                    Reply::Fails("handler_failed", false)
                }
            })
            .await;
            client
                .call("crawl.start", stamped_start("raced"), &mut answer_hooked)
                .await;
            let retry = json!({ "run_id": "raced" });
            let mut attempt = 0usize;
            let mut handler = |params: &Value| {
                if is_hook(params) {
                    Reply::Records(Vec::new())
                } else {
                    attempt += 1;
                    // First retry fails fast so the Run ends quickly and would
                    // let a second concurrent retry reopen if both saw
                    // `redeclared: true`; any second delivery would try to
                    // commit a Record without Hooks.
                    if attempt == 1 {
                        Reply::Fails("handler_failed", false)
                    } else {
                        Reply::Records(vec![json!({ "page": page_of(params) })])
                    }
                }
            };
            let (first, second) = client
                .call_pair(
                    ("run.retry_failed", retry.clone()),
                    ("run.retry_failed", retry.clone()),
                    &mut handler,
                )
                .await;
            client.call("run.finish", retry, &mut handler).await;
            let hooked: Vec<_> = client
                .hooked
                .iter()
                .map(|params| params["hook"].clone())
                .collect();
            let committed = records(&run_file(&env, "raced")).len();
            (first, second, hooked, committed)
        },
    );

    let answers = [&first, &second];
    let reopened = answers
        .iter()
        .filter(|answer| answer.get("result") == Some(&json!({ "readmitted": 1 })))
        .count();
    let refused_codes: Vec<_> = answers
        .iter()
        .filter_map(|answer| {
            answer
                .get("error")
                .map(|error| error["data"]["code"].as_str().unwrap_or_default())
        })
        .collect();
    assert_eq!(reopened, 1, "first={first}\nsecond={second}");
    assert_eq!(refused_codes.len(), 1, "first={first}\nsecond={second}");
    assert!(
        matches!(refused_codes[0], "hook_undeclared" | "run_interrupted"),
        "expected hook_undeclared or run_interrupted, got {refused_codes:?}\nfirst={first}\nsecond={second}"
    );
    assert_eq!(
        committed,
        hooked.len(),
        "a Record committed without passing through its Hook: committed={committed}, hooked={hooked:?}"
    );
}

/// `run.resume` alone never reopens a stopped crawl whose start declared
/// Hooks in code: it is refused with `hook_undeclared`, naming the Hooks,
/// and the Run stays stopped. A start under its ID resumes it, and its
/// Record goes through them (ADR 0104's note of #2912).
///
/// Covers: `error:hook_undeclared`, `operation:run.resume`
#[test]
fn a_resume_of_a_crawl_with_hooks_waits_for_a_start_to_declare_them() {
    let env = TestEnv::new();

    let (refused, stopped, finished, hooked) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let run = json!({ "run_id": "paused" });
            client
                .call("crawl.start", stamped_start("paused"), &mut |_| {
                    Reply::Silent
                })
                .await;
            client
                .call("run.pause", run.clone(), &mut |_| Reply::Silent)
                .await;
            let refused = client
                .call("run.resume", run.clone(), &mut answer_hooked)
                .await;
            let stopped = client
                .call("run.report", run.clone(), &mut answer_hooked)
                .await;
            client
                .call("crawl.start", stamped_start("paused"), &mut answer_hooked)
                .await;
            let finished = client.call("run.finish", run, &mut answer_hooked).await;
            let hooked: Vec<_> = client
                .hooked
                .iter()
                .map(|params| params["hook"].clone())
                .collect();
            (refused, stopped, finished, hooked)
        },
    );

    assert_eq!(
        (
            refusal(&refused),
            stopped["result"]["lifecycle"].clone(),
            finished["result"]["lifecycle"].clone(),
            hooked,
            records(&run_file(&env, "paused")).len(),
        ),
        (
            stamp_undeclared("paused"),
            json!("stopped"),
            json!("finished"),
            vec![json!("stamp")],
            1,
        ),
        "{refused}\n{stopped}"
    );
}

/// A crawl with a `before_record_commit` Hook in code, checkpointed, resumes
/// from that Checkpoint on a second engine through `crawl.start` declaring
/// the Hook, and every Record committed after the resume goes through the
/// Hook; `run.resume` and a `crawl.start` without Hooks on the same
/// Checkpoint still answer `hook_undeclared`, and `crawl.start` with
/// `checkpoint` but no `run_id` answers `invalid_params` (#3541).
///
/// Covers: `error:hook_undeclared`, `operation:crawl.start`, `operation:run.resume`
#[test]
fn a_crawl_with_hooks_resumes_from_a_checkpoint_on_a_second_engine_through_start() {
    let first_engine = TestEnv::new();
    let second_engine = TestEnv::new();

    let checkpoint_path = crawl(
        || dependencies(&first_engine, RunStateOptions::default()),
        async |client| {
            let run = json!({ "run_id": "migrated" });
            client
                .call("crawl.start", stamped_start("migrated"), &mut |_| {
                    Reply::Silent
                })
                .await;
            let report = client
                .call("run.migrate", run, &mut |_| Reply::Silent)
                .await;
            report["result"]["checkpoint"]["location"]
                .as_str()
                .expect("migration writes a Checkpoint")
                .to_owned()
        },
    );

    let (no_run_id, resume_refused, start_without_hooks, resumed, finished, hooked) = crawl(
        || dependencies(&second_engine, RunStateOptions::default()),
        async |client| {
            let no_run_id = client
                .call(
                    "crawl.start",
                    json!({ "seeds": seeds(1), "labels": { "page": {} }, "hooks": stamp(), "checkpoint": checkpoint_path }),
                    &mut answer_hooked,
                )
                .await;
            let resume_refused = client
                .call(
                    "run.resume",
                    json!({ "run_id": "migrated", "checkpoint": checkpoint_path }),
                    &mut answer_hooked,
                )
                .await;
            let start_without_hooks = client
                .call(
                    "crawl.start",
                    json!({ "run_id": "migrated", "seeds": seeds(1), "labels": { "page": {} }, "checkpoint": checkpoint_path }),
                    &mut answer_hooked,
                )
                .await;
            let mut with_checkpoint = stamped_start("migrated");
            with_checkpoint["checkpoint"] = json!(checkpoint_path);
            let resumed = client
                .call("crawl.start", with_checkpoint, &mut answer_hooked)
                .await;
            let finished = client
                .call(
                    "run.finish",
                    json!({ "run_id": "migrated" }),
                    &mut answer_hooked,
                )
                .await;
            let hooked: Vec<_> = client.hooked.iter().map(|p| p["hook"].clone()).collect();
            (
                no_run_id,
                resume_refused,
                start_without_hooks,
                resumed,
                finished,
                hooked,
            )
        },
    );

    let committed = records(&run_file(&second_engine, "migrated"));
    assert_eq!(
        (
            refusal(&no_run_id).0,
            refusal(&resume_refused),
            refusal(&start_without_hooks),
            resumed["result"]["started_as"].clone(),
            finished["result"]["lifecycle"].clone(),
            hooked,
            committed.len(),
        ),
        (
            json!("invalid_params"),
            stamp_undeclared("migrated"),
            stamp_undeclared("migrated"),
            json!("resumed"),
            json!("finished"),
            vec![json!("stamp")],
            1,
        ),
        "no_run_id={no_run_id}\nresume_refused={resume_refused}\nstart_without_hooks={start_without_hooks}\nresumed={resumed}\nfinished={finished}"
    );
}

/// Proof for #5167: on `light_browser` backed by a `BrowserPages` adapter,
/// `before_navigation` Hooks in code run after `before_request`, receive the
/// opened `PageId` before navigation (matching `browser` under ADR 0104), and
/// stop the attempt before navigation when the Hook fails.
///
/// Covers: `story:3-168`, `setting:fetch.light_browser`
#[test]
fn a_light_browser_before_navigation_code_hook_receives_the_opened_page_id() {
    use std::sync::Arc;

    use goodfetch_page::page_value::BrowserPages;

    use super::scripted_browser::{ScriptedBrowserPages, ScriptedPageResponse};

    let has_light_browser_build = goodfetch_engine::browser_cache::Platform::current()
        .build_platform()
        .is_some_and(|platform| {
            goodfetch_fetch_tier::light_browser_pins()
                .iter()
                .any(|pin| pin.platform == Some(platform))
        });
    if !has_light_browser_build {
        return;
    }

    let env = TestEnv::new();
    let scripted = Arc::new(ScriptedBrowserPages::new(|url| {
        ScriptedPageResponse::html(
            url,
            200,
            "<!doctype html><html><body><h1>Light</h1></body></html>",
        )
    }));
    let tiers = super::tiers();
    tiers.open_scripted_browser(Arc::clone(&scripted) as Arc<dyn BrowserPages>);
    let engine = super::engine_with(tiers.clone());

    let (hooked, handled_page_id, report) = super::crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let start = json!({
                "run_id": "light-before-nav",
                "seeds": seeds(1),
                "labels": { "page": {} },
                "settings": {
                    "fetch": { "tier": "light_browser", "light_browser": true },
                    "consent": { "handling": "off" },
                },
                "hooks": [
                    { "name": "req", "stage": "before_request" },
                    { "name": "steer", "stage": "before_navigation" },
                    { "name": "landed", "stage": "after_navigation" },
                    { "name": "ready", "stage": "page_ready" },
                ],
            });
            let mut handler = |_: &Value| Reply::Records(vec![json!({ "ok": true })]);
            let started = client.call("crawl.start", start, &mut handler).await;
            assert!(started.get("result").is_some(), "{started}");
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "light-before-nav" }),
                    &mut handler,
                )
                .await;
            let handled_page_id = client
                .handled
                .first()
                .and_then(|params| params["page_id"].as_str())
                .map(str::to_owned);
            (client.hooked.clone(), handled_page_id, report)
        },
    )
    .0;

    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let opened = scripted.opened_ids.lock().unwrap().clone();
    assert_eq!(opened.len(), 1, "expected 1 opened light_browser page");
    let opened_id = opened[0].0.clone();
    assert_eq!(handled_page_id.as_deref(), Some(opened_id.as_str()));

    let before_nav = hooked
        .iter()
        .find(|params| params["stage"] == "before_navigation")
        .expect("before_navigation Hook must run");
    assert_eq!(before_nav["hook"], "steer");
    assert_eq!(before_nav["tier"], "light_browser");
    assert_eq!(
        before_nav["page"]["page_id"],
        json!(opened_id),
        "before_navigation Hook on light_browser must receive the opened PageId: {before_nav}"
    );
    assert!(
        before_nav["page"]["session_id"].is_string(),
        "before_navigation Hook must include session_id: {before_nav}"
    );

    let stages: Vec<&str> = hooked
        .iter()
        .filter_map(|params| params["stage"].as_str())
        .collect();
    assert_eq!(
        stages,
        vec![
            "before_request",
            "before_navigation",
            "after_navigation",
            "page_ready"
        ]
    );
    assert!(
        tiers.table_counts().is_empty(),
        "scripted light_browser run must leave zero table entries: {:?}",
        tiers.table_counts()
    );

    // When a before_navigation code Hook fails, navigation does not proceed.
    let env_fail = TestEnv::new();
    let scripted_fail = Arc::new(ScriptedBrowserPages::new(|url| {
        ScriptedPageResponse::html(url, 200, "<html></html>")
    }));
    let tiers_fail = super::tiers();
    tiers_fail.open_scripted_browser(Arc::clone(&scripted_fail) as Arc<dyn BrowserPages>);
    let engine_fail = super::engine_with(tiers_fail.clone());

    let fail_report = super::crawl_on(
        &engine_fail,
        || dependencies(&env_fail, RunStateOptions::default()),
        async |client| {
            let start = json!({
                "run_id": "light-before-nav-fail",
                "seeds": seeds(1),
                "labels": { "page": {} },
                "settings": {
                    "fetch": { "tier": "light_browser", "light_browser": true },
                    "consent": { "handling": "off" },
                },
                "hooks": [
                    { "name": "steer", "stage": "before_navigation" },
                ],
            });
            let mut handler = |params: &Value| {
                if is_hook(params) {
                    Reply::FailsWith(
                        "hook_failed",
                        false,
                        json!({ "exception_type": "Error", "exception_message": "stop before nav" }),
                    )
                } else {
                    Reply::Records(Vec::new())
                }
            };
            let started = client.call("crawl.start", start, &mut handler).await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "light-before-nav-fail" }),
                    &mut handler,
                )
                .await
        },
    )
    .0;

    assert_eq!(
        fail_report["result"]["requests"]["failed"], 1,
        "{fail_report}"
    );
    assert!(
        scripted_fail.navigated_urls.lock().unwrap().is_empty(),
        "failing before_navigation Hook must stop before navigation"
    );
    assert!(tiers_fail.table_counts().is_empty());
}
