//! J-053 (Golden scenario 04), "Log in once with a secret, save the identity,
//! reuse it headless, and report an expired login as logged_out", on the
//! `sdk-rust` surface (ADRs 0006, 0015, 0056, 0063, 0075 and 0092; ticket #747).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "Journey test fetches task metadata from Proving ground and inspects Saved identity files on disk"
)]

use std::collections::BTreeMap;

use goodfetch_collie::settings::{Settings, browser, secrets, session};
use goodfetch_collie::{
    Collie, ConnectOptions, EngineChoice, EngineKind, Error, FieldLocator, FieldTransform,
    PageField, ValueField,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::page::LoggedOutDetails;
use goodfetch_protocol::page::recovery::RecoveryStepRecord;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::placeholders::{BoundPlaceholder, PlaceholderSource};
use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    Canaries, Canary, JourneyRun, Output, RuntimeFile, SecretKind, Tool, browser_cache_in_home,
    real_time_runtime, tools,
};
use serde_json::{Value, json};

use crate::canaries::paths_but;

fn regular_files_under(paths: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = paths.to_vec();
    while let Some(path) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            files.push(path);
        } else if meta.file_type().is_dir()
            && let Ok(entries) = std::fs::read_dir(&path)
        {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

const TASK: &str = "login/3";

struct StopsTheDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopsTheDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

fn login_task_account(address: std::net::SocketAddr) -> (String, String, String) {
    let tasks: Value = ureq::get(format!("http://{address}/tasks"))
        .call()
        .expect("Proving ground /tasks responds")
        .body_mut()
        .read_json()
        .expect("Proving ground /tasks is JSON");
    let task = tasks["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|task| task["id"] == TASK)
        .expect("login/3 task is listed");
    let start_url = task["start_url"]
        .as_str()
        .expect("login/3 has start_url")
        .to_owned();
    let username = task["account"]["username"]
        .as_str()
        .expect("login/3 has username")
        .to_owned();
    let password = task["account"]["password"]
        .as_str()
        .expect("login/3 has password")
        .to_owned();
    (start_url, username, password)
}

fn order_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([
        (
            "id".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "article.order".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: Some("data-id".to_owned()),
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
        (
            "item".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "h1.item".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: None,
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
        (
            "total".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "span.total".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: Some("data-total".to_owned()),
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
    ])
}

fn secret_settings() -> Settings {
    let mut placeholders = BTreeMap::new();
    placeholders.insert(
        "account_pw".to_owned(),
        BoundPlaceholder {
            source: PlaceholderSource::Reference {
                reference: SecretReference::parse("env:GF_J053_PASSWORD").unwrap(),
                totp: false,
                form_field: None,
            },
            domains: vec!["login.test".to_owned()],
        },
    );
    placeholders.insert(
        "missing_pw".to_owned(),
        BoundPlaceholder {
            source: PlaceholderSource::Reference {
                reference: SecretReference::parse("env:GF_J053_MISSING_VAR").unwrap(),
                totp: false,
                form_field: None,
            },
            domains: vec!["login.test".to_owned()],
        },
    );
    Settings::new()
        .set(secrets::PLACEHOLDERS, placeholders)
        .set(session::recovery::AGENT, false)
}

fn engine_error_code(error: &Error) -> String {
    error.code().as_str().to_owned()
}

/// Covers: story:5-56, story:5-63, story:5-79, story:5-80, story:5-81, story:5-82, story:5-84, row:CO-13, row:SA-05, row:SA-11
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
fn sdk_rust() {
    let manifest = tools().expect("test tools manifest is set");
    let engine = manifest
        .path(Tool::Collie)
        .expect("collie executable is in test tools manifest");
    let mut run = JourneyRun::start("J-053", "sdk-rust", engine, ResultDocument::journey)
        .expect("J-053's sdk-rust variant starts");
    run.surface_package("goodfetch-collie", env!("CARGO_PKG_VERSION"));

    let proving_ground = run.proving_ground().expect("J-053 has a Proving ground");
    let cache =
        browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.env()
        .user_configuration(&proving_ground.description().reaching());
    let (login_url, username, password) = login_task_account(proving_ground.address());
    let account_url = login_url.replace("/login", "/account");

    let mut canaries = Canaries::new(run.env().seed());
    canaries.add(Canary::known(
        "j053-password",
        SecretKind::TypedPassword,
        &password,
    ));

    // Start Collie's shipped executable as a Daemon with GF_J053_PASSWORD in its environment.
    let started_daemon = run
        .command()
        .env("GF_J053_PASSWORD", &password)
        .args(["daemon", "start", "--json"])
        .output()
        .expect("daemon start runs");
    assert!(
        started_daemon.status.success(),
        "daemon start failed: {started_daemon:?}"
    );
    let mut stop_daemon = run.command();
    stop_daemon.args(["daemon", "stop", "--json"]);
    let _stop = StopsTheDaemon(move || {
        let _ = stop_daemon.output();
    });

    let daemon_runtime =
        RuntimeFile::read(&HomeLayout::of(run.env().home()).daemon_file(DaemonFile::RuntimeFile))
            .expect("started Daemon writes runtime file");

    let env_os = run.env().env_os();
    let runtime = real_time_runtime();
    let collie = runtime.block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env_os),
        )
        .await
        .expect("Rust SDK connects to the started Daemon");
        assert_eq!(collie.engine().kind, EngineKind::Daemon);
        collie
    });

    let mut session_cookie_value = String::new();
    let mut orders: Vec<Value> = Vec::new();
    let mut expired_code = String::new();
    let mut expired_steps: Vec<RecoveryStepRecord> = Vec::new();
    let mut missing_secret_code = String::new();
    let mut closed_pause_code = String::new();
    let mut mismatch_family_code = String::new();
    let mut disk_leaks: Vec<String> = Vec::new();
    let mut pg_leaks: Vec<String> = Vec::new();

    // Shared visible login Run kept open across Steps 1 and 2.
    let mut login_run = None;
    let mut login_session = None;

    run.step(
        "Open a visible Session bound to a Secret placeholder for the seeded login password, fill the login form without exposing the secret value, and finish the person's step via the CLI (`needs-you` / `page.pause_answer`)",
        |_run| {
            runtime.block_on(async {
                let settings = secret_settings().set(browser::HEADLESS, false);
                let started = collie
                    .start()
                    .settings(settings)
                    .await
                    .expect("visible login Run starts");
                let sess = started
                    .new_session()
                    .await
                    .expect("visible Session opens");
                let page = sess.new_page().await.expect("visible page opens");
                page.goto(&login_url).await.expect("login page loads");

                // Failure point 3: missing secret fails typed with `secret_unavailable`.
                let missing = page
                    .locator("input[type=password]")
                    .fill("")
                    .secret("missing_pw")
                    .await
                    .expect_err("missing secret must fail");
                missing_secret_code = engine_error_code(&missing);

                // Fill username and real password via Secret placeholder, then submit.
                page.locator("input[name=username]")
                    .fill(&username)
                    .await
                    .expect("username fills");
                page.locator("input[type=password]")
                    .fill("")
                    .secret("account_pw")
                    .await
                    .expect("secret password fills");
                page.locator("button[type=submit]")
                    .click()
                    .await
                    .expect("login submits");
                page.goto(&account_url)
                    .await
                    .expect("logged-in /account loads");

                // Exercise Human pause + person-surface (`Surface::Cli`) `page.pause_answer` (`done`) on the visible browser.
                let pause_page_id = page.id().0.clone();
                let login_run_id = started.id().as_str().to_owned();
                let endpoint_for_answer = daemon_runtime.endpoint.clone();
                let token_for_answer = daemon_runtime.token.clone();
                let pause_fut = page
                    .pause()
                    .reason("Confirm visible login in J-053")
                    .into_future();
                let answer_fut = tokio::task::spawn_blocking(move || {
                    let mut cli = DaemonClient::opened(
                        &endpoint_for_answer,
                        &Hello::needing(Product::Collie)
                            .surface(Surface::Cli)
                            .token(&token_for_answer),
                    );
                    let ask_cli = |cli: &mut DaemonClient, id: u64, method: &str, params: &Value| {
                        cli.send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "method": method,
                            "params": params,
                        }));
                        loop {
                            let msg = cli.next().expect("Daemon answers CLI client");
                            if msg["id"] == id {
                                return msg;
                            }
                        }
                    };
                    let mut req_id = 1u64;
                    let mut after: Option<Value> = None;
                    loop {
                        let params = match &after {
                            Some(pos) => json!({ "run_id": login_run_id, "after": pos }),
                            None => json!({ "run_id": login_run_id }),
                        };
                        let progress = ask_cli(&mut cli, req_id, "run.progress", &params);
                        req_id += 1;
                        let paused = progress["result"]["pauses"]
                            .as_array()
                            .is_some_and(|pauses| {
                                pauses.iter().any(|p| p["page"] == pause_page_id)
                            });
                        if paused {
                            let answered = ask_cli(
                                &mut cli,
                                req_id,
                                "page.pause_answer",
                                &json!({
                                    "page_id": pause_page_id,
                                    "answer": "done",
                                }),
                            );
                            assert_eq!(
                                answered["result"]["accepted"],
                                json!(true),
                                "CLI pause_answer must be accepted: {answered}"
                            );
                            break;
                        }
                        after = progress["result"].get("position").cloned();
                    }
                });
                let (paused, answered) = tokio::join!(pause_fut, answer_fut);
                answered.expect("CLI pause_answer task succeeds");
                paused.expect("Human pause resolves via page.pause_answer");

                let cookies = sess.cookies().await.expect("cookies readable");
                session_cookie_value = cookies
                    .into_iter()
                    .find(|c| c.name == "session")
                    .map(|c| c.value)
                    .expect("session cookie present after login");

                login_session = Some(sess);
                login_run = Some(started);
            });
        },
    );

    canaries.add(Canary::known(
        "j053-session-cookie",
        SecretKind::SessionCookie,
        &session_cookie_value,
    ));

    run.step(
        "Save the logged-in Session as a named Saved identity (`session.save_identity`) and verify the file on disk is encrypted (no clear-text cookie or password canary)",
        |run| {
            runtime.block_on(async {
                let sess = login_session.take().expect("login Session active");
                let saved_name = sess
                    .save_identity("j053-account")
                    .await
                    .expect("Saved identity saves");
                assert_eq!(saved_name, "j053-account");
                let started = login_run.take().expect("login Run active");
                let _ = started.finish().await.expect("login Run finishes");
            });

            // Failure points 4 & 5: Saved identity SQLite & home files hold zero clear-text cookie or password canary.
            let searched = regular_files_under(&paths_but(run.env().home(), &cache));
            let outputs: Vec<Output<'_>> = searched.iter().map(|p| Output::Path(p)).collect();
            disk_leaks = canaries
                .leaks(&outputs)
                .expect("canary scan on Goodfetch home")
                .into_iter()
                .map(|hit| format!("{:?} ({}) in {}", hit.encoding, hit.canary, hit.output))
                .collect();
        },
    );

    let mut headless_run = None;
    let mut headless_page = None;

    run.step(
        "Start a headless Run using `source: { kind: \"saved_identity\" }` and read the account's orders without logging in again",
        |_run| {
            runtime.block_on(async {
                let settings = secret_settings()
                    .set(browser::HEADLESS, true)
                    .set(session::recovery::HUMAN_PAUSE, false);
                let started = collie
                    .start()
                    .settings(settings)
                    .await
                    .expect("headless Run starts");
                let sess = started
                    .new_session()
                    .source(Some(SessionSource::SavedIdentity {
                        name: "j053-account".to_owned(),
                    }))
                    .await
                    .expect("Saved identity Session opens headless");
                let page = sess.new_page().await.expect("headless page opens");
                page.goto(&account_url)
                    .await
                    .expect("reused Saved identity loads /account without logging in");

                let links_val = page
                    .evaluate("() => Array.from(document.querySelectorAll('a[href^=\"/account/orders/\"]')).map((a) => a.href)")
                    .await
                    .expect("order links evaluate")
                    .expect("order links value present");
                let links: Vec<String> = serde_json::from_value(links_val)
                    .expect("order links are strings");
                assert!(!links.is_empty(), "account page must list orders");

                let fields = order_fields();
                for link in links {
                    page.goto(&link).await.expect("order page loads");
                    let read = page
                        .read(fields.clone())
                        .await
                        .expect("order fields read");
                    orders.push(Value::Object(read.values.clone()));
                }

                headless_page = Some(page);
                headless_run = Some(started);
            });
        },
    );

    run.step(
        "Advance the Proving ground time step so the login expires, navigate to the account page with `session.recovery.human_pause: false`, and observe one typed `logged_out` error listing each recovery ladder step",
        |run| {
            run.proving_ground()
                .expect("J-053 has a Proving ground")
                .set_time_step(1)
                .expect("Proving ground time step advances");

            runtime.block_on(async {
                let page = headless_page.take().expect("headless page active");
                let err = page
                    .goto(&account_url)
                    .await
                    .expect_err("expired login must raise typed logged_out");
                expired_code = engine_error_code(&err);
                if let Some(details) = err.details::<LoggedOutDetails>() {
                    expired_steps = details.steps;
                }
                let started = headless_run.take().expect("headless Run active");
                let _ = started.finish().await.expect("headless Run finishes");
            });
        },
    );

    run.step(
        "Verify the remaining failure points typed: closing the paused window (`call_cancelled`), missing secret (`secret_unavailable`), and importing into a mismatched browser family",
        |run| {
            // Prepare a synthetic Firefox profile directory to test mismatched browser family refusal.
            let ff_profile = run.env().folder().join("firefox-profile");
            std::fs::create_dir_all(&ff_profile).unwrap();
            std::fs::write(ff_profile.join("prefs.js"), "user_pref(\"intl.locale.requested\", \"en-US\");\n").unwrap();
            std::fs::write(ff_profile.join("cookies.sqlite"), b"SQLite format 3\0").unwrap();

            runtime.block_on(async {
                // Failure point 1: closing the paused window raises typed `call_cancelled`.
                let started = collie
                    .start()
                    .settings(Settings::new().set(browser::HEADLESS, true))
                    .await
                    .expect("pause-close Run starts");
                let page = started.new_page().await.expect("page opens");
                page.goto(&login_url).await.expect("page loads");
                let page_for_close = page.clone();
                let close_page_id = page.id().0.clone();
                let close_run_id = started.id().as_str().to_owned();
                let collie_for_check = collie.clone();
                let pause_fut = page.pause().reason("wait before close").into_future();
                let close_fut = async move {
                    let mut after: Option<Value> = None;
                    loop {
                        let params = match &after {
                            Some(pos) => json!({ "run_id": close_run_id, "after": pos }),
                            None => json!({ "run_id": close_run_id }),
                        };
                        let progress = collie_for_check
                            .call("run.progress")
                            .params(params)
                            .await
                            .expect("run.progress answers");
                        if progress["pauses"]
                            .as_array()
                            .is_some_and(|pauses| pauses.iter().any(|p| p["page"] == close_page_id))
                        {
                            break;
                        }
                        after = progress.get("position").cloned();
                    }
                    let _ = page_for_close.close().await;
                };
                let (paused, ()) = tokio::join!(pause_fut, close_fut);
                let pause_err = paused.expect_err("closing paused page must cancel pause");
                closed_pause_code = engine_error_code(&pause_err);

                // Failure point 6: importing a Firefox profile as Chrome fails typed with `profile_directory_browser_mismatch`.
                let mismatch = started
                    .new_session()
                    .source(Some(SessionSource::ProfileDirectory {
                        path: ff_profile.to_string_lossy().into_owned(),
                        browser: BrowserName::Chrome,
                        chromium_profile: None,
                        domains: Vec::new(),
                    }))
                    .await
                    .expect_err("Firefox profile opened as Chrome must fail typed");
                mismatch_family_code = engine_error_code(&mismatch);

                let _ = started.finish().await.expect("pause-close Run finishes");
            });

            // Scan Proving ground observations (request headers/targets/cookies) for password canary leaks.
            let observations = run
                .proving_ground()
                .expect("J-053 has a Proving ground")
                .observations()
                .expect("observations readable");
            let obs_bytes = serde_json::to_vec(&observations).unwrap();
            let mut pw_only = Canaries::new(run.env().seed());
            pw_only.add(Canary::known(
                "j053-password",
                SecretKind::TypedPassword,
                &password,
            ));
            pg_leaks = pw_only
                .leaks(&[Output::Bytes {
                    name: "proving_ground_observations",
                    bytes: &obs_bytes,
                }])
                .expect("canary scan on Proving ground observations")
                .into_iter()
                .map(|hit| format!("{:?} in {}", hit.encoding, hit.output))
                .collect();
        },
    );

    runtime
        .block_on(collie.close())
        .expect("Rust SDK closes cleanly");

    run.expect_task(
        "No request log, engine log, Run trace, or Saved identity file holds the password canary",
        &json!({ "status": "success", "records": orders }),
    );
    run.check(
        "The expired login raises typed `logged_out` naming each recovery step and why it did not recover",
        |_| {
            assert_eq!(expired_code, "logged_out");
            assert_eq!(
                expired_steps.len(),
                5,
                "logged_out must list all 5 recovery ladder steps: {expired_steps:?}"
            );
            for step in &expired_steps {
                assert!(
                    !step.reason.is_empty(),
                    "every step must explain why it did not recover: {step:?}"
                );
            }
        },
    );
    run.check(
        "Every one of the six failure points is reported with its typed Error code",
        |_| {
            assert_eq!(
                closed_pause_code, "call_cancelled",
                "failure point 1 (closed paused window)"
            );
            assert_eq!(
                expired_code, "logged_out",
                "failure point 2 (expired login)"
            );
            assert_eq!(
                missing_secret_code, "secret_unavailable",
                "failure point 3 (missing secret)"
            );
            assert!(
                pg_leaks.is_empty(),
                "failure point 4 (password canary in Proving ground logs): {pg_leaks:?}"
            );
            assert!(
                disk_leaks.is_empty(),
                "failure points 4 & 5 (password canary or clear-text cookie on disk / Saved identity): {disk_leaks:?}"
            );
            assert_eq!(
                mismatch_family_code, "profile_directory_browser_mismatch",
                "failure point 6 (wrong browser family)"
            );
        },
    );

    run.finish()
        .expect("J-053's document is written")
        .assert_proved();
}
