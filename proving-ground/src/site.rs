//! The state of one Proving ground copy. Its page families ([`routes`])
//! share observations with the harness on the control address, which serves
//! the task list (`GET /tasks`), oracle (`POST /oracle`),
//! time step (`PUT /time-step`), which a task's harness sets and scheduled
//! content and drifting pages follow, the `limited` proxy's hold
//! (`PUT /limited-proxy-hold`), certificate authority
//! (`GET /certificate-authority`), observations (`GET /observations`), the
//! replay proxy's refusals (`GET /replay`), the Fake model's calls
//! (`GET /model-calls`), the solver-service stand-ins' accounts
//! (`POST /solver-accounts`) and calls (`GET /solver-calls`), and the
//! revocation of the portal's sessions (`POST /revoke-sessions`), which a
//! harness asks for while a tool is stopped.

use std::collections::BTreeMap;
use std::sync::Arc;

use hyper::body::Bytes;
use hyper::header::HeaderMap;
use hyper::http::uri::PathAndQuery;
use hyper::{Method, StatusCode, Uri};
use serde::{Deserialize, Serialize};

use crate::access;
use crate::agent;
use crate::browser_builds::BrowserBuilds;
use crate::browser_pages;
use crate::challenges;
use crate::crawl::Families;
use crate::exchange::{Reply, Request};
use crate::hostile;
use crate::interface::{OBSERVATIONS_RESET_ROUTE, ROUTES};
use crate::login::Logins;
use crate::login::canaries::{self, Canaries, Plant};
use crate::model::{self, Answers, FakeModel, Subject, Verbs};
use crate::observation::{self, Observations, Recorded, Report};
use crate::online;
use crate::oracle::{self, Finding, Submission};
use crate::payments::{self, Payments};
use crate::portal::Portal;
use crate::protection;
use crate::replay::{self, Refusals};
use crate::solvers::Solvers;
use crate::task::{Task, TaskList};
use crate::version::VERSION;
use crate::websub::WebSubHub;

mod copy;
mod routes;

pub(crate) use copy::{AllowedResetPeer, CopyState};

/// The site of one `serve`: its seed and the port it bound.
pub(crate) struct Site {
    seed: u64,
    port: u16,
    /// The families' host names: each family's own and each of its tasks'.
    hosts: BTreeMap<String, Option<String>>,
    /// The seed's certificate authority and client certificate.
    pems: Pems,
    observations: Arc<Observations>,
    logins: Logins,
    canaries: Canaries,
    portal: Portal,
    model: FakeModel,
    refusals: Refusals,
    solvers: Solvers,
    /// What the Crawl families saw crawls do.
    crawl: Families,
    /// The files `browser-builds.test` serves.
    builds: BrowserBuilds,
    /// Local copy (with optional allowed reset peer) or online copy's vendors.
    copy: CopyState,
    /// Paid fetches state (local chain, facilitator, payment accounting).
    payments: Payments,
    /// Local `WebSub` hub served under `/websub/` on the control address.
    websub: WebSubHub,
}

/// The Proving ground's time step, as `PUT /time-step` sets it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TimeStep {
    step: u64,
}

/// Whether the `limited` proxy holds the requests it counts, as
/// `PUT /limited-proxy-hold` sets it.
#[derive(Serialize, Deserialize)]
struct LimitedHold {
    held: bool,
}

/// What the site hands a client of the seed's certificates, each as PEM.
pub(crate) struct Pems {
    /// The certificate authority every leaf chains to.
    pub(crate) certificate_authority: String,
    /// The client certificate the hosts that require mutual TLS accept.
    pub(crate) client_certificate: String,
    /// Its private key, PKCS #8.
    pub(crate) client_key: String,
}

impl Site {
    pub(crate) fn new(
        seed: u64,
        port: u16,
        pems: Pems,
        observations: Arc<Observations>,
        builds: BrowserBuilds,
        copy: CopyState,
    ) -> Self {
        Self {
            seed,
            port,
            hosts: Self::hosts(seed),
            pems,
            observations,
            logins: Logins::default(),
            canaries: Canaries::default(),
            portal: Portal::new(seed),
            model: FakeModel::new(seed),
            refusals: Refusals::default(),
            solvers: Solvers::default(),
            crawl: Families::new(),
            builds,
            copy,
            payments: Payments::new(seed),
            websub: WebSubHub::new(),
        }
    }

