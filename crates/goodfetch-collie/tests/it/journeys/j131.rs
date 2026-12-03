//! J-131, "Save, list, export, import and delete a Saved identity without
//! leaking a Secret canary", on the `sdk-rust` surface (ADRs 0056, 0063, 0069,
//! 0078 and 0092; issue 1311). TypeScript's `tests/journeys/J-131.test.ts` and
//! Python's `tests/journeys/test_j131.py` are its twins.
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous Journey test writes the exported age bundle to a temp file and scans the store directory"
)]

use std::fmt::Write as _;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, EngineKind, ErrorCode};
use goodfetch_protocol::page::identity::{IdentityExportParams, IdentityImportParams};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::settings::session_source::{SessionSource, StateFileFormat};
use goodfetch_test_support::{
    Canaries, JourneyRun, Output, ReceivedRequests, SecretKind, Tool, browser_cache_in_home,
    real_time_runtime, tools,
};
use serde_json::json;

const IDENTITY_NAME: &str = "j131-portal";
const REIMPORTED_NAME: &str = "j131-portal-reimported";
const PASSPHRASE_ENV: &str = "J131_EXPORT_PASSPHRASE";
const PASSPHRASE_REF: &str = "env:J131_EXPORT_PASSPHRASE";

/// Stops the Daemon `daemon start` launched when the test ends, whether it
/// passed or not.
struct StopsTheDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopsTheDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

fn observed_cookie<C>(run: &JourneyRun<C>, target: &str) -> Option<String> {
    let observations = run
        .proving_ground()
        .expect("J-131 has a Proving ground")
        .observations()
        .expect("Proving ground observations are readable");
    ReceivedRequests::of(&observations)
        .every()
        .find(|request| request.host == "scope.test" && request.target == target)
        .and_then(|request| {
            request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                .map(|(_, value)| value.clone())
        })
}

