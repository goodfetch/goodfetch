//! Rust SDK Hooks in code (ADR 0104): declaration validation, `HookOn` and
//! `RecordHookOn` scoping, stage dispatch across async `Crawl` and
//! `blocking::Crawl`, and caught panics inside `serve` (`story:11-1102`).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_collie::{Collie, Schema};
use goodfetch_collie_client::logging::engine_log_level;
#[cfg(unix)]
use goodfetch_foxhound::RunId;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, fetch, politeness, secrets, session, site_preferences,
    timeout as timeout_settings,
};
use goodfetch_foxhound::testing::FakeError as _;
use goodfetch_foxhound::{
    BeforeRecordCommitContext, BeforeRequestContext, ConnectOptions, Crawl, CrawlContext,
    CrawlHookStage, Dataset, DatasetDeclaration, EngineChoice, Error, ErrorCode, Foxhound, HookOn,
    Label, LabelDeclaration, PageHookContext, RecordHookOn, RequestChange, ResponseChange, Seed,
    blocking, error_code,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{Form, HelloParams, ProductVersion, Surface};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::hook::HookIneffectiveDetails;
use goodfetch_protocol::foxhound::outcomes::{Ending, OutcomeKind, SkipReason};
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::hook::{HookDuplicateDetails, HookFailedDetails};
use goodfetch_protocol::page::request::SecretHeader;
#[cfg(unix)]
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::secrets::placeholders::BoundPlaceholder;
#[cfg(unix)]
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    ProvingGround, SCRIPTED_DAEMON_TOKEN, TestEnv, Tool, browser_cache_in_home, real_time_runtime,
    reported_address, tools,
};
#[cfg(unix)]
use goodfetch_test_support::{SnapshotValues, cli};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(unix)]
use tokio_util::task::TaskTracker;

#[cfg(unix)]
use super::crawl_context::{StopsTheDaemon, format_frames, start_unix_daemon_tap, url_authority};
use super::{collie_options, options};

#[cfg(unix)]
const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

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
        |_ctx: BeforeRequestContext<Value>| async { Ok(RequestChange::none()) },
    );
    let err = empty_labels.unwrap_err();
    assert_eq!(err.code(), error_code::HOOK_INEFFECTIVE);
    let details = err.details::<HookIneffectiveDetails>().unwrap();
    assert_eq!(details.stage, "before_request");
    assert_eq!(details.hook, "before_request#1");

    // Empty datasets -> hook_ineffective with no I/O.
    let empty_datasets = crawl.before_record_commit(
        RecordHookOn::datasets(std::iter::empty::<&Dataset<BookRecord>>()),
        |ctx: BeforeRecordCommitContext<Value>| async { Ok(ctx.into_record()) },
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
            Ok(RequestChange::none())
        });
    assert_eq!(foreign_label.unwrap_err().code(), error_code::LABEL_UNKNOWN);

    // Foreign Dataset -> dataset_unknown at once.
    let foreign_dataset = crawl.before_record_commit(
        &other_ds,
        |ctx: BeforeRecordCommitContext<BookRecord>| async { Ok(ctx.into_record()) },
    );
    assert_eq!(
        foreign_dataset.unwrap_err().code(),
        error_code::DATASET_UNKNOWN
    );

    // Duplicate Hook name -> hook_duplicate at once.
    crawl
        .before_request(HookOn::from(&book).named("tag"), |_ctx| async {
            Ok(RequestChange::none())
        })
        .unwrap();
    let dup = crawl.after_response(HookOn::from(&book).named("tag"), |_ctx| async {
        Ok(ResponseChange::none())
    });
    let err = dup.unwrap_err();
    assert_eq!(err.code(), ErrorCode::HOOK_DUPLICATE);
    let dup_details = err.details::<HookDuplicateDetails>().unwrap();
    assert_eq!(dup_details.hook, "tag");
    assert_eq!(dup_details.stage, "after_response");

    // Anonymous closures default to stage#position (1-based per stage).
    crawl
        .before_request(&book, |_ctx| async { Ok(RequestChange::none()) })
        .unwrap();
    let dup_default = crawl.after_response(
        HookOn::every_label().named("before_request#2"),
        |_ctx| async { Ok(ResponseChange::none()) },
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

fn register_scoped_handlers(
    crawl: &mut Crawl<'static>,
    book: &Label<BookPayload>,
    author: &Label<AuthorPayload>,
    titles: &Dataset<BookRecord>,
    events: &Arc<Mutex<Vec<String>>>,
) {
    let e = Arc::clone(events);
    let titles = titles.clone();
    crawl
        .handle(book, move |ctx: CrawlContext<BookPayload>| {
            let titles = titles.clone();
            let e = Arc::clone(&e);
            async move {
                e.lock()
                    .unwrap()
                    .push(format!("handler_session:{}", ctx.page()?.session().id().0));
                let title = format!("shelf-{}", ctx.payload().shelf);
                ctx.push(&titles, &BookRecord { title }).await?;
                Ok(())
            }
        })
        .unwrap();
    crawl
        .handle(author, |_ctx: CrawlContext<AuthorPayload>| async { Ok(()) })
        .unwrap();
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
                Ok(RequestChange::none())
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
                    Ok(RequestChange::none())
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
                Ok(ResponseChange::none())
            }
        })
        .unwrap();

    let e = Arc::clone(events);
    crawl
        .page_ready(&book, move |ctx: PageHookContext<BookPayload>| {
            let e = Arc::clone(&e);
            async move {
                assert_eq!(ctx.stage(), &CrawlHookStage::PageReady);
                let mut log = e.lock().unwrap();
                log.push(format!("page_ready:shelf={}", ctx.payload().shelf));
                log.push(format!(
                    "page_ready_session:{}",
                    ctx.page().session().id().0
                ));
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
                    Ok(ctx.into_record())
                }
            },
        )
        .unwrap();

    register_scoped_handlers(&mut crawl, &book, &author, &titles, events);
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
        let hook_session_id = recorded
            .iter()
            .find_map(|entry| entry.strip_prefix("page_ready_session:"))
            .expect("page_ready records its Session ID");
        let handler_session_id = recorded
            .iter()
            .find_map(|entry| entry.strip_prefix("handler_session:"))
            .expect("handler records its Session ID");
        assert!(
            !hook_session_id.is_empty(),
            "page_ready must carry a non-empty Session ID"
        );
        assert_eq!(hook_session_id, handler_session_id);

        foxhound.close().await.unwrap();
    });
}

