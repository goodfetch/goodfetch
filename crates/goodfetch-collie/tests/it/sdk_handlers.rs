//! SDK handlers end-to-end and conformance tests (spec #596, ticket #1029;
//! ADRs 0033, 0104, 0109 and 0132).
//!
//! Covers: `story:7-72`, `story:7-73`, `story:7-114`, `story:7-76`, `story:11-57`, `story:11-131`
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests set up homes, read Run traces and manage Daemon lifecycles on their own thread"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::sync::mpsc;
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, RunOrigin, SettingsLayer};
use goodfetch_collie_client::settings::{Settings, content, proxy, timeout};
use goodfetch_collie_client::{ClientConnection, HandlerRequests};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::key_value_store::VALUE_INVALID;
use goodfetch_protocol::page::{Asked, ExtractorName, FormatsRequest, MarkdownFormat};
use goodfetch_protocol::plugin::extractor::{
    EXTRACT_CONTENT, ExtractContentResult, ExtractHandlerFailedDetails,
};
use goodfetch_protocol::run::{PluginConfinement, PluginForm, RunReport};
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache, cli, real_time_runtime,
};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};
use serde_json::{Value, json};
use tracing::Instrument as _;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, short_idle};

const SEED: u64 = 1029;

fn env_options(env: &TestEnv) -> ConnectOptions {
    let map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    ConnectOptions::default().environment(map)
}

fn extractor_name(name: &str) -> ExtractorName {
    ExtractorName::new(name).unwrap()
}