    /// Returns the local chain and facilitator handles used by the network fixtures.
    pub(crate) fn payment_fixtures(
        &self,
    ) -> (
        crate::payments::chain::Chain,
        crate::payments::facilitator::Facilitator,
    ) {
        (self.payments.chain(), self.payments.facilitator())
    }

    /// Records the bound facilitator URL so x402 `402` challenges advertise it.
    pub(crate) fn set_facilitator_url(&self, url: String) {
        self.payments.set_facilitator_url(url);
    }

    /// Every host name the site serves, in order.
    pub(crate) fn host_names(&self) -> impl Iterator<Item = &str> {
        self.hosts.keys().map(String::as_str)
    }

    /// The seed's certificate authority, as PEM.
    pub(crate) fn certificate_authority(&self) -> &str {
        &self.pems.certificate_authority
    }

    /// Every family's tasks, as this `serve` lists them: the online copy
    /// adds its vendors' challenges.
    fn tasks(&self) -> Vec<Task> {
        let mut tasks = Self::every_task(self.seed, Some(self.port));
        if let Some(online) = self.copy.online() {
            tasks.extend(challenges::tasks(online, Some(self.port)));
        }
        tasks
    }

    /// Answers a request on a host name no page family is served on, such
    /// as the bound address: the landing of a redirect to the Proving
    /// ground's own address, or one of its own paths.
    fn control(&self, request: &Request<'_>) -> Reply {
        if request.method == Method::GET
            && let Some((reply, task_host, report)) = hostile::private_landing(request.path)
        {
            self.observations
                .record(&task_host, Recorded::Report(report));
            return reply;
        }
        match (request.method, request.path) {
            (&Method::GET, path) if path == ROUTES.tasks => Reply::json(
                StatusCode::OK,
                &TaskList::new(VERSION, self.seed, &self.tasks()),
            ),
            (&Method::POST, path) if path == ROUTES.oracle => self.judge(request.body),
            (&Method::PUT, path) if path == ROUTES.time_step => self.set_time_step(request.body),
            (&Method::PUT, "/limited-proxy-hold") => self.set_limited_hold(request.body),
            (&Method::POST, "/canaries") => self.plant(request),
            (&Method::GET, "/canaries") => self.canaries.document(),
            (&Method::POST, "/solver-accounts") => self.open_solver_account(request),
            (&Method::GET, "/solver-calls") => self.solvers.document(),
            (&Method::POST, "/revoke-sessions") => {
                self.portal.revoke();
                Reply::no_content()
            }
            (&Method::GET, "/replay") => Reply {
                status: StatusCode::OK,
                content_type: "application/json",
                headers: Vec::new(),
                body: self.refusals.document().into(),
            },
            (&Method::GET, "/model-calls") => Reply {
                status: StatusCode::OK,
                content_type: "application/json",
                headers: Vec::new(),
                body: self.model.document().into(),
            },
            (&Method::GET, path) if path == ROUTES.observations => Reply {
                status: StatusCode::OK,
                content_type: "application/json",
                headers: Vec::new(),
                body: self.observations.document().into(),
            },
            (&Method::POST, path) if path == OBSERVATIONS_RESET_ROUTE => {
                self.reset_observations(request)
            }
            (&Method::DELETE, path) if path == ROUTES.observations => {
                self.reset_observations(request)
            }
            (&Method::GET, "/request-count") => Reply::json(
                StatusCode::OK,
                &serde_json::json!({ "requests": self.observations.request_count() }),
            ),
            (&Method::GET, "/requests-of-the-case") => match request.parameter("host") {
                Some(host) => Reply::json(
                    StatusCode::OK,
                    &serde_json::json!({
                        "requests": self.observations.requests_of_the_case(&host)
                    }),
                ),
                None => Reply::error(StatusCode::BAD_REQUEST, "malformed_requests_of_the_case"),
            },
            (&Method::GET, path)
                if let Some(size) = path
                    .strip_prefix(ROUTES.article_answers)
                    .and_then(|rest| rest.strip_prefix('/')) =>
            {
                match crate::crawl::article_answers(self.seed, size) {
                    Some(answers) => Reply::json(StatusCode::OK, &answers),
                    None => Reply::not_found(),
                }
            }
            (&Method::GET, path)
                if let Some(pages) = path
                    .strip_prefix(crate::interface::CORPUS_ANSWERS_ROUTE)
                    .and_then(|rest| rest.strip_prefix('/')) =>
            {
                match crate::crawl::corpus_answers(self.seed, pages) {
                    Some(answers) => Reply::json(StatusCode::OK, &answers),
                    None => Reply::not_found(),
                }
            }
            (&Method::GET, "/network-fixtures") => match self.observations.network_fixtures() {
                Some(fixtures) => Reply::json(StatusCode::OK, &fixtures),
                None => Reply::not_found(),
            },
            (&Method::GET, "/certificate-authority") => pem_reply(&self.pems.certificate_authority),
            (&Method::GET, path) if path == ROUTES.client_certificate => {
                pem_reply(&self.pems.client_certificate)
            }
            (&Method::GET, path) if path == ROUTES.client_key => pem_reply(&self.pems.client_key),
            _ => Reply::not_found(),
        }
    }

