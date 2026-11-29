//! A running Proving ground as the harness reaches it over HTTP: its task
//! list, its pages and its oracle (ADRs 0025 and 0063). It is the one
//! translation point for the Proving ground's HTTP failures (ADR 0127).
//!
//! The local copy serves each page family on its own host name (such as
//! `catalog.test`) and the task list and oracle on any other, all from the
//! one address `serve` reported; every request connects to that address and
//! names the URL's host in its `Host` header, as the `resolve` setting maps
//! a host name to an address (ADR 0059). ureq opens its own sockets, the
//! third-party client exception of ADR 0060.

#[path = "../../../proving-ground/src/interface.rs"]
#[expect(
    dead_code,
    unreachable_pub,
    reason = "the Proving ground's own source, of which the harness reads its routes, its proxies' credentials and the observations' requests"
)]
mod interface;

pub use self::interface::ProxyCredentials;
use self::interface::ROUTES;
pub(crate) use self::interface::{ObservedRequest, ReceivedRequests};
use goodfetch_protocol::journey::TaskId;
use goodfetch_protocol::result_document::{OracleAnswer, ProvingGroundCopy};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// A mutable test-control knob on a running Proving ground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    /// Sets the Proving ground's time step, which its `pacing` pages follow.
    TimeStep(u64),
    /// Turns the `limited` proxy's first-request hold on or off.
    LimitedProxyHold(bool),
}

/// A running Proving ground.
#[derive(Clone, Debug)]
pub struct ProvingGround {
    address: String,
    online: bool,
    agent: ureq::Agent,
}

/// The task list a Proving ground serves (ADR 0063).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TaskList {
    /// The Proving ground's version and seed.
    pub proving_ground: ProvingGroundCopy,
    /// Its tasks.
    pub tasks: Vec<Task>,
}

/// One Proving ground task.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Task {
    /// `<family>/<ordinal>`.
    pub id: TaskId,
    /// Its page family.
    pub family: String,
    /// What the task asks, such as `crawl` or `extract`.
    pub kind: String,
    /// The URL a tool starts from, with the port `serve` bound.
    pub start_url: String,
    /// What the task asks, in words.
    pub description: String,
    /// Its digest, which ignores the port.
    pub digest: String,
    /// The account it logs in with, when it has one.
    #[serde(default)]
    pub account: Option<TaskAccount>,
}

/// The account a task logs in with.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TaskAccount {
    /// Its username.
    pub username: String,
    /// Its password.
    pub password: String,
}

/// The network fixtures a local copy serves beside its pages, as far as the
/// harness reaches them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct NetworkFixtures {
    /// Each forward proxy's address (`host:port`), by name: `open`,
    /// `refusing_tunnels`, `down`, `socks5` and one per proxy kind.
    pub(crate) proxies: std::collections::BTreeMap<String, String>,
    /// The credentials its proxies that ask for them take, when it serves
    /// any.
    #[serde(default)]
    pub(crate) proxy_credentials: Option<ProxyCredentials>,
}

/// A Secret canary the Proving ground planted (ADR 0067): its value, the
/// task whose login flow uses it, and the account that logs in there.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct PlantedCanary {
    /// Its ID among the Proving ground's plants.
    pub(crate) id: String,
    /// The task of its login flow, such as `canaries/3`.
    pub(crate) task: String,
    /// The fake secret.
    pub(crate) value: String,
    /// The account its flow logs in with, when it has one.
    #[serde(default)]
    pub(crate) account: Option<CanaryAccount>,
}

/// The account a canary's login flow logs in with.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct CanaryAccount {
    /// Its username.
    pub(crate) username: String,
    /// Its password.
    pub(crate) password: String,
}

/// A result submitted to the oracle: the task, the status the tool reported
/// and the Records it found, each in the task's family's own shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Submission<'a, R> {
    /// The task.
    pub task: &'a TaskId,
    /// The tool's status: `success`, `needs-review` or `failure`.
    pub status: &'a str,
    /// The Records.
    pub records: &'a [R],
}

