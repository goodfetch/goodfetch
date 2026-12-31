//! Collie's testing kit (ADRs 0069, 0090 and 0105), behind the `test-util`
//! feature, which builds test values alone (ADR 0087): [`TestEngine`], a
//! real engine linked in the test's process, whose connection is a
//! [`Collie`], with the client crate's [`TestEngineOptions`], and its
//! [`FakeError`], which builds `Error::fake`.
//!
//! ```no_run
//! use goodfetch_collie::testing::{TestEngine, TestEngineOptions};
//!
//! # async fn test() -> Result<(), goodfetch_collie::Error> {
//! let engine = TestEngine::start(TestEngineOptions::new()).await?;
//! engine.connection().start().await?.finish().await?;
//! engine.close().await?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use goodfetch_collie_client::testing::TestEngineParts;
pub use goodfetch_collie_client::testing::{FakeError, ReconciliationAnswer, TestEngineOptions};
use goodfetch_collie_client::{ClientConnection, Error};
use goodfetch_engine::browser_cache::CacheLocation;
use goodfetch_engine::effect::{Reconciliation, reconcile_run_file};
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::deployment_variable;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{
    BROWSERS_PATH_VARIABLE, COLLIE_ENGINE_PATH_VARIABLE, HOME_VARIABLE,
};
use tempfile::TempDir;

use crate::collie::Collie;
use crate::linked::{self, ConnectOptions, EnvironmentSource};

/// Shared temporary-home lifecycle and Effect-reconciliation core backing
/// both Collie's and Foxhound's `TestEngine` facades (ADRs 0087 and 0105).
#[doc(hidden)]
#[derive(Debug)]
pub struct TestEngineCore<C> {
    connection: C,
    home: TempDir,
}

impl<C: AsRef<ClientConnection>> TestEngineCore<C> {
    /// Creates an isolated temporary Goodfetch home, connects via `connect`,
    /// and enables empty-replay-by-default on the opened connection.
    ///
    /// # Errors
    ///
    /// `engine_exited` when the temporary Goodfetch home cannot be created,
    /// or whatever `connect` returns.
    pub async fn start_with<F, Fut>(
        options: TestEngineOptions,
        engine_path_variable: &str,
        connect: F,
    ) -> Result<Self, Error>
    where
        F: FnOnce(ConnectOptions) -> Fut,
        Fut: Future<Output = Result<C, Error>>,
    {
        let home = tempfile::Builder::new()
            .prefix("goodfetch-test-engine-")
            .tempdir()
            .map_err(Error::engine_failed)?;
        let connection = connect(connect_options(
            options.into_parts(),
            home.path(),
            engine_path_variable,
        ))
        .await?;
        connection.as_ref().enable_empty_replay_by_default();
        Ok(Self { connection, home })
    }

    /// The connection to the test engine.
    #[must_use]
    pub const fn connection(&self) -> &C {
        &self.connection
    }

    /// Reconciles an uncertain Effect directly in the temporary home's Run
    /// file on the connection's blocking pool (ADRs 0029 and 0106).
    ///
    /// # Errors
    ///
    /// As [`reconcile_file`].
    pub async fn reconcile(
        &self,
        version: &ProductVersion,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> Result<(), Error> {
        let home = self.home.path().to_path_buf();
        let version = version.clone();
        let run_id = run_id.clone();
        let key = key.to_owned();
        self.connection
            .as_ref()
            .run_blocking_in_test(move || reconcile_file(&home, &version, &run_id, &key, answer))
            .await
    }

    /// Closes the connection via `close`, then removes the temporary Goodfetch
    /// home even if `close` fails.
    ///
    /// # Errors
    ///
    /// Whatever `close` returns.
    pub async fn close_with<F, Fut>(self, close: F) -> Result<(), Error>
    where
        F: FnOnce(C) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        let closed = close(self.connection).await;
        drop(self.home);
        closed
    }
}

/// A real Collie engine for a test, linked in its process: in a temporary
/// Goodfetch home, removed when it closes or drops, with a cleared
/// environment, `egress.offline` on, short durations and no project file
/// unless the test names one. Browsers come from the caller's Browser
/// cache, `GOODFETCH_BROWSERS_PATH`'s or the caller's Goodfetch home's,
/// which a missing browser leaves as it was: `egress.offline` fails its
/// launch with `artifact_unavailable_offline`, whose `fix` names
/// `goodfetch-collie browser install`.
#[derive(Debug)]
pub struct TestEngine {
    core: TestEngineCore<Collie>,
}

impl TestEngine {
    /// Starts a test engine with `options`.
    ///
    /// # Errors
    ///
    /// `engine_exited` when the temporary Goodfetch home cannot be made,
    /// and what [`Collie::connect`] fails with, such as `setting_invalid`
    /// for a project file that is not there.
    pub async fn start(options: TestEngineOptions) -> Result<Self, Error> {
        let core =
            TestEngineCore::start_with(options, COLLIE_ENGINE_PATH_VARIABLE, Collie::connect)
                .await?;
        Ok(Self { core })
    }