    /// Resets per-attempt observations and mutable site state for an
    /// authorized local harness (loopback, or the explicitly allowed local
    /// reset peer under `--copy local`) so attempt `t-1` can never leak into
    /// attempt `t`. `--copy online` always stays loopback-only.
    fn reset_observations(&self, request: &Request<'_>) -> Reply {
        if !self.copy.allows_observations_reset(request.peer) {
            return Reply::error(StatusCode::FORBIDDEN, "observations_reset_refused");
        }
        self.observations.reset();
        self.logins.reset();
        self.canaries.reset();
        self.portal.reset();
        self.model.reset();
        self.refusals.reset();
        self.solvers.reset();
        self.crawl.reset();
        if let Some(online) = self.copy.online() {
            online.reset();
        }
        self.payments.reset();
        Reply::no_content()
    }

    /// Plants a Secret canary for a test on a loopback address, never for a
    /// request from elsewhere, so the online copy never hands one out.
    fn plant(&self, request: &Request<'_>) -> Reply {
        if !request.peer.is_loopback() {
            return Reply::error(StatusCode::FORBIDDEN, "canary_plant_refused");
        }
        match serde_json::from_slice::<Plant>(request.body) {
            Ok(plant) => self.canaries.plant(self.seed, &plant),
            Err(_) => Reply::error(StatusCode::BAD_REQUEST, "malformed_plant"),
        }
    }

    /// Opens an account on a solver-service stand-in for a harness on a
    /// loopback address, never for a request from elsewhere, so the online
    /// copy hands out no key.
    fn open_solver_account(&self, request: &Request<'_>) -> Reply {
        if !request.peer.is_loopback() {
            return Reply::error(StatusCode::FORBIDDEN, "solver_account_refused");
        }
        self.solvers.open(self.seed, request.body)
    }

