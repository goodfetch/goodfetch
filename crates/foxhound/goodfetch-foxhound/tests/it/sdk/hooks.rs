//! Rust SDK Hooks in code (ADR 0104): declaration validation, `HookOn` and
//! `RecordHookOn` scoping, stage dispatch across async `Crawl` and
//! `blocking::Crawl`, and caught panics inside `serve` (`story:11-1102`).
#![expect(
    clippy::disallowed_types,
    reason = "integration tests record Hook observations across async tasks"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests lay out Plugin store bundles and read Run traces"
)]

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_foxhound::settings::{Settings, fetch, politeness, site_preferences};
use goodfetch_foxhound::{
    BeforeRecordCommitContext, BeforeRequestContext, ConnectOptions, Crawl, CrawlContext,
    CrawlHookStage, Dataset, ErrorCode, Foxhound, HookOn, Label, LabelDeclaration, PageHookContext,
    RecordHookOn, Seed, blocking, error_code,
};
use goodfetch_protocol::foxhound::hook::HookIneffectiveDetails;
use goodfetch_protocol::foxhound::outcomes::Ending;
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::hook::HookDuplicateDetails;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv, Tool, real_time_runtime, tools};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::options;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BookPayload {
    shelf: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AuthorPayload {
    code: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BookRecord {
    title: String,
}

fn fast_http_settings() -> Settings {
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(site_preferences::RESPECT_ROBOTS_TXT, false)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
}

/// Covers: story:11-1041, story:11-1042, story:11-1045
#[test]
fn immediate_hook_declaration_checks_need_no_io() {
    let mut crawl = Crawl::new();
    let mut other = Crawl::new();
    let book = crawl.label::<BookPayload>("book").unwrap();
    let other_label = other.label::<()>("foreign").unwrap();
    let titles = crawl.dataset::<BookRecord>("titles").unwrap();
    let other_ds = other.dataset::<BookRecord>("other_titles").unwrap();

    // Empty labels -> hook_ineffective with no I/O.
    let empty_labels = crawl.before_request(
        HookOn::labels(std::iter::empty::<&Label<()>>()),
        |_ctx: BeforeRequestContext<Value>| async { Ok(()) },
    );
    let err = empty_labels.unwrap_err();
    assert_eq!(err.code(), error_code::HOOK_INEFFECTIVE);
    let details = err.details::<HookIneffectiveDetails>().unwrap();
    assert_eq!(details.stage, "before_request");
    assert_eq!(details.hook, "before_request#1");

    // Empty datasets -> hook_ineffective with no I/O.
    let empty_datasets = crawl.before_record_commit(
        RecordHookOn::datasets(std::iter::empty::<&Dataset<BookRecord>>()),
        |_ctx: BeforeRecordCommitContext<Value>| async { Ok(()) },
    );
    let err = empty_datasets.unwrap_err();
    assert_eq!(err.code(), error_code::HOOK_INEFFECTIVE);
    assert_eq!(
        err.details::<HookIneffectiveDetails>().unwrap().stage,
        "before_record_commit"
    );

    // Foreign Label -> label_unknown at once.
    let foreign_label = crawl
        .before_request(&other_label, |_ctx: BeforeRequestContext<()>| async {
            Ok(())
        });
    assert_eq!(foreign_label.unwrap_err().code(), error_code::LABEL_UNKNOWN);

    // Foreign Dataset -> dataset_unknown at once.
    let foreign_dataset = crawl.before_record_commit(
        &other_ds,
        |_ctx: BeforeRecordCommitContext<BookRecord>| async { Ok(()) },
    );
    assert_eq!(
        foreign_dataset.unwrap_err().code(),
        error_code::DATASET_UNKNOWN
    );

    // Duplicate Hook name -> hook_duplicate at once.
    crawl
        .before_request(HookOn::from(&book).named("tag"), |_ctx| async { Ok(()) })
        .unwrap();
    let dup = crawl.after_response(HookOn::from(&book).named("tag"), |_ctx| async { Ok(()) });
    let err = dup.unwrap_err();
    assert_eq!(err.code(), ErrorCode::HOOK_DUPLICATE);
    let dup_details = err.details::<HookDuplicateDetails>().unwrap();
    assert_eq!(dup_details.hook, "tag");
    assert_eq!(dup_details.stage, "after_response");

    // Anonymous closures default to stage#position (1-based per stage).
    crawl
        .before_request(&book, |_ctx| async { Ok(()) })
        .unwrap();
    let dup_default = crawl.after_response(
        HookOn::every_label().named("before_request#2"),
        |_ctx| async { Ok(()) },
    );
    assert_eq!(dup_default.unwrap_err().code(), ErrorCode::HOOK_DUPLICATE);
    let _ = titles;
}

/// Covers: story:11-1045
#[test]
fn navigation_hook_on_forced_http_fails_start_with_hook_ineffective() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let http_label = crawl
            .label::<()>(
                LabelDeclaration::new("static")
                    .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
            )
            .unwrap();
        crawl
            .handle(&http_label, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl
            .before_navigation(HookOn::from(&http_label).named("nav_hook"), |_ctx| async {
                Ok(())
            })
            .unwrap();

        let err = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    proving_ground.url("catalog.test", "/catalog/1"),
                    &http_label,
                    (),
                )],
            )
            .settings(fast_http_settings())
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::HOOK_INEFFECTIVE);
        let details = err.details::<HookIneffectiveDetails>().unwrap();
        assert_eq!(details.hook, "nav_hook");
        assert_eq!(details.stage, "before_navigation");

        foxhound.close().await.unwrap();
    });
}

