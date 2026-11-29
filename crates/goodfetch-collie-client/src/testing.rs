//! The testing kit's shared part (ADRs 0069, 0095 and 0105), which each
//! Product's kit re-exports: [`TestEngineOptions`], what a test engine
//! starts with, [`TestEngine`], what every Product's test engine is, and
//! [`FakeError`], which builds the error the engine would answer with.
//! A Product's kit starts the engine, linked in the test's process, in a
//! temporary Goodfetch home with a cleared environment, `egress.offline`
//! and `browser_cache.read_only` on, short durations and no project file
//! unless the test names one; every host its `network.resolve` maps to
//! loopback alone is the only one a Run's requests reach, live.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::error_code::{ErrorCode, ErrorDetails};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::run::RunId;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{Error, catalogued};
use crate::settings::{Settings, browser_cache, egress, network, timeout};

/// How long the test engine's calls wait where the catalog's defaults wait
/// 30 s: a page's actions, navigations, waits and first bytes, and a Run's
/// close, so a test that went wrong fails in seconds. A test's own
/// settings take the place of each.
const SHORT: Duration = Duration::from_secs(5);

/// What a test engine starts with: the settings of its connection, over
/// the kit's own, the environment map it reads the caller's browsers and
/// engine from, and the project file it reads.
#[derive(Clone, Debug, Default)]
pub struct TestEngineOptions {
    settings: Settings,
    env: Option<BTreeMap<OsString, OsString>>,
    project: Option<PathBuf>,
}

impl TestEngineOptions {
    /// The kit's isolations alone: no settings of the test's, the
    /// process's environment, and no project file.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The connection's settings, in place of any given before, over the
    /// kit's: `network.resolve`'s hosts mapped to loopback alone are the
    /// hosts its Runs reach, live, and a key it gives, such as
    /// `timeout.navigation`, takes the place of the kit's.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// The environment map the kit reads `GOODFETCH_HOME`,
    /// `GOODFETCH_BROWSERS_PATH` and its Product's engine-path variable
    /// from, and no other variable, in place of the process's own; the
    /// engine's own environment stays cleared.
    #[must_use]
    pub fn env(mut self, env: BTreeMap<OsString, OsString>) -> Self {
        self.env = Some(env);
        self
    }

    /// Reads the project file `path` (ADR 0083), a relative one from the
    /// working directory, in place of none.
    #[must_use]
    pub fn project(mut self, path: impl Into<PathBuf>) -> Self {
        self.project = Some(path.into());
        self
    }

    /// What a Product's kit starts its engine from: the environment map
    /// given, if any, the project file named, if any, and the connection's
    /// settings, the test's over the kit's.
    #[doc(hidden)]
    #[must_use]
    pub fn into_parts(self) -> TestEngineParts {
        TestEngineParts {
            env: self.env,
            project: self.project,
            settings: isolated(self.settings),
        }
    }
}

/// What [`TestEngineOptions::into_parts`] answers a Product's kit.
#[doc(hidden)]
#[derive(Debug)]
pub struct TestEngineParts {
    /// The environment map the test gave, if any.
    pub env: Option<BTreeMap<OsString, OsString>>,
    /// The project file the test named, if any.
    pub project: Option<PathBuf>,
    /// The connection's settings, the test's over the kit's.
    pub settings: Settings,
}

/// A person's answer about an uncertain Effect on a [`TestEngine`] (ADRs 0029
/// and 0106): exists in the testing kit only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconciliationAnswer {
    /// "It happened": the next start of the Run's ID returns `reconciled`
    /// without running the Effect's body again.
    Happened,
    /// "It did not happen": the entry is dropped and the next declaration runs
    /// the Effect's body again.
    DidNotHappen,
}

/// A test engine of a Product, whose connection `C` is the Product's own
/// connection type: closing it closes the connection, then removes its
/// temporary Goodfetch home, which dropping it removes too.
pub trait TestEngine<C> {
    /// The Product's connection to the engine, on which the code under
    /// test runs unchanged.
    fn connection(&self) -> &C;

    /// Stands for a person's answer (`happened` or `did_not_happen`) about an
    /// uncertain Effect keyed by `key` in `run_id` (ADRs 0029 and 0106).
    ///
    /// # Errors
    ///
    /// `run_not_found` when the temporary home holds no Run file for `run_id`,
    /// or `value_invalid` when `key` is not an uncertain Effect of that Run.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe once polled: the reconciliation write may still commit
    /// if the returned future is dropped.
    fn reconcile(
        &self,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Closes the connection, then removes the temporary Goodfetch home.
    ///
    /// # Errors
    ///
    /// What closing the connection fails with; the home is removed even
    /// then.
    fn close(self) -> impl Future<Output = Result<(), Error>> + Send
    where
        Self: Sized;
}

/// An error a program's own tests build (ADR 0105): each Product's kit
/// re-exports it behind its crate's `test-util` feature, which builds test
/// values alone, never a capability (ADR 0087).
pub trait FakeError: Sized {
    /// The error the engine would answer a call with, of `code` and
    /// `message`: its group and retryable flag are those the catalog gives
    /// the code, either Product's, and a code neither Product knows, as a
    /// newer engine's, is `internal` and not retryable.
    ///
    /// ```
    /// use goodfetch_collie_client::testing::FakeError;
    /// use goodfetch_collie_client::{Error, ErrorCode};
    /// use goodfetch_protocol::catalog::ErrorGroup;
    ///
    /// let error = Error::fake(ErrorCode::NAVIGATION_FAILED, "the page never loaded");
    /// assert_eq!((error.group(), error.retryable()), (ErrorGroup::Page, true));
    /// ```
    #[must_use]
    fn fake(code: ErrorCode, message: impl Into<String>) -> Self;