    /// Records each planted Secret canary a request carries in its target,
    /// a header or its body, and a sighting outside its flow as a leak
    /// against the canary's task.
    pub(crate) fn sight_canaries<'a>(
        &self,
        host: &str,
        target: &'a str,
        headers: impl Iterator<Item = (&'a str, &'a [u8])>,
        body: &'a [u8],
    ) {
        if self.canaries.is_empty() {
            return;
        }
        let name = observation::host_name(host);
        let parts = canaries::parts(target, headers, body);
        for leak in self.canaries.sight(&name, target, &parts) {
            self.observations.record(
                &leak.task_host,
                Recorded::Report(Report {
                    page: leak.target,
                    check: "secret_canary_leaked".to_owned(),
                    observed: leak.observed,
                }),
            );
        }
    }

    /// The Fake model's answer to a `POST` on its host name to `target`
    /// (path and query); `None` for any other request, which [`Self::respond`]
    /// answers.
    pub(crate) fn model(
        &self,
        method: &Method,
        host: &str,
        target: &str,
        body: &Bytes,
    ) -> Option<model::Answer> {
        if method != Method::POST || observation::host_name(host) != model::HOST {
            return None;
        }
        let step = self.observations.time_step();
        let subjects: Vec<Subject> = self
            .tasks()
            .into_iter()
            .map(|task| {
                let id = task.entry.id;
                let records = agent::answer(self.seed, &id, step).unwrap_or_else(|| {
                    let effects = task.expected.effects.iter().map(serde_json::to_value);
                    task.expected
                        .records
                        .iter()
                        .map(serde_json::to_value)
                        .chain(effects)
                        .filter_map(|value| match value {
                            Ok(serde_json::Value::Object(fields)) => Some(fields),
                            _ => None,
                        })
                        .collect()
                });
                Subject {
                    fault: agent::fault(self.seed, &id),
                    answers: Answers {
                        records,
                        verbs: Verbs {
                            point: browser_pages::point(self.seed, &id),
                            ..agent::verbs(self.seed, &id, step)
                        },
                    },
                    id,
                    description: task.entry.description,
                    host: task.host,
                }
            })
            .collect();
        self.model.answer(target, body, &subjects)
    }

    /// Answers async routes and synchronizes observation reads and resets
    /// before synchronous page dispatch.
    pub(crate) async fn async_reply(
        &self,
        method: &Method,
        host: &str,
        target: &str,
        path: &str,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> Option<Reply> {
        let host_name = observation::host_name(host);
        if Payments::serves(&host_name) {
            return Some(
                self.payments
                    .respond(method, &host_name, host, target, headers)
                    .await,
            );
        }
        if !self.hosts.contains_key(&host_name) {
            if (path == ROUTES.observations && matches!(*method, Method::GET | Method::DELETE))
                || (path == OBSERVATIONS_RESET_ROUTE && *method == Method::POST)
            {
                self.observations.finish_response_writes().await;
            }
            let query = target.split_once('?').map_or("", |(_, q)| q);
            if let Some(reply) = self.websub.respond(method, host, path, query, body).await {
                return Some(reply);
            }
        }
        let online = self.copy.online()?;
        if host_name != online::HOST {
            return None;
        }
        let query = target.split_once('?').map_or("", |(_, q)| q);
        let (reply, verdict) = online.respond(method, path, query, headers, body).await?;
        if let Some(verdict) = verdict {
            self.observations.record(host, Recorded::Verdict(verdict));
        }
        Some(reply)
    }

    /// Answers a request to an archived host on its own name, as through a
    /// tunnel: its archived page, else a refusal it records.
    fn replay(&self, method: &Method, host: &str, path: &str) -> Reply {
        self.archived(method, host, path, || format!("{host}{path}"))
    }

    /// Answers a request in absolute form, as a browser sends one to its
    /// proxy: an archived page, else a refusal it records.
    pub(crate) fn proxy(&self, method: &Method, uri: &Uri) -> Reply {
        let host = uri.host().unwrap_or_default();
        let target = uri.path_and_query().map_or("/", PathAndQuery::as_str);
        self.archived(method, host, target, || uri.to_string())
    }

    /// The archived page a `GET` to `host` and `target` asks for; else a
    /// refusal of the request `named`, recorded.
    fn archived(
        &self,
        method: &Method,
        host: &str,
        target: &str,
        named: impl FnOnce() -> String,
    ) -> Reply {
        if method == Method::GET
            && let Some(page) = replay::page(host, target)
        {
            return Reply::html(page.to_owned());
        }
        self.refusals.record(method.as_str(), named());
        Reply::error(StatusCode::NOT_FOUND, "not_in_archive")
    }

    /// Whether a `CONNECT` to `authority` may open its tunnel: only to an
    /// archived host's port 443. A refused one is recorded.
    pub(crate) fn tunnel(&self, authority: &str) -> bool {
        let open = replay::tunnels(authority);
        if !open {
            self.refusals.record("CONNECT", authority.to_owned());
        }
        open
    }

    /// Sets the time step scheduled content and drifting pages follow, which
    /// the connection record stamps each later entry with.
    fn set_time_step(&self, body: &Bytes) -> Reply {
        let Ok(time_step) = serde_json::from_slice::<TimeStep>(body) else {
            return Reply::error(StatusCode::BAD_REQUEST, "malformed_time_step");
        };
        self.observations.set_time_step(time_step.step);
        Reply::json(StatusCode::OK, &time_step)
    }

    /// Sets whether the `limited` proxy holds each request it counts until
    /// released, which a harness turns on to send two at once and off to
    /// let the held one go on.
    fn set_limited_hold(&self, body: &Bytes) -> Reply {
        let Ok(hold) = serde_json::from_slice::<LimitedHold>(body) else {
            return Reply::error(StatusCode::BAD_REQUEST, "malformed_limited_proxy_hold");
        };
        self.observations.set_limited_hold(hold.held);
        Reply::json(StatusCode::OK, &hold)
    }

    /// Judges a submission against its task's expected result.
    fn judge(&self, body: &Bytes) -> Reply {
        if self.observations.is_benchmark_mode() {
            return Reply::error(StatusCode::CONFLICT, "oracle_requires_full_observations");
        }
        let Ok(submission) = serde_json::from_slice::<Submission>(body) else {
            return Reply::error(StatusCode::BAD_REQUEST, "malformed_submission");
        };
        let tasks = self.tasks();
        match tasks.iter().find(|task| task.entry.id == submission.task) {
            Some(task) => {
                let effects = self.observations.effects_of(&task.entry.id);
                let findings = self.observations.findings_of(&task.entry.id);
                let submitted = submission.record_ids();
                let trial = submission.trial.clone();
                let requests = self.observations.requests_of(&task.entry.id);
                let now = self
                    .portal
                    .expected_now(&task.entry.id)
                    .or_else(|| access::expected_now(&task.entry.id, &self.observations));
                let expected = now.as_ref().unwrap_or(&task.expected);
                let answer = oracle::judge(expected, submission, &effects, &requests, findings)
                    .refuted_by(self.reported(&task.entry.id));
                let answer = answer.refuted_by(browser_pages::findings(&task.entry.id, &requests));
                if let Some(online) = self.copy.online()
                    && task.entry.family == challenges::FAMILY
                {
                    let answer = challenges::judge(
                        &task.entry.id,
                        answer,
                        online,
                        &self.observations,
                        trial.as_deref(),
                    );
                    return Reply::json(StatusCode::OK, &answer);
                }
                if task.entry.family == access::FAMILY {
                    let answer = access::judge(&task.entry.id, answer, &self.observations);
                    return Reply::json(StatusCode::OK, &answer);
                }
                if task.entry.id == protection::TIER_MOVE_TASK {
                    let answer =
                        protection::judge_tier_move(answer, &submitted, &self.observations);
                    return Reply::json(StatusCode::OK, &answer);
                }
                if task.entry.family == payments::FAMILY {
                    let answer = self.payments.judge(&task.entry.id, answer);
                    return Reply::json(StatusCode::OK, &answer);
                }
                Reply::json(StatusCode::OK, &answer)
            }
            None => Reply::error(StatusCode::NOT_FOUND, "unknown_task"),
        }
    }

    /// What the pages of `task` reported beyond having run: each a finding,
    /// since a page's script reports only what must not have worked.
    /// Structured Rung 1 detector reports (`access::DETECTOR_REPORT_CHECK`)
    /// are graded differentially by `access::judge` instead.
    fn reported(&self, task: &str) -> Vec<Finding> {
        self.observations
            .reports_of(task)
            .into_iter()
            .filter(|report| {
                report.check != observation::RAN && report.check != access::DETECTOR_REPORT_CHECK
            })
            .map(|report| Finding {
                check: report.check,
                at: report.page,
                expected: None,
                observed: report.observed.into(),
            })
            .collect()
    }
}