type RecordedHookRefs = Arc<Mutex<Vec<(String, String, String)>>>;
type RecordedHandlerRef = Arc<Mutex<Option<(String, String)>>>;

fn build_browser_page_hook_session_crawl(
    hook_refs: &RecordedHookRefs,
    handler_ref: &RecordedHandlerRef,
) -> (Crawl<'static>, Label<()>) {
    let mut crawl = Crawl::new();
    let listing = crawl.label::<()>("listing").unwrap();

    let hr = Arc::clone(hook_refs);
    crawl
        .before_navigation(HookOn::from(&listing).named("bn_sess"), move |ctx| {
            let hr = Arc::clone(&hr);
            async move {
                hr.lock().unwrap().push((
                    "before_navigation".to_owned(),
                    ctx.page().id().0.clone(),
                    ctx.page().session().id().0.clone(),
                ));
                Ok(())
            }
        })
        .unwrap();

    let hr = Arc::clone(hook_refs);
    crawl
        .after_navigation(HookOn::from(&listing).named("an_sess"), move |ctx| {
            let hr = Arc::clone(&hr);
            async move {
                hr.lock().unwrap().push((
                    "after_navigation".to_owned(),
                    ctx.page().id().0.clone(),
                    ctx.page().session().id().0.clone(),
                ));
                Ok(())
            }
        })
        .unwrap();

    let hr = Arc::clone(hook_refs);
    crawl
        .page_ready(HookOn::from(&listing).named("pr_sess"), move |ctx| {
            let hr = Arc::clone(&hr);
            async move {
                hr.lock().unwrap().push((
                    "page_ready".to_owned(),
                    ctx.page().id().0.clone(),
                    ctx.page().session().id().0.clone(),
                ));
                Ok(())
            }
        })
        .unwrap();

    let hdl = Arc::clone(handler_ref);
    crawl
        .handle(&listing, move |ctx: CrawlContext<()>| {
            let hdl = Arc::clone(&hdl);
            async move {
                let page = ctx.page()?;
                *hdl.lock().unwrap() = Some((page.id().0.clone(), page.session().id().0.clone()));
                Ok(())
            }
        })
        .unwrap();

    (crawl, listing)
}