fn build_scoped_hook_crawl(
    events: &Arc<Mutex<Vec<String>>>,
) -> (Crawl<'static>, Label<BookPayload>, Label<AuthorPayload>) {
    let mut crawl = Crawl::new();
    let book = crawl.label::<BookPayload>("book").unwrap();
    let author = crawl.label::<AuthorPayload>("author").unwrap();
    let titles = crawl.dataset::<BookRecord>("titles").unwrap();

    let e = Arc::clone(events);
    crawl
        .before_request(HookOn::from(&book).named("first_book"), move |ctx| {
            let e = Arc::clone(&e);
            async move {
                e.lock()
                    .unwrap()
                    .push(format!("before:first_book:shelf={}", ctx.payload().shelf));
                Ok(())
            }
        })
        .unwrap();

    let e = Arc::clone(events);
    crawl
        .before_request(
            HookOn::every_label()
                .only(&book)
                .only(&author)
                .named("both"),
            move |ctx: BeforeRequestContext<Value>| {
                let e = Arc::clone(&e);
                async move {
                    e.lock()
                        .unwrap()
                        .push(format!("before:both:{}", ctx.label()));
                    Ok(())
                }
            },
        )
        .unwrap();

    let e = Arc::clone(events);
    crawl
        .after_response(HookOn::every_label().named("seen_resp"), move |ctx| {
            let e = Arc::clone(&e);
            async move {
                e.lock().unwrap().push(format!(
                    "after_resp:{}:{}",
                    ctx.label(),
                    ctx.response().status()
                ));
                Ok(())
            }
        })
        .unwrap();

    let e = Arc::clone(events);
    crawl
        .page_ready(&book, move |ctx: PageHookContext<BookPayload>| {
            let e = Arc::clone(&e);
            async move {
                assert_eq!(ctx.stage(), &CrawlHookStage::PageReady);
                e.lock()
                    .unwrap()
                    .push(format!("page_ready:shelf={}", ctx.payload().shelf));
                Ok(())
            }
        })
        .unwrap();

    let e = Arc::clone(events);
    crawl
        .before_record_commit(
            RecordHookOn::from(&titles).only(&book).named("check_title"),
            move |ctx: BeforeRecordCommitContext<BookRecord>| {
                let e = Arc::clone(&e);
                async move {
                    e.lock().unwrap().push(format!(
                        "record:{}:{}",
                        ctx.dataset(),
                        ctx.record().title
                    ));
                    Ok(())
                }
            },
        )
        .unwrap();

    crawl
        .handle(&book, move |ctx: CrawlContext<BookPayload>| {
            let titles = titles.clone();
            async move {
                ctx.push(
                    &titles,
                    &BookRecord {
                        title: format!("shelf-{}", ctx.payload().shelf),
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();
    crawl
        .handle(&author, |_ctx: CrawlContext<AuthorPayload>| async {
            Ok(())
        })
        .unwrap();

    (crawl, book, author)
}

/// Covers: story:11-1041, story:11-1042
#[test]
fn scoped_hooks_run_in_declaration_order_with_typed_payloads_and_records() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (crawl, book, author) = build_scoped_hook_crawl(&events);

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/1"),
                        &book,
                        BookPayload { shelf: 7 },
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/2"),
                        &author,
                        AuthorPayload {
                            code: "a1".to_owned(),
                        },
                    ),
                ],
            )
            .settings(fast_http_settings())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.requests.as_ref().unwrap().succeeded, 2);

        let recorded = events.lock().unwrap().clone();
        let pos = |needle: &str| {
            recorded
                .iter()
                .position(|entry| entry == needle)
                .unwrap_or_else(|| panic!("missing `{needle}` in {recorded:?}"))
        };
        assert!(pos("before:first_book:shelf=7") < pos("before:both:book"));
        assert!(pos("before:both:book") < pos("after_resp:book:200"));
        assert!(pos("after_resp:book:200") < pos("page_ready:shelf=7"));
        assert!(pos("page_ready:shelf=7") < pos("record:titles:shelf-7"));
        assert!(recorded.iter().any(|entry| entry == "before:both:author"));
        assert!(
            recorded
                .iter()
                .any(|entry| entry == "after_resp:author:200")
        );
        assert_eq!(
            recorded
                .iter()
                .filter(|entry| entry.starts_with("before:first_book"))
                .count(),
            1
        );

        foxhound.close().await.unwrap();
    });
}