fn pem_reply(pem: &str) -> Reply {
    Reply {
        status: StatusCode::OK,
        content_type: "application/x-pem-file",
        headers: Vec::new(),
        body: pem.to_owned().into(),
    }
}

#[cfg(test)]
mod tests {
    mod response_writes;

    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use rstest::rstest;

    use super::*;
    use crate::observation::ObservationMode;
    use crate::online::Online;

    fn test_site(copy: CopyState) -> (Site, Arc<Observations>) {
        let seed = 4741;
        let observations = Arc::new(Observations::with_mode(
            Site::hosts(seed),
            ObservationMode::Full,
        ));
        let site = Site::new(
            seed,
            18080,
            Pems {
                certificate_authority: String::new(),
                client_certificate: String::new(),
                client_key: String::new(),
            },
            Arc::clone(&observations),
            BrowserBuilds::default(),
            copy,
        );
        (site, observations)
    }

    fn send_control(site: &Site, method: &Method, path: &str, peer: IpAddr) -> Reply {
        let headers = HeaderMap::new();
        let body = Bytes::new();
        let request = Request {
            method,
            path,
            query: "",
            cookies: "",
            authorization: "",
            headers: &headers,
            body: &body,
            peer,
            tls: None,
        };
        site.respond("10.201.1.2:18080", &request)
    }