/// On the browser tier, `before_navigation`, `after_navigation`, and
/// `page_ready` Hooks receive the attempt's real non-empty `page_id` and
/// `session_id` matching the handler's (BUG-01).
///
/// Covers: story:11-1041, story:11-1042
#[test]
fn browser_page_hooks_carry_real_session_id_matching_handler() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let hook_refs = Arc::new(Mutex::new(Vec::new()));
    let handler_ref = Arc::new(Mutex::new(None));
    let (crawl, listing) = build_browser_page_hook_session_crawl(&hook_refs, &handler_ref);

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let browser_settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(site_preferences::RESPECT_ROBOTS_TXT, false)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    proving_ground.url("catalog.test", "/catalog/1"),
                    &listing,
                    (),
                )],
            )
            .settings(browser_settings)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.requests.as_ref().unwrap().succeeded, 1);
        foxhound.close().await.unwrap();
    });

    let (expected_page_id, expected_session_id) = handler_ref
        .lock()
        .unwrap()
        .clone()
        .expect("handler recorded its Page ID and Session ID");
    assert!(
        !expected_page_id.is_empty(),
        "handler must carry a non-empty Page ID"
    );
    assert!(
        !expected_session_id.is_empty(),
        "handler must carry a non-empty Session ID"
    );
    let seen = hook_refs.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            (
                "before_navigation".to_owned(),
                expected_page_id.clone(),
                expected_session_id.clone(),
            ),
            (
                "after_navigation".to_owned(),
                expected_page_id.clone(),
                expected_session_id.clone(),
            ),
            (
                "page_ready".to_owned(),
                expected_page_id,
                expected_session_id
            ),
        ]
    );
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
                Ok(RequestChange::none())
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
                    Ok(ResponseChange::none())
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
                    Ok(RequestChange::none())
                }
            })
            .unwrap();

        let o2 = Arc::clone(&order);
        crawl
            .before_request(HookOn::from(&page).named("code_second"), move |_ctx| {
                let o2 = Arc::clone(&o2);
                async move {
                    o2.lock().unwrap().push("code_second".to_owned());
                    Ok(RequestChange::none())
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

/// `before_request` adds a header, removes one with `null`, accepts a Secret
/// placeholder, rewrites the URL to another `catalog` page (observed on the
/// Proving Ground), skips out-of-scope rewrites, refuses forbidden headers
/// (`Host`, `Cookie`, `Authorization`, `Proxy-*`) as `header_forbidden` inside
/// `hook_failed`, and skips via `ctx.skip(message)`.
///
/// Covers: story:11-1043, story:11-1044
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Proving Ground test covering before_request URL rewrite, headers, secrets, forbidden headers, and skip"
)]
#[test]
fn before_request_changes_headers_secret_url_scope_forbidden_and_skip() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let mut env_os = env.env_os();
    env_os.insert(
        std::ffi::OsString::from("GOODFETCH_FOXHOUND_ENGINE_PATH"),
        tools().unwrap().path(Tool::Foxhound).unwrap().into(),
    );
    env_os.insert(
        std::ffi::OsString::from("GF_TEST_HOOK_SECRET"),
        std::ffi::OsString::from("resolved-secret-value-1482"),
    );

    let rewrite_from = proving_ground.url("catalog.test", "/catalog/1");
    let rewrite_to = proving_ground.url("catalog.test", "/catalog/2");
    let out_of_scope_url = proving_ground.url("news.test", "/news/1");
    let skip_url = proving_ground.url("catalog.test", "/catalog/3");
    let forbidden_urls: Vec<(&str, String)> = [
        ("Host", "/catalog/4"),
        ("Cookie", "/catalog/5"),
        ("Authorization", "/catalog/6"),
        ("Proxy-Authorization", "/catalog/7"),
    ]
    .into_iter()
    .map(|(header, path)| (header, proving_ground.url("catalog.test", path)))
    .collect();

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(ConnectOptions::default().environment(env_os))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let rewrite = crawl.label::<()>("rewrite").unwrap();
        let oos = crawl.label::<()>("oos").unwrap();
        let skip_lbl = crawl.label::<()>("skip_lbl").unwrap();
        let forbidden = crawl.label::<String>("forbidden").unwrap();

        let target = rewrite_to.clone();
        crawl
            .before_request(HookOn::from(&rewrite).named("rewrite_hook"), move |ctx| {
                let target = target.clone();
                async move {
                    assert_eq!(
                        ctx.headers().get("X-Remove").map(String::as_str),
                        Some("gone")
                    );
                    Ok(RequestChange::none()
                        .url(target)
                        .header("X-Added", "from-hook")
                        .remove_header("X-Remove")
                        .secret_header(
                            "X-Api-Key",
                            SecretHeader::Value {
                                placeholder: "api_key".to_owned(),
                                prefix: None,
                            },
                        ))
                }
            })
            .unwrap();

        let oos_target = out_of_scope_url.clone();
        crawl
            .before_request(HookOn::from(&oos).named("oos_hook"), move |_ctx| {
                let oos_target = oos_target.clone();
                async move { Ok(RequestChange::none().url(oos_target)) }
            })
            .unwrap();

        crawl
            .before_request(
                HookOn::from(&skip_lbl).named("skip_hook"),
                |ctx| async move { Err(ctx.skip("not wanted")) },
            )
            .unwrap();

        crawl
            .before_request(
                HookOn::from(&forbidden).named("forbidden_hook"),
                |ctx: BeforeRequestContext<String>| async move {
                    let header = ctx.payload().clone();
                    Ok(RequestChange::none().header(header, "bad"))
                },
            )
            .unwrap();

        let seen_url: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let seen_url_clone = Arc::clone(&seen_url);
        crawl
            .handle(&rewrite, move |ctx: CrawlContext<()>| {
                let seen_url_clone = Arc::clone(&seen_url_clone);
                async move {
                    *seen_url_clone.lock().unwrap() = Some(ctx.response().url().to_owned());
                    Ok(())
                }
            })
            .unwrap();
        crawl
            .handle(&oos, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl
            .handle(&skip_lbl, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl
            .handle(&forbidden, |_ctx: CrawlContext<String>| async { Ok(()) })
            .unwrap();

        let mut seeds = vec![
            Seed::new(&rewrite_from, &rewrite, ()).header("X-Remove", "gone"),
            Seed::new(proving_ground.url("catalog.test", "/catalog/8"), &oos, ()),
            Seed::new(&skip_url, &skip_lbl, ()),
        ];
        for (header, url) in &forbidden_urls {
            seeds.push(Seed::new(url, &forbidden, (*header).to_owned()));
        }

        let mut placeholders = std::collections::BTreeMap::new();
        placeholders.insert(
            "api_key".to_owned(),
            BoundPlaceholder::read(&json!({
                "reference": "env:GF_TEST_HOOK_SECRET",
                "domains": ["catalog.test"],
            }))
            .unwrap(),
        );
        let run = foxhound
            .start_crawl(&crawl, seeds)
            .settings(
                fast_http_settings()
                    .set(secrets::PLACEHOLDERS, placeholders)
                    .set(crawl_settings::retry::MAX, 0),
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let reqs = report.requests.as_ref().unwrap();
        assert_eq!(reqs.succeeded, 1);
        assert_eq!(reqs.skipped, 2);
        assert_eq!(reqs.failed, 4);

        // Proving Ground received the rewritten /catalog/2 with X-Added + resolved secret and without X-Remove.
        assert_eq!(
            seen_url.lock().unwrap().as_deref(),
            Some(rewrite_to.as_str())
        );
        let pg_reqs = proving_ground.received_requests().unwrap();
        let catalog2 = pg_reqs
            .of_the_case()
            .find(|req| req.host == "catalog.test" && req.target == "/catalog/2")
            .expect("Proving Ground observed rewritten /catalog/2");
        assert!(
            catalog2
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-added") && v == "from-hook")
        );
        assert!(
            !catalog2
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-remove"))
        );
        assert!(
            catalog2
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-api-key")
                    && v == "resolved-secret-value-1482")
        );

        let outcomes: Vec<_> = run.outcomes().try_collect().await.unwrap();
        let oos_outcome = outcomes.iter().find(|o| o.request.label == "oos").unwrap();
        assert!(matches!(
            oos_outcome.ending,
            Ending::Skipped {
                reason: SkipReason::OutOfScope,
                ..
            }
        ));
        let skip_outcome = outcomes
            .iter()
            .find(|o| o.request.label == "skip_lbl")
            .unwrap();
        assert!(matches!(
            &skip_outcome.ending,
            Ending::Skipped {
                reason: SkipReason::Hook,
                message: Some(msg),
            } if msg == "not wanted"
        ));

        for outcome in outcomes.iter().filter(|o| o.request.label == "forbidden") {
            let Ending::Failed { error } = &outcome.ending else {
                panic!("expected failed outcome for forbidden header: {outcome:?}");
            };
            assert_eq!(error.code, ErrorCode::HOOK_FAILED.as_str());
            assert_eq!(error.details["wrapped_code"], "header_forbidden");
        }

        foxhound.close().await.unwrap();
    });
}