    /// The connection to the engine, on which the code under test runs
    /// unchanged.
    #[must_use]
    pub fn connection(&self) -> &Collie {
        self.core.connection()
    }

    /// Stands for a person's answer (`happened` or `did_not_happen`) about an
    /// uncertain Effect keyed by `key` in `run_id` (ADRs 0029 and 0106).
    /// Exists in the testing kit only.
    ///
    /// # Errors
    ///
    /// `run_not_found` when the temporary home holds no Run file for `run_id`,
    /// or `value_invalid` when `key` is not an uncertain Effect of that Run.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe once polled: the SQLite reconciliation runs on the
    /// connection's blocking thread pool and may still commit if the returned
    /// future is dropped. Calling `reconcile` without polling performs no I/O.
    pub async fn reconcile(
        &self,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> Result<(), Error> {
        self.core
            .reconcile(&self.connection().engine().version, run_id, key, answer)
            .await
    }

    /// Closes the connection, then removes the temporary Goodfetch home.
    ///
    /// # Errors
    ///
    /// What [`Collie::close`] fails with; the home is removed even then.
    pub async fn close(self) -> Result<(), Error> {
        self.core
            .close_with(|connection| async move { connection.close().await })
            .await
    }
}

#[doc(hidden)]
#[expect(
    clippy::disallowed_methods,
    reason = "the testing kit reconciles its own temporary home's Run file directly on a blocking thread with wall-clock `SystemTime::now()`, since `TestEngine` holds no test `Clock` handle and exposes no SDK or engine RPC operation (ADR 0106)"
)]
pub fn reconcile_file(
    home: &Path,
    version: &ProductVersion,
    run_id: &RunId,
    key: &str,
    answer: ReconciliationAnswer,
) -> Result<(), Error> {
    let run_file = Home::new(home.to_path_buf())
        .runs(version)
        .join(run_id.as_str())
        .join("run.sqlite");
    if !run_file.exists() {
        return Err(Error::fake(
            ErrorCode::RUN_NOT_FOUND,
            format!("TestEngine.reconcile: no Run file found for Run `{run_id}`"),
        ));
    }
    let reconciliation = match answer {
        ReconciliationAnswer::Happened => Reconciliation::Happened,
        ReconciliationAnswer::DidNotHappen => Reconciliation::DidNotHappen,
    };
    let answered = reconcile_run_file(
        &run_file,
        key,
        reconciliation,
        "test-engine",
        SystemTime::now(),
    )
    .map_err(|error| {
        Error::fake(
            ErrorCode::RUN_STATE_UNAVAILABLE,
            format!("TestEngine.reconcile: failed to update `{run_id}`: {error}"),
        )
    })?;
    if !answered {
        return Err(Error::fake(
            ErrorCode::VALUE_INVALID,
            format!("TestEngine.reconcile: Effect `{key}` in Run `{run_id}` is not uncertain"),
        ));
    }
    Ok(())
}

impl goodfetch_collie_client::testing::TestEngine<Collie> for TestEngine {
    fn connection(&self) -> &Collie {
        Self::connection(self)
    }

    async fn reconcile(
        &self,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> Result<(), Error> {
        Self::reconcile(self, run_id, key, answer).await
    }

    async fn close(self) -> Result<(), Error> {
        Self::close(self).await
    }
}

/// What a Product's test engine connects with: a linked engine in `home`,
/// its environment cleared but for that home, the caller's Browser cache
/// and `engine_path_variable`, read from the test's map or else the
/// process's, the settings `parts` hold and its project file, or none.
#[doc(hidden)]
#[must_use]
pub fn connect_options(
    parts: TestEngineParts,
    home: &Path,
    engine_path_variable: &str,
) -> ConnectOptions {
    let (caller, source) = match parts.env {
        Some(environment) => (environment, EnvironmentSource::Explicit),
        None => (process_environment(), EnvironmentSource::Inherited),
    };
    let options = ConnectOptions::isolated()
        .environment(engine_environment(
            &caller,
            source,
            home,
            engine_path_variable,
        ))
        .settings(parts.settings);
    match parts.project {
        Some(project) => options.project(project),
        None => options.no_project(),
    }
}

/// The process's environment, read once, as `connect()` reads it when no
/// map is given.
#[expect(
    clippy::disallowed_methods,
    reason = "the testing kit, given no environment map, reads the process environment once, as the SDK's connect() does (ADR 0083)"
)]
fn process_environment() -> BTreeMap<OsString, OsString> {
    std::env::vars_os().collect()
}

