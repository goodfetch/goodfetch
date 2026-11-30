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

/// A protocol-suite harness operation against a running Proving ground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HarnessCall<'a> {
    /// Returns the `host:port` address the Proving ground serves on.
    Address,
    /// Reads the address parts and optional network fixtures needed to set up
    /// a [`Site`](crate::protocol::cases::Site).
    Bootstrap,
    /// Reads `GET /observations`; when `fresh` is true, opens a fresh HTTP
    /// client so the server records a current accepted-connection timestamp.
    Observations { fresh: bool },
    /// Reads `GET /observations` and parses the requests its page hosts
    /// received.
    ReceivedRequests,
    /// Reads the seed's certificate authority as PEM (`GET
    /// /certificate-authority`), which signs every host name's leaf.
    CertificateAuthority,
    /// Sets the Proving ground's time step (`PUT /time-step`), which its
    /// `pacing` pages follow.
    TimeStep(u64),
    /// Turns the `limited` proxy's first-request hold on or off (`PUT
    /// /limited-proxy-hold`).
    LimitedProxyHold(bool),
    /// Plants a Secret canary of `kind` (`POST /canaries`, ADR 0067): the
    /// Proving ground draws the value and records every request that carries
    /// it.
    PlantCanary(&'a str),
}

/// Static address parts and optional fixture data read when setting up a
/// [`Site`](crate::protocol::cases::Site).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SiteBootstrap {
    /// The Proving ground's IP or host part (unbracketed).
    pub(crate) ip: String,
    /// The Proving ground's port part.
    pub(crate) port: String,
    /// The network fixtures it serves beside its pages, when served.
    pub(crate) fixtures: Option<NetworkFixtures>,
}

/// The Proving ground's answer to a [`HarnessCall`].
pub(crate) enum HarnessAnswer {
    /// Answer to [`HarnessCall::Address`].
    Address(String),
    /// Answer to [`HarnessCall::Bootstrap`].
    Bootstrap(SiteBootstrap),
    /// Answer to [`HarnessCall::Observations`].
    Observations(serde_json::Value),
    /// Answer to [`HarnessCall::ReceivedRequests`].
    ReceivedRequests(ReceivedRequests),
    /// Answer to [`HarnessCall::CertificateAuthority`].
    CertificateAuthority(String),
    /// Answer to [`HarnessCall::TimeStep`] and [`HarnessCall::LimitedProxyHold`].
    Applied,
    /// Answer to [`HarnessCall::PlantCanary`].
    Canary(PlantedCanary),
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
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .build()
                .into(),
        }
    }

    /// Whether it is the online copy, whose results report and never block
    /// a release; the local copy is not.
    pub fn is_online(&self) -> bool {
        self.online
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
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| ProvingGroundError::NotHttp {
                url: url.to_owned(),
            })?;
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let response = self.agent.get(self.url(path)).header("host", host).call();
        Self::answer(url, response)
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

    /// Performs a protocol-suite [`HarnessCall`] against the Proving ground.
    ///
    /// # Errors
    ///
    /// When the Proving ground cannot be reached, answers an unexpected
    /// status or serves unreadable JSON.
    pub(crate) fn harness(
        &self,
        call: HarnessCall<'_>,
    ) -> Result<HarnessAnswer, ProvingGroundError> {
        match call {
            HarnessCall::Address => Ok(HarnessAnswer::Address(self.address.clone())),
            HarnessCall::Bootstrap => {
                let url = self.url("/network-fixtures");
                let fixtures = match Self::answer(&url, self.agent.get(&url).call()) {
                    Ok(body) => Some(Self::parse_json(&url, &body)?),
                    Err(ProvingGroundError::Status { status: 404, .. }) => None,
                    Err(error) => return Err(error),
                };
                let (ip, port) = self
                    .address
                    .rsplit_once(':')
                    .map_or((self.address.as_str(), "80"), |(ip, port)| (ip, port));
                let ip = ip.trim_start_matches('[').trim_end_matches(']').to_owned();
                Ok(HarnessAnswer::Bootstrap(SiteBootstrap {
                    ip,
                    port: port.to_owned(),
                    fixtures,
                }))
            }
            HarnessCall::Observations { fresh } => {
                let value = if fresh {
                    Self::local(&self.address).get_json(ROUTES.observations)?
                } else {
                    self.get_json(ROUTES.observations)?
                };
                Ok(HarnessAnswer::Observations(value))
            }
            HarnessCall::ReceivedRequests => {
                let observations: serde_json::Value = self.get_json(ROUTES.observations)?;
                let requests = ReceivedRequests::read(&observations).map_err(|source| {
                    ProvingGroundError::Unreadable {
                        url: self.url(ROUTES.observations),
                        source,
                    }
                })?;
                Ok(HarnessAnswer::ReceivedRequests(requests))
            }
            HarnessCall::CertificateAuthority => {
                let url = self.url("/certificate-authority");
                let pem = Self::answer(&url, self.agent.get(&url).call())?;
                Ok(HarnessAnswer::CertificateAuthority(pem))
            }
            HarnessCall::TimeStep(step) => {
                self.put_json(ROUTES.time_step, &serde_json::json!({ "step": step }))?;
                Ok(HarnessAnswer::Applied)
            }
            HarnessCall::LimitedProxyHold(held) => {
                self.put_json("/limited-proxy-hold", &serde_json::json!({ "held": held }))?;
                Ok(HarnessAnswer::Applied)
            }
            HarnessCall::PlantCanary(kind) => {
                let canary = self.post_json("/canaries", &serde_json::json!({ "kind": kind }))?;
                Ok(HarnessAnswer::Canary(canary))
            }
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ProvingGroundError> {
        let url = self.url(path);
        let body = Self::answer(&url, self.agent.get(&url).call())?;
        Self::parse_json(&url, &body)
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

/// Wraps a transport or body-read error from `ureq`.
fn unreachable(url: &str, source: ureq::Error) -> ProvingGroundError {
    ProvingGroundError::Unreachable {
        url: url.to_owned(),
        source: Box::new(source),
    }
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