/// `after_response` replaces the response body (observed by the handler),
/// ends an attempt `blocked` with `block(cause, message?)`, or retries with
/// `retry(message)`.
///
/// Covers: story:11-1043, story:11-1044
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Proving Ground test covering after_response body replacement, block, and retry"
)]
#[test]
fn after_response_replaces_body_blocks_and_retries() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let replace = crawl.label::<()>("replace").unwrap();
        let block_lbl = crawl.label::<()>("block_lbl").unwrap();
        let retry_lbl = crawl.label::<()>("retry_lbl").unwrap();

        let replaced_html = "<html><body><h1>Hook Replaced Body</h1></body></html>";
        crawl
            .after_response(
                HookOn::from(&replace).named("replace_body"),
                move |_ctx| async move { Ok(ResponseChange::none().body(replaced_html)) },
            )
            .unwrap();

        let chained_obs = Arc::new(Mutex::new(None));
        let chained_obs_clone = Arc::clone(&chained_obs);
        crawl
            .after_response(
                HookOn::from(&replace).named("observe_replaced"),
                move |ctx| {
                    let chained_obs_clone = Arc::clone(&chained_obs_clone);
                    async move {
                        let cl = ctx.response().headers().get("content-length").cloned();
                        let body = ctx.response().text().await?;
                        *chained_obs_clone.lock().unwrap() = Some((cl, body));
                        Ok(ResponseChange::none())
                    }
                },
            )
            .unwrap();

        crawl
            .after_response(
                HookOn::from(&block_lbl).named("soft_block"),
                |ctx| async move { Err(ctx.block(BlockCause::RateLimit, Some("soft wall"))) },
            )
            .unwrap();

        let retry_attempts: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
        let retry_attempts_clone = Arc::clone(&retry_attempts);
        crawl
            .after_response(HookOn::from(&retry_lbl).named("retry_once"), move |ctx| {
                let retry_attempts_clone = Arc::clone(&retry_attempts_clone);
                async move {
                    let attempt = ctx.attempt();
                    retry_attempts_clone.lock().unwrap().push(attempt);
                    if attempt == 1 {
                        return Err(ctx.retry("transient soft glitch"));
                    }
                    Ok(ResponseChange::none())
                }
            })
            .unwrap();

        let heading: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let heading_clone = Arc::clone(&heading);
        crawl
            .handle(&replace, move |ctx: CrawlContext<()>| {
                let heading_clone = Arc::clone(&heading_clone);
                async move {
                    let html = ctx.page()?.content().await?;
                    *heading_clone.lock().unwrap() = Some(html);
                    Ok(())
                }
            })
            .unwrap();
        crawl
            .handle(&block_lbl, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl
            .handle(&retry_lbl, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/1"),
                        &replace,
                        (),
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/2"),
                        &block_lbl,
                        (),
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/3"),
                        &retry_lbl,
                        (),
                    ),
                ],
            )
            .settings(
                fast_http_settings()
                    .set(crawl_settings::retry::MAX, 2)
                    .set(session::pool::MAX_SIZE, 1),
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let reqs = report.requests.as_ref().unwrap();
        assert_eq!(reqs.succeeded, 2);
        assert_eq!(reqs.blocked, 1);
        assert!(
            heading
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|html| html.contains("<h1>Hook Replaced Body</h1>"))
        );
        let (seen_cl, seen_body) = chained_obs
            .lock()
            .unwrap()
            .clone()
            .expect("second after_response hook ran");
        assert_eq!(seen_cl.as_deref(), Some("53"));
        assert_eq!(seen_body, replaced_html);
        assert_eq!(*retry_attempts.lock().unwrap(), vec![1, 2]);

        let outcomes: Vec<_> = run.outcomes().try_collect().await.unwrap();
        let blocked = outcomes
            .iter()
            .find(|o| o.request.label == "block_lbl")
            .unwrap();
        assert!(matches!(
            blocked.ending,
            Ending::Blocked {
                cause: BlockCause::RateLimit
            }
        ));

        foxhound.close().await.unwrap();
    });
}