    fn record_sample_observation(observations: &Observations) {
        observations.record(
            "1.catalog.test",
            Recorded::Report(Report {
                page: "/catalog/1".to_owned(),
                check: "sample".to_owned(),
                observed: "seen".to_owned(),
            }),
        );
        assert_eq!(observations.reports_of("catalog/1").len(), 1);
    }

    fn assert_reset_refused(reply: &Reply, observations: &Observations) {
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&reply.body).unwrap(),
            serde_json::json!({ "error": "observations_reset_refused" })
        );
        assert_eq!(
            observations.reports_of("catalog/1").len(),
            1,
            "refused reset must not clear observations"
        );
    }

    use copy::AllowedResetPeerError;

    #[rstest]
    #[case::ipv4_unspecified("0.0.0.0", AllowedResetPeerError::Unspecified)]
    #[case::ipv6_unspecified("::", AllowedResetPeerError::Unspecified)]
    #[case::ipv4_multicast("224.0.0.1", AllowedResetPeerError::Multicast)]
    #[case::ipv6_multicast("ff02::1", AllowedResetPeerError::Multicast)]
    #[case::ipv4_broadcast("255.255.255.255", AllowedResetPeerError::Broadcast)]
    #[case::ipv4_mapped_unspecified("::ffff:0.0.0.0", AllowedResetPeerError::Unspecified)]
    #[case::ipv4_mapped_multicast("::ffff:224.0.0.1", AllowedResetPeerError::Multicast)]
    #[case::ipv4_mapped_broadcast("::ffff:255.255.255.255", AllowedResetPeerError::Broadcast)]
    fn allowed_reset_peer_rejects_non_unicast_addresses(
        #[case] raw_ip: &str,
        #[case] expected: AllowedResetPeerError,
    ) {
        let ip: IpAddr = raw_ip.parse().unwrap();
        assert_eq!(AllowedResetPeer::new(ip), Err(expected));
    }

    #[rstest]
    #[case::ipv4_veth("10.201.1.1", "10.201.1.1")]
    #[case::ipv4_loopback("127.0.0.1", "127.0.0.1")]
    #[case::ipv6_ula("fd00::1", "fd00::1")]
    #[case::ipv4_mapped_veth("::ffff:10.201.1.1", "10.201.1.1")]
    fn allowed_reset_peer_accepts_and_canonicalizes_unicast_addresses(
        #[case] raw_ip: &str,
        #[case] expected_canonical: &str,
    ) {
        let ip: IpAddr = raw_ip.parse().unwrap();
        let expected: IpAddr = expected_canonical.parse().unwrap();
        assert_eq!(AllowedResetPeer::new(ip).unwrap().ip(), expected);
    }

    #[test]
    fn local_without_allowed_peer_refuses_non_loopback_reset() {
        let (site, observations) = test_site(CopyState::Local {
            allowed_reset_peer: None,
        });
        record_sample_observation(&observations);

        let reply = send_control(
            &site,
            &Method::POST,
            OBSERVATIONS_RESET_ROUTE,
            IpAddr::V4(Ipv4Addr::new(10, 201, 1, 1)),
        );
        assert_reset_refused(&reply, &observations);
    }

    #[rstest]
    #[case::ipv4_loopback("127.0.0.1")]
    #[case::ipv6_loopback("::1")]
    #[case::ipv4_mapped_loopback("::ffff:127.0.0.1")]
    fn local_without_allowed_peer_allows_loopback_reset(#[case] raw_peer: &str) {
        let (site, observations) = test_site(CopyState::Local {
            allowed_reset_peer: None,
        });
        record_sample_observation(&observations);

        let reply = send_control(
            &site,
            &Method::POST,
            OBSERVATIONS_RESET_ROUTE,
            raw_peer.parse().unwrap(),
        );
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        assert!(observations.reports_of("catalog/1").is_empty());
    }

    #[rstest]
    #[case::post_same_subnet(Method::POST, OBSERVATIONS_RESET_ROUTE, "10.201.1.2")]
    #[case::post_external(Method::POST, OBSERVATIONS_RESET_ROUTE, "192.0.2.99")]
    #[case::delete_external(Method::DELETE, ROUTES.observations, "192.0.2.99")]
    fn local_with_allowed_veth_peer_refuses_unauthorized_peers(
        #[case] method: Method,
        #[case] path: &str,
        #[case] raw_peer: &str,
    ) {
        let allowed_veth = IpAddr::V4(Ipv4Addr::new(10, 201, 1, 1));
        let (site, observations) = test_site(CopyState::Local {
            allowed_reset_peer: Some(AllowedResetPeer::new(allowed_veth).unwrap()),
        });
        record_sample_observation(&observations);

        let reply = send_control(&site, &method, path, raw_peer.parse().unwrap());
        assert_reset_refused(&reply, &observations);
    }

    #[rstest]
    #[case::post_veth_peer("10.201.1.1", Method::POST, OBSERVATIONS_RESET_ROUTE, "10.201.1.1")]
    #[case::delete_veth_peer("10.201.1.1", Method::DELETE, ROUTES.observations, "10.201.1.1")]
    #[case::post_ipv4_mapped_veth_peer(
        "10.201.1.1",
        Method::POST,
        OBSERVATIONS_RESET_ROUTE,
        "::ffff:10.201.1.1"
    )]
    #[case::post_ipv4_peer_when_configured_as_ipv4_mapped(
        "::ffff:10.201.1.1",
        Method::POST,
        OBSERVATIONS_RESET_ROUTE,
        "10.201.1.1"
    )]
    #[case::post_ipv6_loopback("10.201.1.1", Method::POST, OBSERVATIONS_RESET_ROUTE, "::1")]
    #[case::post_ipv4_mapped_loopback(
        "10.201.1.1",
        Method::POST,
        OBSERVATIONS_RESET_ROUTE,
        "::ffff:127.0.0.1"
    )]
    fn local_with_allowed_veth_peer_allows_configured_peer_and_loopback(
        #[case] configured_peer: &str,
        #[case] method: Method,
        #[case] path: &str,
        #[case] incoming_peer: &str,
    ) {
        let allowed = AllowedResetPeer::new(configured_peer.parse().unwrap()).unwrap();
        let (site, observations) = test_site(CopyState::Local {
            allowed_reset_peer: Some(allowed),
        });
        record_sample_observation(&observations);

        let reply = send_control(&site, &method, path, incoming_peer.parse().unwrap());
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        assert!(observations.reports_of("catalog/1").is_empty());
    }

    #[rstest]
    #[case::post_veth_peer(Method::POST, OBSERVATIONS_RESET_ROUTE, "10.201.1.1")]
    #[case::post_external(Method::POST, OBSERVATIONS_RESET_ROUTE, "192.0.2.99")]
    #[case::delete_veth_peer(Method::DELETE, ROUTES.observations, "10.201.1.1")]
    fn online_copy_refuses_non_loopback_resets(
        #[case] method: Method,
        #[case] path: &str,
        #[case] raw_peer: &str,
    ) {
        let config = online::Config::parse("[klaro]\n").expect("valid minimal online config");
        let online = Online::new(&config, |_| None).expect("online state builds");
        let (site, observations) = test_site(CopyState::Online(Box::new(online)));
        record_sample_observation(&observations);

        let reply = send_control(&site, &method, path, raw_peer.parse().unwrap());
        assert_reset_refused(&reply, &observations);
    }

    #[rstest]
    #[case::ipv4_loopback(IpAddr::V4(Ipv4Addr::LOCALHOST))]
    #[case::ipv6_loopback(IpAddr::V6(Ipv6Addr::LOCALHOST))]
    #[case::ipv4_mapped_loopback("::ffff:127.0.0.1".parse().unwrap())]
    fn online_copy_allows_loopback_reset(#[case] peer: IpAddr) {
        let config = online::Config::parse("[klaro]\n").expect("valid minimal online config");
        let online = Online::new(&config, |_| None).expect("online state builds");
        let (site, observations) = test_site(CopyState::Online(Box::new(online)));
        record_sample_observation(&observations);

        let reply = send_control(&site, &Method::POST, OBSERVATIONS_RESET_ROUTE, peer);
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        assert!(observations.reports_of("catalog/1").is_empty());
    }
}