/// Two handlers of a single-key kind fail `connect()` with `setting_invalid`
/// when nothing else sets the key, and succeed when `content.extractor` is
/// set; a handler named as a built-in or an installed Plugin fails `connect()`
/// with `setting_invalid`; an unknown `content.extractor` fails when its scope
/// opens (`connect()` or `run.start`).
///
/// Covers: `story:7-72`, `error:setting_invalid`
#[test]
fn connect_and_run_start_refuse_ambiguous_clashing_and_unknown_extractors() {
    let env = TestEnv::new();
    // Install a dummy Extractor Plugin in the store to verify name clash.
    let bundle = env
        .home()
        .join("plugins")
        .join("installed_ext")
        .join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(
        bundle.join("goodfetch-plugin.json"),
        json!({
            "manifest_version": "0.1",
            "name": "installed_ext",
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string(),
    )
    .unwrap();

    real_time_runtime().block_on(async {
        // 1. Duplicate name on ConnectOptions -> setting_invalid with fix naming key.
        let duplicate = Collie::connect(env_options(&env).extractor("dup").extractor("dup"))
            .await
            .unwrap_err();
        assert_eq!(duplicate.code(), ErrorCode::SETTING_INVALID, "{duplicate}");
        assert!(
            duplicate
                .fix()
                .is_some_and(|f| f.contains("content.extractor")),
            "duplicate fix must name choosing key: {duplicate:?}"
        );

        // 1b. Two handlers without choosing setting -> setting_invalid on connect().
        let ambiguous = Collie::connect(env_options(&env).extractor("alpha").extractor("beta"))
            .await
            .unwrap_err();
        assert_eq!(ambiguous.code(), ErrorCode::SETTING_INVALID, "{ambiguous}");
        assert!(
            ambiguous
                .fix()
                .is_some_and(|f| f.contains("content.extractor")),
            "ambiguous fix must name choosing key: {ambiguous:?}"
        );

        // 2. Built-in name clash -> setting_invalid on connect() (extract & browser).
        let builtin = Collie::connect(env_options(&env).extractor("dom_smoothie"))
            .await
            .unwrap_err();
        assert_eq!(builtin.code(), ErrorCode::SETTING_INVALID, "{builtin}");
        let builtin_browser = Collie::connect(env_options(&env).browser_backend("chromium"))
            .await
            .unwrap_err();
        assert_eq!(
            builtin_browser.code(),
            ErrorCode::SETTING_INVALID,
            "{builtin_browser}"
        );

        // 3. Installed Plugin name clash -> setting_invalid on connect().
        let installed = Collie::connect(env_options(&env).extractor("installed_ext"))
            .await
            .unwrap_err();
        assert_eq!(installed.code(), ErrorCode::SETTING_INVALID, "{installed}");

        // 4. Unknown handler in connect() settings -> setting_invalid.
        let unknown_connect = Collie::connect(
            env_options(&env)
                .settings(Settings::new().set(content::EXTRACTOR, extractor_name("nonexistent"))),
        )
        .await
        .unwrap_err();
        assert_eq!(
            unknown_connect.code(),
            ErrorCode::SETTING_INVALID,
            "{unknown_connect}"
        );

        // 5. Two handlers WITH content.extractor chosen -> succeeds!
        let chosen = Collie::connect(
            env_options(&env)
                .extractor("alpha")
                .extractor("beta")
                .settings(Settings::new().set(content::EXTRACTOR, extractor_name("alpha"))),
        )
        .await
        .unwrap();

        // 6. Unknown handler in run.start settings -> setting_invalid.
        let unknown_run = chosen
            .start()
            .settings(Settings::new().set(content::EXTRACTOR, extractor_name("still_missing")))
            .await
            .unwrap_err();
        assert_eq!(
            unknown_run.code(),
            ErrorCode::SETTING_INVALID,
            "{unknown_run}"
        );

        chosen.close().await.unwrap();
    });
}

/// On a Daemon shared by two Clients, Client A's registered SDK handler is
/// visible only to Client A's Runs: Client B's Run naming that handler is
/// refused with `setting_invalid` and never routes to Client A.
///
/// Covers: `story:7-72`, `story:7-73`, `error:setting_invalid`
#[test]
fn daemon_routes_sdk_handlers_only_to_the_client_that_registered_them() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stop = StopsTheDaemon::of(&env, COLLIE);
    let started = cli(&env, COLLIE).args(["daemon", "start"]).run().unwrap();
    assert_eq!(started.exit, Some(0), "{started:?}");

    real_time_runtime().block_on(async {
        let client_a = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .extractor("client_a_only"),
        )
        .await
        .unwrap();
        let client_b = Collie::connect(env_options(&env).engine(EngineChoice::Daemon))
            .await
            .unwrap();

        // Client A's Run can use client_a_only (auto-selected via `registered`),
        // and cannot be started `detached` while using that SDK handler.
        let run_a = client_a.start().await.unwrap();
        run_a.finish().await.unwrap();
        let detached_a = client_a.start_recipe("demo").detached().await.unwrap_err();
        assert_eq!(
            detached_a.code(),
            ErrorCode::DETACH_UNSUPPORTED,
            "{detached_a}"
        );
        let detached_details: goodfetch_protocol::run::DetachUnsupportedDetails =
            detached_a.details().unwrap();
        assert_eq!(detached_details.key, "content.extractor");
        assert!(
            detached_details.fix.contains("content.extractor"),
            "{detached_details:?}"
        );

        // Client B's Run naming client_a_only is refused with setting_invalid.
        let refused = client_b
            .start()
            .settings(Settings::new().set(content::EXTRACTOR, extractor_name("client_a_only")))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), ErrorCode::SETTING_INVALID, "{refused}");

        client_b.close().await.unwrap();
        client_a.close().await.unwrap();
    });
}

#[derive(Debug)]
struct Exported(mpsc::Sender<SpanData>);

impl SpanExporter for Exported {
    fn export(
        &self,
        batch: Vec<SpanData>,
    ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
        for span in batch {
            let _ = self.0.send(span);
        }
        std::future::ready(Ok(()))
    }
}

fn proving_ground_toml(proving_ground: &ProvingGround) -> String {
    let mut toml = String::from("egress.private_ranges = [");
    for (i, host) in proving_ground.description().resolve.keys().enumerate() {
        if i > 0 {
            toml.push_str(", ");
        }
        let _ = write!(toml, "\"{host}\"");
    }
    toml.push_str("]\n[settings.network.resolve]\n");
    for (host, address) in &proving_ground.description().resolve {
        let _ = writeln!(toml, "\"{host}\" = [\"{address}\"]");
    }
    toml
}