/// `before_record_commit` transforms Records, rejects changed Records that
/// violate their Dataset's schema into `rejected_records` without failing the
/// request, counts `drop_record(reason)` by reason in the report without
/// storing them, writes `reject(reason)` into `rejected_records` with Hook
/// metadata, and discards everything staged when a Record-stage Hook raises.
///
/// Covers: story:11-1043, story:11-1044, story:11-1061
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Proving Ground test covering before_record_commit edits, schema re-check, drop, reject, and raise rollback"
)]
#[test]
fn before_record_commit_changes_revalidates_drops_rejects_and_discards_on_raise() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 767).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let child_url = proving_ground.url("catalog.test", "/catalog/99");

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let main = crawl.label::<()>("main").unwrap();
        let fail_stage = crawl.label::<()>("fail_stage").unwrap();
        let child = crawl.label::<()>("child").unwrap();

        let items_schema = Schema::<Value>::json(json!({
            "type": "object",
            "properties": {
                "sku": { "type": "string" },
                "price": { "type": "integer", "minimum": 1 }
            },
            "required": ["sku", "price"],
            "additionalProperties": false
        }))
        .unwrap();
        let items = crawl
            .dataset::<Value>(DatasetDeclaration::new("items").schema(&items_schema))
            .unwrap();

        crawl
            .before_record_commit(
                RecordHookOn::from(&items).named("curate_items"),
                |ctx: BeforeRecordCommitContext<Value>| async move {
                    let sku = ctx.record()["sku"].as_str().unwrap_or("");
                    match sku {
                        "transform" => Ok(json!({ "sku": "TRANSFORM", "price": 42 })),
                        "break_schema" => Ok(json!({ "sku": "break_schema", "price": -5 })),
                        "drop_me" => Err(ctx.drop_record("out_of_stock")),
                        "reject_me" => Err(ctx.reject("bad_margin")),
                        "raise_here" => Err("record hook exploded".into()),
                        _ => Ok(ctx.into_record()),
                    }
                },
            )
            .unwrap();

        let items_main = items.clone();
        crawl
            .handle(&main, move |ctx: CrawlContext<()>| {
                let items = items_main.clone();
                async move {
                    ctx.push(&items, &json!({ "sku": "transform", "price": 10 }))
                        .await?;
                    ctx.push(&items, &json!({ "sku": "break_schema", "price": 10 }))
                        .await?;
                    ctx.push(&items, &json!({ "sku": "drop_me", "price": 10 }))
                        .await?;
                    ctx.push(&items, &json!({ "sku": "reject_me", "price": 10 }))
                        .await?;
                    Ok(())
                }
            })
            .unwrap();

        let items_fail = items.clone();
        let child_lbl = child.clone();
        let child_target = child_url.clone();
        crawl
            .handle(&fail_stage, move |ctx: CrawlContext<()>| {
                let items = items_fail.clone();
                let child_lbl = child_lbl.clone();
                let child_target = child_target.clone();
                async move {
                    ctx.push(&items, &json!({ "sku": "staged_before_raise", "price": 9 }))
                        .await?;
                    ctx.push(&items, &json!({ "sku": "raise_here", "price": 9 }))
                        .await?;
                    ctx.enqueue(&child_target, &child_lbl, ()).await?;
                    ctx.run()
                        .key_value_store()
                        .set("staged_key", &json!(true))
                        .await?;
                    Ok(())
                }
            })
            .unwrap();

        let child_ran: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
        let child_ran_clone = Arc::clone(&child_ran);
        crawl
            .handle(&child, move |_ctx: CrawlContext<()>| {
                let child_ran_clone = Arc::clone(&child_ran_clone);
                async move {
                    *child_ran_clone.lock().unwrap() = true;
                    Ok(())
                }
            })
            .unwrap();

        let main_url = proving_ground.url("catalog.test", "/catalog/1");
        let fail_url = proving_ground.url("catalog.test", "/catalog/2");
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(&main_url, &main, ()),
                    Seed::new(&fail_url, &fail_stage, ()),
                ],
            )
            .settings(fast_http_settings().set(crawl_settings::retry::MAX, 0))
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let reqs = report.requests.as_ref().unwrap();
        assert_eq!(reqs.succeeded, 1);
        assert_eq!(reqs.failed, 1);
        assert!(
            !*child_ran.lock().unwrap(),
            "staged enqueue must be discarded when Record Hook raises"
        );

        // KV write staged by the raising attempt was discarded.
        let kv_val: Option<Value> = run.run().key_value_store().get("staged_key").await.unwrap();
        assert!(kv_val.is_none());

        // Report counts committed, dropped (by reason), and rejected.
        let ds_report = report
            .records
            .as_ref()
            .unwrap()
            .iter()
            .find(|r| r.dataset == "items")
            .unwrap();
        assert_eq!(ds_report.committed, 1);
        assert_eq!(ds_report.dropped, 1);
        assert_eq!(ds_report.rejected, 2);
        assert_eq!(ds_report.dropped_by_reason.get("out_of_stock"), Some(&1));

        // Committed Records: only the transformed Record (never staged_before_raise, dropped, or rejected).
        let committed: Vec<_> = run.records(&items).try_collect().await.unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(
            committed[0].value,
            json!({ "sku": "TRANSFORM", "price": 42 })
        );

        // Rejected Records: break_schema (schema re-check) + reject_me (explicit reject), both naming curate_items.
        let rejected: Vec<_> = run.rejected_records(&items).try_collect().await.unwrap();
        assert_eq!(rejected.len(), 2);
        assert_eq!(
            rejected[0].data,
            json!({ "sku": "break_schema", "price": -5 })
        );
        assert_eq!(rejected[0].hook.as_deref(), Some("curate_items"));
        assert_ne!(rejected[0].issues.len(), 0);
        assert_eq!(rejected[0].url, main_url);
        assert_ne!(rejected[0].request_id, "");

        assert_eq!(rejected[1].data, json!({ "sku": "reject_me", "price": 10 }));
        assert_eq!(rejected[1].reason, "bad_margin");
        assert_eq!(rejected[1].hook.as_deref(), Some("curate_items"));
        assert_eq!(rejected[1].url, main_url);
        assert_eq!(rejected[1].request_id, rejected[0].request_id);

        foxhound.close().await.unwrap();
    });
}