impl ProvingGround {
    /// The local copy `serve` reported at `address` (`host:port`).
    pub fn local(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            online: false,
            agent: build_agent(),
        }
    }

    /// Whether it is the online copy, whose results report and never block
    /// a release; the local copy is not.
    pub fn is_online(&self) -> bool {
        self.online
    }

    /// The Proving ground's `(ip, port, network_fixtures)` for setting up a
    /// suite's [`Site`](crate::protocol::cases::Site).
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached, answers another status
    /// than 200 or 404, or serves no JSON.
    pub(crate) fn site_bootstrap(
        &self,
    ) -> Result<(String, String, Option<NetworkFixtures>), ProvingGroundError> {
        let fixtures = self.get_optional_json("/network-fixtures")?;
        let (ip, port) = split_address(&self.address);
        Ok((ip, port, fixtures))
    }

    /// The task list.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached, answers another status
    /// than 200 or serves no task list.
    pub fn task_list(&self) -> Result<TaskList, ProvingGroundError> {
        self.get_json(ROUTES.tasks)
    }

    /// A page's body, for a URL on one of the Proving ground's host names.
    ///
    /// # Errors
    ///
    /// When the URL is not an `http` URL, or the page cannot be fetched or
    /// answers another status than 200.
    pub fn page(&self, url: &str) -> Result<String, ProvingGroundError> {
        let (host, path) = split_http_url(url)?;
        let response = self.agent.get(self.url(path)).header("host", host).call();
        Self::answer(url, response)
    }

    /// Its own observations (`GET /observations`): every request its page
    /// hosts received and what their pages' scripts reported. When `fresh`
    /// is true, opens a fresh HTTP client so the server records a current
    /// accepted-connection timestamp.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached, answers another status
    /// than 200 or serves no JSON.
    pub(crate) fn observations(
        &self,
        fresh: bool,
    ) -> Result<serde_json::Value, ProvingGroundError> {
        if fresh {
            Self::local(&self.address).get_json(ROUTES.observations)
        } else {
            self.get_json(ROUTES.observations)
        }
    }

    /// Its seed's certificate authority as PEM (`GET
    /// /certificate-authority`), which signs every host name's leaf: a
    /// client that trusts it reaches the host names over TLS.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached or answers another status
    /// than 200.
    pub(crate) fn certificate_authority(&self) -> Result<String, ProvingGroundError> {
        self.get_text("/certificate-authority")
    }

    /// The requests of its [`observations`](Self::observations).
    ///
    /// # Errors
    ///
    /// As [`observations`](Self::observations), and when they hold no list
    /// of requests the Proving ground's format describes.
    pub(crate) fn received_requests(&self) -> Result<ReceivedRequests, ProvingGroundError> {
        let observations = self.observations(false)?;
        ReceivedRequests::read(&observations).map_err(|source| ProvingGroundError::Unreadable {
            url: self.url(ROUTES.observations),
            source,
        })
    }

    /// Applies a test-control [`Control`] on the Proving ground.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached or refuses the control.
    pub(crate) fn apply(&self, control: Control) -> Result<(), ProvingGroundError> {
        match control {
            Control::TimeStep(step) => {
                self.put_json(ROUTES.time_step, &serde_json::json!({ "step": step }))
            }
            Control::LimitedProxyHold(held) => {
                self.put_json("/limited-proxy-hold", &serde_json::json!({ "held": held }))
            }
        }
    }

    /// Plants a Secret canary of `kind`, such as `session_cookie`, through
    /// its login flow (`POST /canaries`, ADR 0067): the Proving ground draws
    /// the value and records every request that carries it.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached, refuses the kind or
    /// answers no plant.
    pub(crate) fn plant_canary(&self, kind: &str) -> Result<PlantedCanary, ProvingGroundError> {
        self.post_json("/canaries", &serde_json::json!({ "kind": kind }))
    }

    /// The oracle's answer for a submitted result.
    ///
    /// # Errors
    ///
    /// When the oracle cannot be reached, refuses the submission (an
    /// unknown task, a malformed result) or gives no answer.
    pub fn judge<R: Serialize>(
        &self,
        submission: &Submission<'_, R>,
    ) -> Result<OracleAnswer, ProvingGroundError> {
        self.post_json(ROUTES.oracle, submission)
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    fn get_text(&self, path: &str) -> Result<String, ProvingGroundError> {
        let url = self.url(path);
        Self::answer(&url, self.agent.get(&url).call())
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ProvingGroundError> {
        let url = self.url(path);
        let body = Self::answer(&url, self.agent.get(&url).call())?;
        Self::parse_json(&url, &body)
    }

    fn get_optional_json<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Option<T>, ProvingGroundError> {
        let url = self.url(path);
        let body = match Self::answer(&url, self.agent.get(&url).call()) {
            Ok(body) => body,
            Err(ProvingGroundError::Status { status: 404, .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        Self::parse_json(&url, &body).map(Some)
    }

    fn put_json<B: Serialize>(&self, path: &str, body: &B) -> Result<(), ProvingGroundError> {
        let url = self.url(path);
        Self::answer(&url, self.agent.put(&url).send_json(body)).map(drop)
    }

    fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ProvingGroundError> {
        let url = self.url(path);
        let response = Self::answer(&url, self.agent.post(&url).send_json(body))?;
        Self::parse_json(&url, &response)
    }

    fn parse_json<T: DeserializeOwned>(url: &str, body: &str) -> Result<T, ProvingGroundError> {
        serde_json::from_str(body).map_err(|source| ProvingGroundError::Unreadable {
            url: url.to_owned(),
            source,
        })
    }

    fn answer(
        url: &str,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<String, ProvingGroundError> {
        let mut response = response.map_err(|source| unreachable(url, source))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(ProvingGroundError::Status {
                url: url.to_owned(),
                status,
            });
        }
        response
            .body_mut()
            .read_to_string()
            .map_err(|source| unreachable(url, source))
    }
}

/// Builds the HTTP client used to reach a Proving ground.
fn build_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

/// Wraps a transport or body-read error from `ureq`.
fn unreachable(url: &str, source: ureq::Error) -> ProvingGroundError {
    ProvingGroundError::Unreachable {
        url: url.to_owned(),
        source: Box::new(source),
    }
}

/// Splits a `host:port` (or bracketed `[ipv6]:port`) address into `(ip, port)`.
fn split_address(address: &str) -> (String, String) {
    let ip = address
        .rsplit_once(':')
        .map_or(address, |(ip, _)| ip)
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = address
        .rsplit_once(':')
        .map_or("80", |(_, port)| port)
        .to_owned();
    (ip, port)
}

/// Splits an `http://host[:port]/path` URL into its `(host, path)` parts.
fn split_http_url(url: &str) -> Result<(&str, &str), ProvingGroundError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| ProvingGroundError::NotHttp {
            url: url.to_owned(),
        })?;
    Ok(rest.split_at(rest.find('/').unwrap_or(rest.len())))
}

/// Why the Proving ground gave no usable answer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProvingGroundError {
    /// A URL that is not an `http` one.
    #[error("`{url}` is not an http URL")]
    NotHttp {
        /// The URL.
        url: String,
    },
    /// The request failed before an answer.
    #[error("the Proving ground did not answer {url}: {source}")]
    Unreachable {
        /// The URL.
        url: String,
        /// Why.
        source: Box<ureq::Error>,
    },
    /// It answered another status than 200.
    #[error("the Proving ground answered {url} with status {status}")]
    Status {
        /// The URL.
        url: String,
        /// The status.
        status: u16,
    },
    /// Its answer is not the JSON expected.
    #[error("the Proving ground's answer to {url} cannot be read: {source}")]
    Unreadable {
        /// The URL.
        url: String,
        /// Why.
        source: serde_json::Error,
    },
}