async fn serve_four_extractor_calls(mut requests: HandlerRequests) -> (bool, Option<String>, bool) {
    // Call 1: succeed + check trace context span nesting.
    let call1 = requests.next().await.unwrap();
    let saw_name = call1
        .params()
        .get("handler")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let span = call1.span();
    let mut nested_span_ok = false;
    span.in_scope(|| {
        let child = tracing::info_span!("sdk_handler_child");
        let _entered = child.enter();
        nested_span_ok = true;
    });
    call1
        .answer(json!({
            "title": "SDK Title",
            "text": "SDK body text",
            "markdown": "# SDK Title\n\nSDK body text",
            "metadata": { "source_kind": "sdk" },
        }))
        .unwrap();

    // Call 2: return a GoodfetchError -> keeps its code (value_invalid).
    let call2 = requests.next().await.unwrap();
    let gf_err = goodfetch_collie_client::Error::of_sdk(
        &VALUE_INVALID,
        "bad html from handler",
        "fix html",
        &json!({ "value": "html" }),
    );
    call2
        .fail(gf_err, ErrorCode::EXTRACT_HANDLER_FAILED)
        .unwrap();

    // Call 3: return a non-Goodfetch BoxError -> becomes extract_handler_failed.
    let call3 = requests.next().await.unwrap();
    call3
        .fail("rust extractor boom", ErrorCode::EXTRACT_HANDLER_FAILED)
        .unwrap();

    // Call 4: wait for engine $/cancel past timeout.plugin -> cancelled() resolves.
    let call4 = requests.next().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), call4.cancelled())
        .await
        .expect("HandlerCall::cancelled() must resolve on engine $/cancel");
    let cancel_ok = call4.is_cancelled();
    // Late answer after $/cancel is discarded cleanly.
    call4
        .answer(json!({
            "title": "Late",
            "text": "Late",
            "markdown": "Late",
            "metadata": {},
        }))
        .unwrap();

    (cancel_ok, saw_name, nested_span_ok)
}

fn assert_unconfined_report_and_provenance(env: &TestEnv, run_id: &str, report: &RunReport) {
    let recorded = report
        .plugins
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|p| p.name == "my_ext")
        .expect("RunReport::plugins must list the SDK handler");
    assert_eq!(recorded.form, PluginForm::SdkHandler);
    assert_eq!(recorded.confinement, PluginConfinement::Unconfined);

    let provenance_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let provenance_lines: Vec<Value> = fs::read_to_string(&provenance_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let entry = provenance_lines
        .iter()
        .find(|line| line.get("action") == Some(&json!("extract_content")))
        .expect("trace/provenance.jsonl must record extract_content");
    assert_eq!(entry.get("extractor"), Some(&json!("my_ext")));
    assert_eq!(entry.get("form"), Some(&json!("sdk_handler")));
    assert_eq!(entry.get("confined"), Some(&json!(false)));
    assert_eq!(entry.get("confinement"), Some(&json!("unconfined")));
}