/// Runs a `ScriptedEngine` daemon that answers `run.start` with `hook_failed`
/// for a lifecycle stage (`label: null`) and checks that `goodfetch_collie_client::Error`
/// (`ErrorCode::HOOK_FAILED`, `HookFailedDetails`) is caught identically from
/// both a `Collie` and a `Foxhound` connection.
fn assert_hook_failed_from_both_connections() {
    for (name, is_collie) in [("collie", true), ("foxhound", false)] {
        let hello = HelloParams {
            needs: Some(if is_collie {
                Product::Collie
            } else {
                Product::Foxhound
            }),
            log_level: Some(engine_log_level()),
            token: Some(SCRIPTED_DAEMON_TOKEN.to_owned()),
            form: Some(Form::Rust),
            ..HelloParams::new(
                Surface::Rust,
                ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            )
        };
        let script = json!({
            "description": "Daemon answers run.start with hook_failed for a lifecycle stage.",
            "steps": [
                { "expect": { "method": "hello", "params": serde_json::to_value(hello).unwrap() } },
                {
                    "reply": {
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": env!("CARGO_PKG_VERSION"),
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": []
                        }
                    }
                },
                { "expect": { "method": "run.start", "params": {} } },
                {
                    "reply": {
                        "error": {
                            "code": -32004,
                            "message": "The `run_started` Hook `audit` failed with RuntimeError: lifecycle boom",
                            "data": {
                                "code": "hook_failed",
                                "retryable": true,
                                "stage": "run_started",
                                "hook": "audit",
                                "label": null,
                                "exception_type": "RuntimeError",
                                "exception_message": "lifecycle boom",
                                "exception_stack": "at audit",
                                "wrapped_code": null
                            }
                        }
                    }
                },
                { "close": {} }
            ]
        });
        let sub = TestEnv::new();
        let path = sub.folder().join(format!("hook-failed-{name}.json"));
        fs::write(&path, serde_json::to_vec(&script).unwrap()).unwrap();
        let mut command = sub.process_command(tools().unwrap().path(Tool::ScriptedEngine).unwrap());
        command
            .arg("--script")
            .arg(&path)
            .args(["--mode", "socket"])
            .stderr(std::process::Stdio::null());
        let daemon = sub.spawn(&mut command).unwrap();
        reported_address(&mut daemon.child()).unwrap();
        let error: Error = real_time_runtime().block_on(async {
            if is_collie {
                let conn = Collie::connect(
                    collie_options(&sub).engine(goodfetch_collie::EngineChoice::Daemon),
                )
                .await
                .unwrap();
                let err = conn.start().await.unwrap_err();
                conn.close().await.unwrap();
                err
            } else {
                let conn = Foxhound::connect(options(&sub).engine(EngineChoice::Daemon))
                    .await
                    .unwrap();
                let err = conn.start().await.unwrap_err();
                conn.close().await.unwrap();
                err
            }
        });
        assert!(
            daemon.child().wait().unwrap().success(),
            "the Scripted engine played its script whole"
        );
        assert_eq!(error.code(), ErrorCode::HOOK_FAILED);
        let details: HookFailedDetails = error.details().unwrap();
        assert_eq!(details.stage.as_str(), "run_started");
        assert_eq!(details.hook, "audit");
        assert_eq!(details.label, None);
        assert_eq!(details.exception_type, "RuntimeError");
        assert_eq!(details.exception_message, "lifecycle boom");
        assert_eq!(details.exception_stack, "at audit");
        assert_eq!(details.wrapped_code, None);
    }
}