    /// The error the engine would answer a call with, of `code` and
    /// `message`, carrying `details` as its typed details (ADR 0105).
    #[must_use]
    fn fake_with_details<D: ErrorDetails + Serialize>(
        code: ErrorCode,
        message: impl Into<String>,
        details: &D,
    ) -> Self;
}

impl FakeError for Error {
    fn fake(code: ErrorCode, message: impl Into<String>) -> Self {
        let (group, retryable) = catalogued(code).unwrap_or((ErrorGroup::Internal, false));
        Self::answered(ErrorObject {
            code: group.json_rpc_class(),
            message: message.into(),
            data: ErrorData {
                code: code.as_str().to_owned(),
                retryable,
                details: Map::new(),
            },
        })
    }

    fn fake_with_details<D: ErrorDetails + Serialize>(
        code: ErrorCode,
        message: impl Into<String>,
        details: &D,
    ) -> Self {
        let (group, retryable) = catalogued(code).unwrap_or((ErrorGroup::Internal, false));
        let details = match serde_json::to_value(details) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        Self::answered(ErrorObject {
            code: group.json_rpc_class(),
            message: message.into(),
            data: ErrorData {
                code: code.as_str().to_owned(),
                retryable,
                details,
            },
        })
    }
}

/// `settings` over the kit's isolations: `egress.offline` on, the hosts
/// `network.resolve` maps to loopback alone as the only hosts allowed and
/// the private hosts a page may reach, `browser_cache.read_only` on, so
/// the caller's Browser cache is left as the test found it (issue 3458),
/// and the short durations.
fn isolated(settings: Settings) -> Settings {
    let loopback = loopback_hosts(settings.given(network::RESOLVE.name()));
    settings
        .or_set(browser_cache::READ_ONLY, true)
        .or_set(egress::OFFLINE, true)
        .or_set(egress::ALLOWED_DOMAINS, loopback.clone())
        .or_set(egress::PRIVATE_RANGES, loopback)
        .or_set(timeout::ACTION, SHORT)
        .or_set(timeout::NAVIGATION, SHORT)
        .or_set(timeout::WAIT, SHORT)
        .or_set(timeout::FIRST_BYTE, SHORT)
        .or_set(timeout::CLOSE, SHORT)
}

/// The hosts `resolve`, `network.resolve`'s value, maps to addresses that
/// are all loopback.
fn loopback_hosts(resolve: Option<&Value>) -> Vec<String> {
    let Some(Value::Object(hosts)) = resolve else {
        return Vec::new();
    };
    hosts
        .iter()
        .filter(|(_, addresses)| {
            addresses.as_array().is_some_and(|addresses| {
                !addresses.is_empty()
                    && addresses.iter().all(|address| {
                        address
                            .as_str()
                            .and_then(|address| address.parse::<IpAddr>().ok())
                            .is_some_and(|address| address.to_canonical().is_loopback())
                    })
            })
        })
        .map(|(host, _)| host.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;
    use crate::settings::Settings;

    /// The connection's settings `options` gives, as `hello` carries them.
    fn wire(options: TestEngineOptions) -> Value {
        Value::Object(
            options
                .into_parts()
                .settings
                .within(goodfetch_protocol::catalog::SettingScope::Connection)
                .unwrap(),
        )
    }

    #[test]
    fn only_the_hosts_resolve_maps_to_loopback_are_allowed_and_reached() {
        let resolve = BTreeMap::from([
            ("app.test".to_owned(), vec!["127.0.0.1".to_owned()]),
            ("api.test".to_owned(), vec!["::1".to_owned()]),
            (
                "mixed.test".to_owned(),
                vec!["127.0.0.1".to_owned(), "192.0.2.1".to_owned()],
            ),
            ("public.test".to_owned(), vec!["192.0.2.7".to_owned()]),
        ]);
        let settings = Settings::new().set(network::RESOLVE, resolve);

        let wire = wire(TestEngineOptions::new().settings(settings));

        assert_eq!(wire["egress"]["offline"], json!(true));
        assert_eq!(
            wire["egress"]["allowed_domains"],
            json!(["api.test", "app.test"])
        );
        assert_eq!(
            wire["egress"]["private_ranges"],
            json!(["api.test", "app.test"])
        );
    }

    #[test]
    fn with_no_resolve_no_host_is_allowed_and_the_durations_are_short() {
        let wire = wire(TestEngineOptions::new());

        assert_eq!(wire["browser_cache"]["read_only"], json!(true));
        assert_eq!(wire["egress"]["allowed_domains"], json!([]));
        assert_eq!(wire["egress"]["private_ranges"], json!([]));
        for key in ["action", "navigation", "wait", "first_byte", "close"] {
            assert_eq!(wire["timeout"][key], json!(5_000), "{key}");
        }
    }

    #[test]
    fn a_test_s_own_setting_takes_the_place_of_the_kit_s() {
        let settings = Settings::new()
            .set(egress::OFFLINE, false)
            .set(egress::ALLOWED_DOMAINS, vec!["*".to_owned()])
            .set(timeout::NAVIGATION, Duration::from_secs(60))
            .set(browser_cache::READ_ONLY, false);

        let wire = wire(TestEngineOptions::new().settings(settings));

        assert_eq!(wire["browser_cache"]["read_only"], json!(false));
        assert_eq!(wire["egress"]["offline"], json!(false));
        assert_eq!(wire["egress"]["allowed_domains"], json!(["*"]));
        assert_eq!(wire["timeout"]["navigation"], json!(60_000));
        assert_eq!(wire["timeout"]["action"], json!(5_000));
    }
}