/// A Rust SDK handler registered via `ConnectOptions::extractor` serves
/// `page.formats` on a real linked Collie engine:
/// - routes `extract.content` with `handler` naming it;
/// - writes `trace/provenance.jsonl` with `form: "sdk_handler"`, `confined: false`;
/// - records `PluginForm::SdkHandler` and `PluginConfinement::Unconfined` in `RunReport::plugins`;
/// - keeps a `GoodfetchError`'s code, wraps other errors in `extract_handler_failed`;
/// - resolves `HandlerCall::cancelled()` when `timeout.plugin` passes and the engine sends `$/cancel`;
/// - makes the incoming `_meta` Trace context current via `HandlerCall::span()` so child spans nest under the engine's.
///
/// Covers: `story:7-72`, `story:7-73`, `story:7-114`, `story:7-76`, `error:extract_handler_failed`, `error:deadline_exceeded`
#[test]
fn sdk_extractor_serves_page_formats_records_unconfined_provenance_handles_errors_cancel_and_trace()
{
    let (sender, received) = mpsc::channel();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(Exported(sender))
        .build();
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("sdk-handlers-test"))),
    )
    .unwrap();

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground_toml(&proving_ground));
    let cache = browser_cache(&env).unwrap();
    let product_url = proving_ground.url("extraction.test", "/markdown/mixed/product");

    let mut env_map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    env_map.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        cache.as_os_str().to_owned(),
    );

    let (cancel_resolved, saw_handler_name, trace_nested) = real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .environment(env_map)
                .extractor("my_ext")
                .settings(Settings::new().set(timeout::PLUGIN, Duration::from_millis(250))),
        )
        .await
        .unwrap();

        let client: &ClientConnection = collie.as_ref();
        let requests = client.handler_requests(EXTRACT_CONTENT).unwrap();
        let handler_task = tokio::spawn(serve_four_extractor_calls(requests));

        let run = collie.start().await.unwrap();
        let run_id = run.id().to_string();
        let page = run.new_page().await.unwrap();
        page.goto(&product_url).await.unwrap();

        // 1. Happy path -> served by SDK handler "my_ext" via `registered`,
        //    inside a program span so the handler's child span inherits its trace.
        let formats = async {
            page.formats(FormatsRequest {
                markdown: Some(MarkdownFormat::Asked(Asked)),
                text: Some(Asked),
                ..Default::default()
            })
            .await
        }
        .instrument(tracing::info_span!("program_formats"))
        .await
        .unwrap();
        assert_eq!(
            formats.markdown.as_deref(),
            Some("# SDK Title\n\nSDK body text")
        );
        assert_eq!(formats.text.as_deref(), Some("SDK body text"));

        // 2. GoodfetchError keeps its code.
        let text_only = || FormatsRequest {
            text: Some(Asked),
            ..Default::default()
        };
        let err2 = page.formats(text_only()).await.unwrap_err();
        assert_eq!(err2.code(), ErrorCode::VALUE_INVALID, "{err2}");

        // 3. Non-Goodfetch BoxError becomes extract_handler_failed with handler & BoxError details.
        let err3 = page.formats(text_only()).await.unwrap_err();
        assert_eq!(err3.code(), ErrorCode::EXTRACT_HANDLER_FAILED, "{err3}");
        let details3: ExtractHandlerFailedDetails =
            err3.details().expect("extract_handler_failed details");
        assert_eq!(details3.handler.as_deref(), Some("my_ext"));
        assert_eq!(details3.exception_type.as_deref(), Some("BoxError"));
        assert_eq!(
            details3.exception_message.as_deref(),
            Some("rust extractor boom")
        );

        // 4. Past timeout.plugin -> deadline_exceeded and engine sends $/cancel.
        let err4 = page.formats(text_only()).await.unwrap_err();
        assert_eq!(err4.code(), ErrorCode::DEADLINE_EXCEEDED, "{err4}");

        let report = run.finish().await.unwrap();
        collie.close().await.unwrap();
        assert_unconfined_report_and_provenance(&env, &run_id, &report);

        handler_task.await.unwrap()
    });

    provider.shutdown().unwrap();
    let spans: Vec<SpanData> = received.try_iter().collect();
    assert!(cancel_resolved, "HandlerCall::cancelled() must resolve");
    assert_eq!(saw_handler_name.as_deref(), Some("my_ext"));
    assert!(trace_nested);
    let program_span = spans
        .iter()
        .find(|s| s.name == "program_formats")
        .expect("expected program_formats span in exported spans");
    let child_span = spans
        .iter()
        .find(|s| s.name == "sdk_handler_child")
        .expect("expected sdk_handler_child span in exported spans");
    assert_eq!(
        child_span.span_context.trace_id(),
        program_span.span_context.trace_id(),
        "SDK handler child span must inherit the calling program span's trace_id"
    );
}