fn build_hook_failure_retry_crawl() -> (Crawl<'static>, [Label<()>; 4]) {
    let mut crawl = Crawl::new();
    let prog_no_retry = crawl
        .label::<()>(LabelDeclaration::new("prog_no_retry"))
        .unwrap();
    let prog_retry = crawl
        .label::<()>(
            LabelDeclaration::new("prog_retry")
                .settings(Settings::new().set(crawl_settings::retry::HANDLER_FAILED, true)),
        )
        .unwrap();
    let wrapped_retry = crawl
        .label::<()>(LabelDeclaration::new("wrapped_retry"))
        .unwrap();
    let wrapped_no_retry = crawl
        .label::<()>(
            LabelDeclaration::new("wrapped_no_retry")
                .settings(Settings::new().set(crawl_settings::retry::HANDLER_FAILED, true)),
        )
        .unwrap();

    let prog_retry_calls = Arc::new(AtomicU32::new(0));
    let wrapped_retry_calls = Arc::new(AtomicU32::new(0));

    crawl
        .before_request(
            HookOn::labels([&prog_no_retry]).named("prog_no_retry_hook"),
            |_| async { Err(Box::new(std::io::Error::other("program boom")) as _) },
        )
        .unwrap();
    let calls = Arc::clone(&prog_retry_calls);
    crawl
        .before_request(
            HookOn::labels([&prog_retry]).named("prog_retry_hook"),
            move |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n == 1 {
                        return Err(Box::new(std::io::Error::other("retryable bug")) as _);
                    }
                    Ok(RequestChange::none())
                }
            },
        )
        .unwrap();
    let calls = Arc::clone(&wrapped_retry_calls);
    crawl
        .before_request(
            HookOn::labels([&wrapped_retry]).named("wrapped_retry_hook"),
            move |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n == 1 {
                        return Err(
                            Box::new(Error::fake(ErrorCode::NAVIGATION_FAILED, "net hiccup")) as _,
                        );
                    }
                    Ok(RequestChange::none())
                }
            },
        )
        .unwrap();
    crawl
        .before_request(
            HookOn::labels([&wrapped_no_retry]).named("wrapped_no_retry_hook"),
            |_| async {
                Err(Box::new(Error::fake(ErrorCode::SETTING_INVALID, "bad setting")) as _)
            },
        )
        .unwrap();

    for lbl in [
        &prog_no_retry,
        &prog_retry,
        &wrapped_retry,
        &wrapped_no_retry,
    ] {
        crawl.handle(lbl, |_| async { Ok(()) }).unwrap();
    }

    (
        crawl,
        [prog_no_retry, prog_retry, wrapped_retry, wrapped_no_retry],
    )
}

/// A Hook that throws ends the work `hook_failed` with `stage`, `hook`,
/// `label`, exception type/message/stack and `wrapped_code`; a program
/// exception retries only under `crawl.retry.handler_failed`, a wrapped
/// retryable code retries by its own flag, a wrapped non-retryable code does
/// not retry even under `crawl.retry.handler_failed`, both drawing on
/// `crawl.retry.max`; and `ErrorCode::HOOK_FAILED` / `HookFailedDetails`
/// (from `goodfetch-collie-client`) are caught from either connection.
///
/// Covers: story:11-1046, error:hook_failed, setting:crawl.retry.handler_failed, setting:crawl.retry.max
#[test]
fn hook_failure_details_retry_rules_and_collie_client_error() {
    assert_hook_failed_from_both_connections();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 14830).unwrap();
    env.user_configuration(&proving_ground.description().reaching());

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let (crawl, [prog_no_retry, prog_retry, wrapped_retry, wrapped_no_retry]) =
            build_hook_failure_retry_crawl();

        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/1"),
                        &prog_no_retry,
                        (),
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/2"),
                        &prog_retry,
                        (),
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/3"),
                        &wrapped_retry,
                        (),
                    ),
                    Seed::new(
                        proving_ground.url("catalog.test", "/catalog/4"),
                        &wrapped_no_retry,
                        (),
                    ),
                ],
            )
            .settings(
                fast_http_settings()
                    .set(crawl_settings::handler::CONCURRENCY, 1_u64)
                    .set(crawl_settings::retry::MAX, 2_u64),
            )
            .await
            .unwrap();
        let _report = crawl.serve(&run).await.unwrap();

        let outcomes: Vec<_> = run.outcomes().try_collect().await.unwrap();
        let by = |name: &str| outcomes.iter().find(|o| o.request.label == name).unwrap();

        let pnr = by("prog_no_retry");
        assert_eq!(pnr.attempts, 1);
        let Ending::Failed { error } = &pnr.ending else {
            panic!("expected failed")
        };
        assert_eq!(error.code, "hook_failed");
        assert!(error.message.contains("BoxError") && error.message.contains("program boom"));
        assert_eq!(
            Value::Object(error.details.clone()),
            json!({
                "stage": "before_request",
                "hook": "prog_no_retry_hook",
                "label": "prog_no_retry",
                "exception_type": "BoxError",
                "exception_message": "program boom",
                "exception_stack": "",
                "wrapped_code": null,
            })
        );

        assert!(matches!(by("prog_retry").ending, Ending::Succeeded { .. }));
        assert_eq!(by("prog_retry").attempts, 2);

        let wr = by("wrapped_retry");
        assert!(matches!(wr.ending, Ending::Succeeded { .. }));
        assert_eq!(wr.attempts, 2);
        assert_eq!(wr.errors[0].details["wrapped_code"], "navigation_failed");

        let wnr = by("wrapped_no_retry");
        assert_eq!(wnr.attempts, 1);
        let Ending::Failed { error } = &wnr.ending else {
            panic!("expected failed")
        };
        assert_eq!(error.code, "hook_failed");
        assert_eq!(error.details["wrapped_code"], "setting_invalid");

        // `run.outcomes` filtered to `failed` and `run.failed_requests()` read endings from committed state.
        let failed_stream: Vec<_> = run
            .outcomes()
            .kinds([OutcomeKind::Failed])
            .try_collect()
            .await
            .unwrap();
        let failed_list = run.failed_requests().await.unwrap();
        assert_eq!(failed_stream.len(), 2);
        assert_eq!(failed_list.len(), 2);

        foxhound.close().await.unwrap();
    });
}