/// A Hook's panic inside `serve` is caught as `hook_failed` with its stage,
/// Hook name and Label, and `serve` goes on to complete the rest of the crawl.
///
/// Covers: story:11-1102
#[test]
fn hook_panic_inside_serve_is_caught_as_hook_failed_and_serve_continues() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let boom = crawl.label::<()>("boom").unwrap();
        let ok_label = crawl.label::<()>("ok").unwrap();

        crawl
            .before_request(HookOn::from(&boom).named("panicking_hook"), |_ctx| async {
                panic!("hook exploded");
            })
            .unwrap();
        crawl
            .handle(&boom, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl
            .handle(&ok_label, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(proving_ground.url("catalog.test", "/catalog/1"), &boom, ()),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/2"),
                        &ok_label,
                        (),
                    ),
                ],
            )
            .settings(fast_http_settings())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.requests.as_ref().unwrap().failed, 1);
        assert_eq!(report.requests.as_ref().unwrap().succeeded, 1);

        let failed = run.failed_requests().await.unwrap();
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0].ending, Ending::Failed { .. }));
        let attempt_err = failed[0].errors.last().unwrap();
        assert_eq!(attempt_err.code, ErrorCode::HOOK_FAILED.as_str());
        assert_eq!(attempt_err.details["hook"], "panicking_hook");
        assert_eq!(attempt_err.details["stage"], "before_request");
        assert_eq!(attempt_err.details["label"], "boom");
        assert_eq!(attempt_err.details["exception_type"], "panic");
        assert!(
            attempt_err.details["exception_message"]
                .as_str()
                .unwrap_or("")
                .contains("hook exploded")
        );

        foxhound.close().await.unwrap();
    });
}