/// Minimal executor-free `block_on` backed only by `std::thread::Thread::unpark`
/// (no Tokio runtime on the calling thread), proving the Rust async API
/// spawns no task of its own (ADR 0081).
fn block_on_without_executor<F: std::future::Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::Thread;

    struct ThreadWaker(Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// `Collie::extract_requests(name)` returns an `EventStream<HandlerCall>`:
/// - receives calls for the declared name;
/// - refuses undeclared names and a second stream on the same name with `setting_invalid`;
/// - a call dropped unanswered fails `page.formats` with `extractor_unavailable` (retryable);
/// - dropping the stream mid-Run holds no call open (subsequent call fails promptly with `extractor_unavailable`).
///
/// Covers: `story:7-74`, `error:setting_invalid`, `error:extractor_unavailable`
#[test]
fn rust_extractor_requests_event_stream_and_drop_unavailable() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground_toml(&proving_ground));
    let cache = browser_cache(&env).unwrap();
    let product_url = proving_ground.url("extraction.test", "/markdown/mixed/product");

    let mut env_map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    env_map.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        cache.as_os_str().to_owned(),
    );

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .environment(env_map)
                .extractor("stream_ext"),
        )
        .await
        .unwrap();

        // Undeclared name -> setting_invalid.
        let undeclared = collie.extract_requests("not_declared").unwrap_err();
        assert_eq!(
            undeclared.code(),
            ErrorCode::SETTING_INVALID,
            "{undeclared}"
        );

        let mut stream = collie.extract_requests("stream_ext").unwrap();
        // Second stream on same name -> setting_invalid.
        let duplicate = collie.extract_requests("stream_ext").unwrap_err();
        assert_eq!(duplicate.code(), ErrorCode::SETTING_INVALID, "{duplicate}");

        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&product_url).await.unwrap();

        let text_only = || FormatsRequest {
            text: Some(Asked),
            ..Default::default()
        };

        // 1. Drive call + EventStream concurrently on the same task (no spawn needed).
        let (formats, ()) = tokio::join!(page.formats(text_only()), async {
            let call = stream.next().await.unwrap().unwrap();
            call.answer(ExtractContentResult {
                title: Some("Streamed".to_owned()),
                text: "Streamed text".to_owned(),
                markdown: "Streamed text".to_owned(),
                metadata: BTreeMap::new(),
            })
            .unwrap();
        });
        assert_eq!(formats.unwrap().text.as_deref(), Some("Streamed text"));

        // 2. Call dropped unanswered -> extractor_unavailable (retryable).
        let (err_dropped, ()) = tokio::join!(page.formats(text_only()), async {
            let call = stream.next().await.unwrap().unwrap();
            drop(call);
        });
        let err_dropped = err_dropped.unwrap_err();
        assert_eq!(
            err_dropped.code(),
            ErrorCode::EXTRACTOR_UNAVAILABLE,
            "{err_dropped}"
        );
        assert!(
            err_dropped.retryable(),
            "extractor_unavailable must be retryable"
        );

        // 3. Stream dropped mid-Run -> next call fails immediately with extractor_unavailable (none held open).
        drop(stream);
        let err_after_drop = page.formats(text_only()).await.unwrap_err();
        assert_eq!(
            err_after_drop.code(),
            ErrorCode::EXTRACTOR_UNAVAILABLE,
            "{err_after_drop}"
        );
        assert!(err_after_drop.retryable());

        run.finish().await.unwrap();
        collie.close().await.unwrap();
    });
}

/// The Rust async handler API spawns no task of its own: connecting, opening
/// `extract_requests`, running, and closing all complete on a bare
/// `std::thread` with no Tokio runtime entered (the executor-free check).
///
/// Covers: `story:7-74`, `setting:browser.backend`, `setting:challenge.solver`, `setting:search.provider`
#[test]
fn rust_handler_event_stream_is_executor_free() {
    let env = TestEnv::new();
    let options = env_options(&env)
        .browser_backend("exec_free_browser")
        .challenge_solver("exec_free_challenge")
        .code_source("exec_free_code")
        .decision_provider("exec_free_decision")
        .extractor("exec_free_ext")
        .model_provider("exec_free_model")
        .notification_channel("exec_free_notif")
        .proxy_provider("exec_free_proxy")
        .search_provider("exec_free_search")
        .secret_provider("exec_free_secret");

    let handle = std::thread::spawn(move || {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test must run outside any Tokio runtime"
        );
        block_on_without_executor(async move {
            let collie = Collie::connect(options).await.unwrap();
            let explained = collie
                .explain_settings()
                .keys([
                    "content.extractor",
                    "proxy.provider",
                    "browser.backend",
                    "challenge.solver",
                    "search.provider",
                ])
                .await
                .unwrap();
            for key in [
                "content.extractor",
                "proxy.provider",
                "browser.backend",
                "challenge.solver",
                "search.provider",
            ] {
                let row = explained
                    .settings
                    .iter()
                    .find(|row| row.key == key)
                    .unwrap_or_else(|| panic!("missing explain row for {key}"));
                assert_eq!(
                    row.origin,
                    Some(goodfetch_collie::RunOrigin::Registered),
                    "expected Registered origin for {key}: {row:?}"
                );
            }
            let _browser = collie.browser_requests("exec_free_browser").unwrap();
            let _challenge = collie.challenge_requests("exec_free_challenge").unwrap();
            let _code = collie.code_requests("exec_free_code").unwrap();
            let _decision = collie.decision_requests("exec_free_decision").unwrap();
            let mut ext = collie.extract_requests("exec_free_ext").unwrap();
            let _model = collie.model_requests("exec_free_model").unwrap();
            let _notif = collie.notification_requests("exec_free_notif").unwrap();
            let _proxy = collie.proxy_requests("exec_free_proxy").unwrap();
            let _search = collie.search_requests("exec_free_search").unwrap();
            let _secret = collie.secret_provider_requests("exec_free_secret").unwrap();
            let run = collie.start().await.unwrap();
            run.finish().await.unwrap();
            collie.close().await.unwrap();
            assert!(
                ext.next().await.is_none(),
                "closing connection ends the handler EventStream cleanly"
            );
        });
    });
    handle.join().unwrap();
}