/// A Hook past a Label-lowered `timeout.hook` fails `deadline_exceeded` naming
/// `timeout.hook` and the stage, then succeeds on retry.
///
/// Covers: story:11-1047, setting:timeout.hook, error:deadline_exceeded
#[test]
fn hook_past_label_timeout_hook_fails_deadline_exceeded_naming_setting() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 14831).unwrap();
    env.user_configuration(&proving_ground.description().reaching());

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let tight =
            crawl
                .label::<()>(LabelDeclaration::new("tight").settings(
                    Settings::new().set(timeout_settings::HOOK, Duration::from_millis(150)),
                ))
                .unwrap();
        let attempts = Arc::new(AtomicU32::new(0));
        let cancelled_early = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls = Arc::clone(&attempts);
        let cancelled_flag = Arc::clone(&cancelled_early);
        crawl
            .before_request(HookOn::labels([&tight]).named("slow_hook"), move |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let cancelled_flag = Arc::clone(&cancelled_flag);
                async move {
                    if n == 1 {
                        struct DropGuard(Arc<std::sync::atomic::AtomicBool>, bool);
                        impl Drop for DropGuard {
                            fn drop(&mut self) {
                                if !self.1 {
                                    self.0.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                        let mut guard = DropGuard(cancelled_flag, false);
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        guard.1 = true;
                    }
                    Ok(RequestChange::none())
                }
            })
            .unwrap();
        crawl.handle(&tight, |_| async { Ok(()) }).unwrap();

        let run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    proving_ground.url("catalog.test", "/catalog/1"),
                    &tight,
                    (),
                )],
            )
            .settings(
                fast_http_settings()
                    .set(timeout_settings::HOOK, Duration::from_secs(5))
                    .set(crawl_settings::retry::MAX, 2_u64),
            )
            .await
            .unwrap();
        let _report = crawl.serve(&run).await.unwrap();

        let outcomes: Vec<_> = run.outcomes().try_collect().await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].ending, Ending::Succeeded { .. }));
        assert_eq!(outcomes[0].attempts, 2);
        let first_err = &outcomes[0].errors[0];
        assert_eq!(first_err.code, "deadline_exceeded");
        assert_eq!(first_err.details["limit"]["key"], "timeout.hook");
        assert_eq!(first_err.details["limit"]["value"], 150);
        assert!(
            cancelled_early.load(Ordering::SeqCst),
            "timed-out Rust hook future must be dropped on $/cancel"
        );

        foxhound.close().await.unwrap();
    });
}

/// No SDK manifest registers a `request_ended` Hook or a failed-request
/// handler; `outcomes` and `failed_requests`/`failedRequests` read endings
/// from committed state instead (ADRs 0102, 0104).
///
/// Covers: story:11-1048
#[test]
fn no_sdk_manifest_registers_request_ended_or_failed_request_handler() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let forbidden = [
        "request_ended",
        "requestEnded",
        "on_failed_request",
        "onFailedRequest",
        "failed_request_handler",
        "failedRequestHandler",
    ];
    for rel in [
        "crates/foxhound/goodfetch-foxhound/manifest.toml",
        "sdks/typescript/manifest.toml",
        "sdks/python/manifest.toml",
    ] {
        let text = fs::read_to_string(root.join(rel)).unwrap();
        for name in forbidden {
            let needle = format!("member = \"{name}\"");
            assert!(
                !text.contains(&needle),
                "{rel} must not declare forbidden member `{name}`"
            );
        }
        assert!(
            text.contains("member = \"outcomes\""),
            "{rel} must expose `outcomes`"
        );
        assert!(
            text.contains("member = \"failed_requests\"")
                || text.contains("member = \"failedRequests\""),
            "{rel} must expose `failed_requests` / `failedRequests`"
        );
    }
}

/// Counted figure (ADR 0071): protocol-count snapshot for a request through a
/// `beforeRequest` (`before_request`) Hook against the real `goodfetch-foxhound`
/// Daemon.
///
/// Covers: story:11-1048
#[cfg(unix)]
#[test]
fn protocol_counts_for_request_through_before_request_hook() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, 14832).unwrap();
    let config = format!(
        "daemon.idle_timeout = 60000\n{}",
        site.description().reaching()
    );
    env.user_configuration(&config);
    let _stops = StopsTheDaemon(&env);
    let started = cli(&env, FOXHOUND)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");

    let url = site.url("catalog.test", "/catalog/1");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&url), "catalog.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "before-req-hook", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>(LabelDeclaration::new("page")).unwrap();
        crawl
            .before_request(HookOn::labels([&page]).named("stamp"), |_| async {
                Ok(RequestChange::none().header("X-Hook", "1"))
            })
            .unwrap();
        crawl.handle(&page, |_| async { Ok(()) }).unwrap();

        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(fast_http_settings().set(crawl_settings::handler::CONCURRENCY, 1_u64)),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("hook-before-req-counted").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&url, &page, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("hooks_before_request_protocol_counts", summary);
}