/// Covers: story:11-93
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
    let mut run = JourneyRun::start("J-131", "sdk-rust", engine, ResultDocument::journey)
        .expect("J-131's sdk-rust variant starts");
    run.surface_package("goodfetch-collie", env!("CARGO_PKG_VERSION"));

    let proving_ground = run.proving_ground().expect("J-131 has a Proving ground");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.env()
        .user_configuration(&proving_ground.description().reaching());
    let login_url = proving_ground.url("scope.test", "/storage?mark=j131-login");
    let reimported_check_url = proving_ground.url("scope.test", "/?pass=reimported");

    let mut canaries = Canaries::new(run.env().seed());
    let login_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let passphrase_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    let started_daemon = run
        .command()
        .env(PASSPHRASE_ENV, &passphrase_canary)
        .args(["daemon", "start", "--json"])
        .output()
        .expect("daemon start runs");
    assert!(
        started_daemon.status.success(),
        "daemon start failed: {started_daemon:?}"
    );
    let mut stop_daemon = run.command();
    stop_daemon.args(["daemon", "stop", "--json"]);
    let stop_guard = StopsTheDaemon(move || {
        let _ = stop_daemon.output();
    });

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

    let bundle_dir = tempfile::tempdir().expect("tempdir for exported bundle");
    let bundle_path = bundle_dir.path().join("j131-portal.age");

    let mut listed_ok = false;
    let mut exported_age_bundle = false;
    let mut deleted_and_empty = false;
    let mut reimported_cookie_header: Option<String> = None;
    let mut rendered_surfaces = String::new();

    run.step(
        "Log in on the Proving ground with a Secret canary cookie, save the Saved identity, and list it via `identities`",
        |_| {
            runtime.block_on(async {
                let first_run = collie.start().await.expect("first Run starts");
                let session = first_run
                    .new_session()
                    .source(None)
                    .await
                    .expect("fresh Session opens");
                let page = session.new_page().await.expect("login page opens");
                page.goto(&login_url).await.expect("login page loads");
                page.evaluate(
                    "(tok) => { document.cookie = 'j131_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; localStorage.setItem('j131_ls', tok); return true; }",
                )
                .arg(json!(login_canary))
                .await
                .expect("login cookie is set");
                let saved_name = session
                    .save_identity(IDENTITY_NAME)
                    .await
                    .expect("Saved identity is saved");
                assert_eq!(saved_name, IDENTITY_NAME);

                let listed = collie
                    .identities()
                    .list()
                    .await
                    .expect("identities.list succeeds");
                let _ = writeln!(rendered_surfaces, "{listed:?}");
                listed_ok = listed.len() == 1
                    && listed[0].name == IDENTITY_NAME
                    && listed[0].domains.iter().any(|d| d == "scope.test")
                    && listed[0].cookie_count >= 1;
                first_run.finish().await.expect("first Run finishes");
            });
        },
    );

    run.step(
        "Export the Saved identity to an `age`-encrypted bundle with a passphrase Secret reference, delete it, and confirm `identities.list()` is empty",
        |_| {
            runtime.block_on(async {
                let exported = collie
                    .identities()
                    .export(IdentityExportParams {
                        name: IDENTITY_NAME.to_owned(),
                        public_key: None,
                        passphrase: Some(PASSPHRASE_REF.to_owned()),
                    })
                    .await
                    .expect("identities.export succeeds");
                let _ = writeln!(rendered_surfaces, "{exported:?}");
                exported_age_bundle = exported
                    .bundle
                    .starts_with("-----BEGIN AGE ENCRYPTED FILE-----");
                std::fs::write(&bundle_path, &exported.bundle).expect("write exported bundle");

                let deleted = collie
                    .identities()
                    .delete(IDENTITY_NAME)
                    .await
                    .expect("identities.delete succeeds");
                let after_delete = collie
                    .identities()
                    .list()
                    .await
                    .expect("identities.list after delete succeeds");
                let missing_err = collie
                    .identities()
                    .export(IdentityExportParams {
                        name: IDENTITY_NAME.to_owned(),
                        public_key: None,
                        passphrase: Some(PASSPHRASE_REF.to_owned()),
                    })
                    .await
                    .expect_err("exporting a deleted Saved identity returns saved_identity_not_found");
                assert_eq!(missing_err.code(), ErrorCode::SAVED_IDENTITY_NOT_FOUND);
                let _ = writeln!(rendered_surfaces, "{missing_err:?}");
                deleted_and_empty = deleted.deleted && after_delete.is_empty();
            });
        },
    );

    run.step(
        "Import the `age`-encrypted bundle back into `identities`, open a Session from it on the Proving ground, and check that no Secret canary leaked",
        |run| {
            runtime.block_on(async {
                let imported = collie
                    .identities()
                    .import(IdentityImportParams {
                        name: REIMPORTED_NAME.to_owned(),
                        source: SessionSource::StateFile {
                            path: Some(bundle_path.display().to_string()),
                            upload: None,
                            format: Some(StateFileFormat::SessionExport),
                            key: Some(PASSPHRASE_REF.to_owned()),
                            domains: None,
                        },
                        access_mode: None,
                        locale: None,
                        timezone_id: None,
                        proxy_server: None,
                        proxy_country: None,
                        proxy_kind: None,
                    })
                    .await
                    .expect("identities.import succeeds");
                assert_eq!(imported.name, REIMPORTED_NAME);
                let _ = writeln!(rendered_surfaces, "{imported:?}");

                let second_run = collie.start().await.expect("second Run starts");
                let saved_session = second_run
                    .new_session()
                    .source(Some(SessionSource::SavedIdentity {
                        name: REIMPORTED_NAME.to_owned(),
                    }))
                    .await
                    .expect("re-imported Saved identity Session opens");
                let page = saved_session
                    .new_page()
                    .await
                    .expect("re-imported page opens");
                page.goto(&reimported_check_url)
                    .await
                    .expect("re-imported page loads");
                second_run.finish().await.expect("second Run finishes");
                collie.close().await.expect("Connection closes cleanly");
            });
            reimported_cookie_header = observed_cookie(run, "/?pass=reimported");
        },
    );

    // Drop the client and runtime before stopping the Daemon so the Daemon
    // drains immediately and flushes every file to disk before the canary scan.
    drop(collie);
    drop(runtime);
    drop(stop_guard);

    let home_dir = run.env().home().to_path_buf();
    let bundle_text = std::fs::read_to_string(&bundle_path).unwrap_or_default();

    run.check(
        "The Saved identity is listed with its metadata, exported as an `age`-encrypted bundle (never clear-text `storageState`), deleted cleanly, and re-imported with its login cookie intact",
        |_| {
            assert!(listed_ok, "expected Saved identity metadata in list()");
            assert!(exported_age_bundle, "expected age-encrypted bundle");
            assert!(
                deleted_and_empty,
                "expected delete() to clear Saved identities store"
            );
            assert!(
                reimported_cookie_header
                    .as_deref()
                    .is_some_and(|cookie| cookie.contains(&login_canary)),
                "expected re-imported Saved identity Session to send login cookie, got {reimported_cookie_header:?}"
            );
        },
    );

    run.check(
        "No Secret canary appears in the saved identity store, exported bundle, representations, errors or logs",
        |_| {
            // Skip `home/browsers` (the 500+ MB Chrome and executable binaries
            // cached by `browser_cache_in_home`) so the canary scan checks
            // every data file, SQLite database, WAL, audit log, and log file
            // Goodfetch wrote without hashing multi-hundred-MB binaries.
            let browsers_dir = home_dir.join("browsers");
            let mut files = Vec::new();
            let mut stack = vec![home_dir.clone()];
            while let Some(dir) = stack.pop() {
                if dir == browsers_dir {
                    continue;
                }
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if let Ok(meta) = std::fs::symlink_metadata(&path) {
                            if meta.is_dir() {
                                stack.push(path);
                            } else if meta.is_file() {
                                files.push(path);
                            }
                        }
                    }
                }
            }
            let outputs: Vec<Output<'_>> = files.iter().map(|p| Output::Path(p)).collect();
            let leaks = canaries.leaks(&outputs).expect("canary scan succeeds");
            assert!(leaks.is_empty(), "Saved identity leaked on disk: {leaks:?}");
            for canary in [&login_canary, &passphrase_canary] {
                assert!(
                    !bundle_text.contains(canary.as_str()),
                    "canary leaked into exported age bundle"
                );
                assert!(
                    !rendered_surfaces.contains(canary.as_str()),
                    "canary leaked into SDK Debug representations or errors"
                );
            }
        },
    );

    run.finish()
        .expect("J-131's document is written")
        .assert_proved();
}