fn assert_proxy_provider_row(
    explained: &goodfetch_protocol::settings::SettingsExplanation,
    expected_value: &str,
    expected_layer: SettingsLayer,
    expected_origin: Option<RunOrigin>,
    expected_locked_by: Option<SettingsLayer>,
) {
    let row = explained
        .settings
        .iter()
        .find(|row| row.key == "proxy.provider")
        .expect("missing explain row for proxy.provider");
    assert_eq!(row.value, json!(expected_value));
    assert_eq!(row.layer, expected_layer);
    assert_eq!(row.origin, expected_origin);
    assert_eq!(row.locked_by, expected_locked_by);
}

/// A Rust Proxy provider SDK handler (`ConnectOptions::proxy_provider` +
/// `collie.proxy_requests`) becomes `proxy.provider`'s value with the
/// `registered` origin, answers `proxy.acquire` with `server`, `username`
/// and `password` pointing at the Proving ground's authenticated forward
/// proxy, and the Session's navigation succeeds through that proxy rather
/// than leaving from the host's own address (ADRs 0021, 0104 and 0129;
/// issue 1354).
///
/// Covers: `story:8-91`, `plugin-kind:proxy`
#[test]
fn rust_proxy_provider_sdk_handler_answers_proving_ground_proxy_with_credentials() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground_toml(&proving_ground));
    let cache = browser_cache(&env).unwrap();
    let credentials = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .clone();
    let proxy_addr = proving_ground.description().fixtures.proxies["datacenter"].clone();
    let proxy_server = format!("http://{proxy_addr}");
    let target_url = proving_ground.url("scope.test", "/storage?mark=sdk-proxy-1354");

    let mut env_map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    env_map.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        cache.as_os_str().to_owned(),
    );

    let (seen_session_id, status, report) = real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .environment(env_map)
                .proxy_provider("sdk_proxy"),
        )
        .await
        .unwrap();
        let conn_explained = collie
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &conn_explained,
            "sdk_proxy",
            SettingsLayer::Run,
            Some(RunOrigin::Registered),
            None,
        );

        let mut proxy_stream = collie.proxy_requests("sdk_proxy").unwrap();
        let run = collie.start().await.unwrap();
        let run_explained = run
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &run_explained,
            "sdk_proxy",
            SettingsLayer::Run,
            Some(RunOrigin::Registered),
            None,
        );

        let (page_res, seen_session_id) = tokio::join!(run.new_page(), async {
            let call = proxy_stream.next().await.unwrap().unwrap();
            let session_id = call.request().session_id.clone();
            call.answer(goodfetch_protocol::plugin::kinds::ProxyAcquireResult {
                server: proxy_server.clone(),
                username: Some(credentials.username.clone()),
                password: Some(credentials.password.clone()),
            })
            .unwrap();
            session_id
        });
        let page = page_res.unwrap();
        let response = page.goto(&target_url).await.unwrap().unwrap();
        let status = response.status();
        let report = run.finish().await.unwrap();
        collie.close().await.unwrap();
        (seen_session_id, status, report)
    });

    assert!(
        !seen_session_id.is_empty(),
        "proxy.acquire must carry session_id"
    );
    assert_eq!(status, 200);
    let recorded = report
        .plugins
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|p| p.name == "sdk_proxy")
        .expect("RunReport::plugins must record sdk_proxy");
    assert_eq!(recorded.form, PluginForm::SdkHandler);
    assert_eq!(recorded.confinement, PluginConfinement::Unconfined);

    let relayed = proving_ground.observations().unwrap()["relays"]
        .as_array()
        .unwrap()
        .iter()
        .any(|relay| {
            relay["outcome"] == json!("relayed")
                && relay["proxy"] == json!("datacenter")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains("mark=sdk-proxy-1354"))
        });
    assert!(
        relayed,
        "Proving ground must observe the request relayed through the authenticated datacenter proxy"
    );
}