#[test]
fn blocking_crawl_declares_and_runs_hooks() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let foxhound = blocking::Foxhound::connect(options(&env)).unwrap();
    let mut crawl = blocking::Crawl::new();
    let page = crawl.label::<BookPayload>("page").unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let seen = Arc::clone(&seen);
        crawl
            .before_request(HookOn::from(&page).named("sync_before"), move |ctx| {
                seen.lock()
                    .unwrap()
                    .push(format!("before:{}", ctx.payload().shelf));
                Ok(())
            })
            .unwrap();
    }
    {
        let seen = Arc::clone(&seen);
        crawl
            .after_response(
                &page,
                move |ctx: blocking::AfterResponseContext<BookPayload>| {
                    seen.lock()
                        .unwrap()
                        .push(format!("after:{}", ctx.response().status()));
                    Ok(())
                },
            )
            .unwrap();
    }
    crawl
        .handle(&page, |_ctx: blocking::CrawlContext<BookPayload>| Ok(()))
        .unwrap();

    let run = foxhound
        .start_crawl(
            &crawl,
            [Seed::new(
                proving_ground.url("catalog.test", "/catalog/1"),
                &page,
                BookPayload { shelf: 3 },
            )],
        )
        .settings(fast_http_settings())
        .send()
        .unwrap();
    let report = crawl.serve(&run).unwrap();
    assert_eq!(report.requests.as_ref().unwrap().succeeded, 1);
    assert_eq!(*seen.lock().unwrap(), vec!["before:3", "after:200"]);
    foxhound.close().unwrap();
}

/// Installs `goodfetch-scripted-plugin` as a `before_request` Hook plugin
/// declared in Operator policy (`[[settings.hooks]]`), so it runs before any
/// code Hook at that stage.
fn install_settings_hook_plugin(home: &Path, plugin_name: &str, hook_name: &str) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    fs::write(
        &policy,
        format!(
            "{written}\n[settings.plugins.{plugin_name}]\nallow = true\n\n[[settings.hooks]]\nname = \"{hook_name}\"\nstage = \"before_request\"\nplugin = \"{plugin_name}\"\n"
        ),
    )
    .unwrap();

    let bundle = home.join("plugins").join(plugin_name).join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(scripted, bundle.join("plugin")).unwrap();

    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": plugin_name,
            "version": "1.0.0",
            "kinds": [{ "kind": "hook", "capabilities": [] }],
            "hook_stages": ["before_request"],
            "network_level": "none",
        },
        "answers": { "hook.call": { "result": {} } },
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();

    let manifest = json!({
        "manifest_version": "0.1",
        "name": plugin_name,
        "version": "1.0.0",
        "kinds": ["hook"],
        "hook_stages": ["before_request"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

/// Settings-named Hooks run before code Hooks at the same stage on a Proving
/// Ground crawl, and code Hooks then run in declaration order.
///
/// Covers: story:11-1042
#[test]
fn settings_named_hook_runs_before_code_hooks_on_proving_ground() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    install_settings_hook_plugin(env.home(), "order-probe", "settings_first");

    let home = env.home().to_path_buf();
    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    real_time_runtime().block_on(async {
        let mut env_map = env.env_os();
        env_map.insert(
            std::ffi::OsString::from("GOODFETCH_FOXHOUND_ENGINE_PATH"),
            tools().unwrap().path(Tool::Foxhound).unwrap().into(),
        );
        let foxhound = Foxhound::connect(ConnectOptions::default().environment(env_map))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();

        let o1 = Arc::clone(&order);
        let h1 = home.clone();
        crawl
            .before_request(HookOn::from(&page).named("code_first"), move |ctx| {
                let o1 = Arc::clone(&o1);
                let trace_path =
                    HomeLayout::of(&h1).run_trace(ctx.run().id().as_str(), RUN_TRACE_PLUGIN_CALLS);
                async move {
                    let trace = fs::read_to_string(&trace_path).unwrap_or_default();
                    let mut log = o1.lock().unwrap();
                    if trace.contains("\"plugin\":\"order-probe\"")
                        || trace.contains("\"order-probe\"")
                    {
                        log.push("settings_first".to_owned());
                    }
                    log.push("code_first".to_owned());
                    Ok(())
                }
            })
            .unwrap();

        let o2 = Arc::clone(&order);
        crawl
            .before_request(HookOn::from(&page).named("code_second"), move |_ctx| {
                let o2 = Arc::clone(&o2);
                async move {
                    o2.lock().unwrap().push("code_second".to_owned());
                    Ok(())
                }
            })
            .unwrap();

        crawl
            .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    proving_ground.url("catalog.test", "/catalog/1"),
                    &page,
                    (),
                )],
            )
            .settings(fast_http_settings())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.requests.as_ref().unwrap().succeeded, 1);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["settings_first", "code_first", "code_second"]
        );
        foxhound.close().await.unwrap();
    });
}