/// The engine's environment: `GOODFETCH_HOME` naming `home`,
/// `GOODFETCH_BROWSERS_PATH` naming the Browser cache of `caller`, its own
/// variable's or its Goodfetch home's, and `engine_path_variable` as
/// `caller` sets it.
fn engine_environment(
    caller: &BTreeMap<OsString, OsString>,
    source: EnvironmentSource,
    home: &Path,
    engine_path_variable: &str,
) -> BTreeMap<OsString, OsString> {
    let mut environment = BTreeMap::from([(HOME_VARIABLE.into(), home.into())]);
    let browsers_root = deployment_variable(caller, BROWSERS_PATH_VARIABLE)
        .map(PathBuf::from)
        .or_else(|| {
            linked::home_in(caller, source).map(|caller_home| {
                CacheLocation::new(caller_home.root(), None)
                    .root()
                    .to_path_buf()
            })
        });
    if let Some(browsers_root) = browsers_root {
        environment.insert(
            BROWSERS_PATH_VARIABLE.into(),
            browsers_root.into_os_string(),
        );
    }
    if let Some(engine) = deployment_variable(caller, engine_path_variable) {
        environment.insert(engine_path_variable.into(), engine.to_owned());
    }
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn the_engine_reads_its_home_and_the_caller_s_browsers_and_engine_alone() {
        let caller = map(&[
            ("GOODFETCH_HOME", "/caller/home"),
            ("GOODFETCH_COLLIE_ENGINE_PATH", "/opt/goodfetch-collie"),
            ("GOODFETCH_URL", "ws://127.0.0.1:1"),
            ("PATH", "/usr/bin"),
        ]);

        let environment = engine_environment(
            &caller,
            EnvironmentSource::Explicit,
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );

        // The home's cache, joined with the platform's separator.
        let cache = Path::new("/caller/home").join("browsers");
        assert_eq!(
            environment,
            map(&[
                ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
                ("GOODFETCH_COLLIE_ENGINE_PATH", "/opt/goodfetch-collie"),
                ("GOODFETCH_HOME", "/tmp/test-home"),
            ])
        );
    }

    #[test]
    fn the_caller_s_browsers_path_takes_the_place_of_its_home_s_cache() {
        let caller = map(&[
            ("GOODFETCH_HOME", "/caller/home"),
            ("GOODFETCH_BROWSERS_PATH", "/prepared/browsers"),
        ]);

        let environment = engine_environment(
            &caller,
            EnvironmentSource::Explicit,
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );

        assert_eq!(
            environment,
            map(&[
                ("GOODFETCH_BROWSERS_PATH", "/prepared/browsers"),
                ("GOODFETCH_HOME", "/tmp/test-home"),
            ])
        );
    }

    #[test]
    fn explicit_browsers_path_without_caller_home_is_preserved_verbatim() {
        let caller = map(&[("GOODFETCH_BROWSERS_PATH", "/prepared/browsers")]);

        let environment = engine_environment(
            &caller,
            EnvironmentSource::Explicit,
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );
        assert_eq!(
            environment,
            map(&[
                ("GOODFETCH_BROWSERS_PATH", "/prepared/browsers"),
                ("GOODFETCH_HOME", "/tmp/test-home"),
            ])
        );

        let options = connect_options(
            TestEngineOptions::new().env(caller).into_parts(),
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );
        assert!(
            format!("{options:?}").contains(BROWSERS_PATH_VARIABLE),
            "explicit TestEngineOptions::env dropped GOODFETCH_BROWSERS_PATH without caller home: {options:?}"
        );
    }

    #[test]
    fn explicit_empty_caller_environment_does_not_leak_host_browsers_path() {
        let empty = BTreeMap::new();
        let environment = engine_environment(
            &empty,
            EnvironmentSource::Explicit,
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );
        assert_eq!(environment, map(&[("GOODFETCH_HOME", "/tmp/test-home")]));

        let options = connect_options(
            TestEngineOptions::new().env(empty).into_parts(),
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );
        assert!(
            !format!("{options:?}").contains(BROWSERS_PATH_VARIABLE),
            "explicit empty TestEngineOptions::env leaked host browsers path: {options:?}"
        );
    }

    #[test]
    fn inherited_caller_environment_falls_back_to_os_data_dir_for_browsers_path() {
        let empty = BTreeMap::new();
        let environment = engine_environment(
            &empty,
            EnvironmentSource::Inherited,
            Path::new("/tmp/test-home"),
            COLLIE_ENGINE_PATH_VARIABLE,
        );

        if let Some(data_dir) = dirs::data_dir() {
            let expected_cache = data_dir.join("goodfetch").join("browsers");
            assert_eq!(
                environment.get(std::ffi::OsStr::new(BROWSERS_PATH_VARIABLE)),
                Some(&expected_cache.into_os_string())
            );

            let options = connect_options(
                TestEngineOptions::new().into_parts(),
                Path::new("/tmp/test-home"),
                COLLIE_ENGINE_PATH_VARIABLE,
            );
            assert!(
                format!("{options:?}").contains(BROWSERS_PATH_VARIABLE),
                "inherited TestEngineOptions lost GOODFETCH_BROWSERS_PATH: {options:?}"
            );
        } else {
            assert_eq!(environment, map(&[("GOODFETCH_HOME", "/tmp/test-home")]));
        }
    }
}