/// An SDK Proxy provider returning a rejected proxy scheme (`socks4://`) is
/// refused with `proxy_handler_failed` and never leaks its returned `password`
/// unmasked (ADRs 0015, 0021, 0067).
///
/// Covers: `plugin-kind:proxy`, `error:proxy_handler_failed`
#[test]
fn rust_proxy_provider_sdk_handler_rejects_invalid_scheme_and_masks_password() {
    let env = TestEnv::new();
    let canary = "sdk-proxy-socks4-canary-secret-9917";

    let err = real_time_runtime().block_on(async {
        let collie = Collie::connect(env_options(&env).proxy_provider("bad_scheme_proxy"))
            .await
            .unwrap();
        let mut proxy_stream = collie.proxy_requests("bad_scheme_proxy").unwrap();
        let run = collie.start().await.unwrap();

        let (page_res, ()) = tokio::join!(run.new_page(), async {
            let call = proxy_stream.next().await.unwrap().unwrap();
            call.answer(goodfetch_protocol::plugin::kinds::ProxyAcquireResult {
                server: "socks4://proxy.example:1080".to_owned(),
                username: Some("alice".to_owned()),
                password: Some(canary.to_owned()),
            })
            .unwrap();
        });
        let err = page_res.unwrap_err();
        let _ = run.finish().await.unwrap();
        collie.close().await.unwrap();
        err
    });

    assert_eq!(err.code(), ErrorCode::PROXY_HANDLER_FAILED, "{err}");
    let details: goodfetch_protocol::plugin::kinds::ProxyHandlerFailedDetails = err
        .details()
        .expect("proxy_handler_failed must carry typed details");
    assert_eq!(details.handler, "bad_scheme_proxy");
    assert!(!err.message().contains(canary), "canary leaked in message");
    assert!(
        !format!("{details:?}").contains(canary),
        "canary leaked in details"
    );
}

/// An SDK Proxy provider returning an `https://` server URL is accepted by the
/// Session loopback proxy relay, verified against `tls.trusted_cas` (ADR 0042),
/// and relays navigation traffic inside TLS (spec #4615, ticket #4625).
///
/// Covers: `plugin-kind:proxy`, `setting:tls.trusted_cas`
#[test]
fn rust_proxy_provider_sdk_handler_accepts_https_proxy_with_trusted_ca() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let tls_addr: std::net::SocketAddr = proving_ground.description().fixtures.proxies["open_tls"]
        .parse()
        .unwrap();
    let tls_host = "tls-proxy.test";
    let ca_path = proving_ground.description().ca.display().to_string();
    let mut config = proving_ground_toml(&proving_ground);
    let _ = writeln!(config, "[settings.tls.trusted_cas]");
    let _ = writeln!(config, "\"{tls_host}\" = [{}]", json!(ca_path));
    env.user_configuration(&config);

    let cache = browser_cache(&env).unwrap();
    let proxy_server = format!("https://{tls_host}:{}", tls_addr.port());
    let target_url = proving_ground.url("scope.test", "/storage?mark=sdk-https-4625");

    let mut env_map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    env_map.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        cache.as_os_str().to_owned(),
    );

    let status = real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .environment(env_map)
                .proxy_provider("https_proxy"),
        )
        .await
        .unwrap();
        let mut proxy_stream = collie.proxy_requests("https_proxy").unwrap();
        let run = collie.start().await.unwrap();

        let (page_res, ()) = tokio::join!(run.new_page(), async {
            let call = proxy_stream.next().await.unwrap().unwrap();
            call.answer(goodfetch_protocol::plugin::kinds::ProxyAcquireResult {
                server: proxy_server.clone(),
                username: None,
                password: None,
            })
            .unwrap();
        });
        let page = page_res.unwrap();
        let response = page.goto(&target_url).await.unwrap().unwrap();
        let status = response.status();
        let _ = run.finish().await.unwrap();
        collie.close().await.unwrap();
        status
    });

    assert_eq!(status, 200);
    let relayed = proving_ground.observations().unwrap()["relays"]
        .as_array()
        .unwrap()
        .iter()
        .any(|relay| {
            relay["outcome"] == json!("relayed")
                && relay["proxy"] == json!("open_tls")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains("mark=sdk-https-4625"))
        });
    assert!(
        relayed,
        "Proving ground must observe the request relayed through the https:// open_tls proxy"
    );
}

/// A lone Proxy provider registered on `connect()` becomes `proxy.provider`'s
/// value in the `run` layer with the origin `registered`: it beats user
/// configuration, yields to explicit run-layer `settings`, fails `connect()`
/// with `setting_invalid` when two Proxy providers are registered without
/// choosing one, and yields with no refusal to an Operator policy lock
/// (ADR 0104).
///
/// Covers: `story:8-91`
#[test]
fn registered_proxy_provider_becomes_proxy_provider_with_registered_origin_and_precedence() {
    real_time_runtime().block_on(async {
        // 1. Two registered Proxy providers without a choosing key -> setting_invalid.
        let clean_env = TestEnv::new();
        let ambiguous = Collie::connect(
            env_options(&clean_env)
                .proxy_provider("east")
                .proxy_provider("west"),
        )
        .await
        .unwrap_err();
        assert_eq!(ambiguous.code(), ErrorCode::SETTING_INVALID, "{ambiguous}");
        assert!(
            ambiguous
                .fix()
                .is_some_and(|fix| fix.contains("proxy.provider")),
            "ambiguous proxy_provider fix must name proxy.provider: {ambiguous:?}"
        );

        // 2. Registered Proxy provider beats user configuration, and explicit
        //    connect() / run.start() settings replace it.
        let configured_env = TestEnv::new();
        configured_env.user_configuration("proxy.provider = \"bright_data\"\n");

        let collie = Collie::connect(env_options(&configured_env).proxy_provider("corp_pool"))
            .await
            .unwrap();
        let conn_explained = collie
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &conn_explained,
            "corp_pool",
            SettingsLayer::Run,
            Some(RunOrigin::Registered),
            None,
        );

        let overridden_run = collie
            .start()
            .settings(Settings::new().set(proxy::PROVIDER, Some("list".to_owned())))
            .await
            .unwrap();
        let run_explained = overridden_run
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &run_explained,
            "list",
            SettingsLayer::Run,
            Some(RunOrigin::Settings),
            None,
        );
        overridden_run.finish().await.unwrap();
        collie.close().await.unwrap();

        let explicit_connect = Collie::connect(
            env_options(&configured_env)
                .proxy_provider("corp_pool")
                .settings(Settings::new().set(proxy::PROVIDER, Some("bright_data".to_owned()))),
        )
        .await
        .unwrap();
        let explicit_explained = explicit_connect
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &explicit_explained,
            "bright_data",
            SettingsLayer::Run,
            Some(RunOrigin::Settings),
            None,
        );
        explicit_connect.close().await.unwrap();

        // 3. Operator policy lock on proxy.provider wins over `registered` with no refusal.
        let locked_env = TestEnv::new();
        let layout = HomeLayout::of(locked_env.home());
        fs::create_dir_all(layout.per_major()).unwrap();
        fs::write(
            layout.operator_policy(),
            "version = \"0.1\"\n\n[lock.proxy]\nprovider = \"bright_data\"\n",
        )
        .unwrap();

        let locked = Collie::connect(env_options(&locked_env).proxy_provider("corp_pool"))
            .await
            .unwrap();
        let locked_explained = locked
            .explain_settings()
            .keys(["proxy.provider"])
            .await
            .unwrap();
        assert_proxy_provider_row(
            &locked_explained,
            "bright_data",
            SettingsLayer::OperatorPolicy,
            None,
            Some(SettingsLayer::OperatorPolicy),
        );
        locked.close().await.unwrap();
    });
}
