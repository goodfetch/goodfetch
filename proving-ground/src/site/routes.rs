//! Route a request to its page family. The same seed determines the task
//! list, the hosts covered by certificates and the pages those hosts serve.
//! A request that matches no family falls through to the harness controls.

use std::collections::BTreeMap;

use hyper::{Method, StatusCode};

use super::Site;
use crate::access;
use crate::adversarial;
use crate::agent;
use crate::browser_builds;
use crate::browser_pages;
use crate::catalog;
use crate::certificates;
use crate::clean_up;
use crate::codecs;
use crate::consent;
use crate::consistency;
use crate::crawl;
use crate::encodings;
use crate::exchange::{Reply, Request};
use crate::extraction;
use crate::files;
use crate::fonts;
use crate::forward_proxy;
use crate::google_hosts;
use crate::handmade;
use crate::hostile;
use crate::languages;
use crate::launch_switches;
use crate::locales;
use crate::login::{self, canaries};
use crate::model;
use crate::observation;
use crate::online;
use crate::page_load;
use crate::payments;
use crate::portal;
use crate::protection;
use crate::push::Push;
use crate::quotes;
use crate::raw_site;
use crate::rendered;
use crate::replay;
use crate::schedule;
use crate::search;
use crate::site_tools;
use crate::solvers;
use crate::task::Task;

/// The families' own host names, each family's tasks served on
/// `<ordinal>.<host>`.
const FAMILY_HOSTS: [&str; 8] = [
    catalog::HOST,
    rendered::HOST,
    login::HOST,
    locales::HOST,
    quotes::HOST,
    search::HOST,
    site_tools::HOST,
    schedule::HOST,
];

impl Site {
    /// Every host name a page family is served on, each with the task its
    /// requests belong to, if any: the family's own, and each task's. Each
    /// has its own leaf certificate, and only these are observed.
    pub(crate) fn hosts(seed: u64) -> BTreeMap<String, Option<String>> {
        let mut hosts: BTreeMap<_, _> = FAMILY_HOSTS
            .into_iter()
            .chain([
                agent::HOST,
                browser_builds::HOST,
                model::HOST,
                encodings::HOST,
                extraction::HOST,
                files::HOST,
                languages::HOST,
                clean_up::HOST,
                clean_up::FRAME_HOST,
                clean_up::PAYMENT_HOST,
                consent::HOST,
                consent::FRAME_HOST,
                consistency::HOST,
                consistency::FRAME_HOST,
                fonts::HOST,
                codecs::HOST,
                launch_switches::HOST,
                page_load::HOST,
                payments::HOST,
                online::HOST,
                forward_proxy::TLS_HOST,
            ])
            .chain(page_load::AD_HOSTS)
            .chain(google_hosts::HOSTS)
            .chain(solvers::hosts())
            .map(|host| (host.to_owned(), None))
            .collect();
        hosts.extend(
            Self::every_task(seed, None)
                .into_iter()
                .map(|task| (task.host, Some(task.entry.id))),
        );
        hosts.extend(
            portal::hosts()
                .into_iter()
                .chain(handmade::hosts())
                .map(|(host, task)| (host, Some(task))),
        );
        hosts.extend(adversarial::hosts());
        hosts.extend(protection::hosts());
        hosts.extend(access::hosts());
        hosts.extend(browser_pages::hosts());
        hosts.extend(crawl::hosts(seed));
        hosts.extend(raw_site::hosts().into_iter().map(|host| (host, None)));
        hosts.extend(hostile::hosts());
        hosts.extend(canaries::hosts());
        hosts.extend(certificates::hosts());
        hosts
    }

    /// Every family's tasks for `seed`, in the task list's order, their start
    /// URLs on `port`, or on none when listed without serving.
    pub(crate) fn every_task(seed: u64, port: Option<u16>) -> Vec<Task> {
        let mut tasks = catalog::tasks(seed, port);
        tasks.extend(rendered::tasks(seed, port));
        tasks.extend(login::tasks(seed, port));
        tasks.extend(schedule::tasks(seed, port));
        tasks.extend(portal::tasks(seed, port));
        tasks.extend(handmade::tasks(seed, port));
        tasks.extend(agent::tasks(seed, port));
        tasks.extend(replay::tasks());
        tasks.extend(extraction::tasks(seed, port));
        tasks.extend(encodings::tasks(seed, port));
        tasks.extend(languages::tasks(seed, port));
        tasks.extend(files::tasks(seed, port));
        tasks.extend(adversarial::tasks(seed, port));
        tasks.extend(protection::tasks(seed, port));
        tasks.extend(access::tasks(seed, port));
        tasks.extend(browser_pages::tasks(seed, port));
        tasks.extend(crawl::tasks(seed, port));
        tasks.extend(raw_site::tasks(seed, port));
        tasks.extend(hostile::tasks(seed, port));
        tasks.extend(canaries::tasks(seed, port));
        tasks.extend(quotes::tasks(seed, port));
        tasks.extend(locales::tasks(seed, port));
        tasks.extend(search::tasks(seed, port));
        tasks.extend(site_tools::tasks(seed, port));
        tasks.extend(payments::tasks(seed, port));
        tasks
    }

    /// The reply of an Extraction family (#165) to a request on `name`, one
    /// of its host names; `None` when `name` is another family's.
    fn extraction(&self, name: &str, request: &Request<'_>) -> Option<Reply> {
        let (method, path, query) = (request.method, request.path, request.query);
        let of = |family: &str| name == family || name.ends_with(&format!(".{family}"));
        let ok = |(content_type, body)| (StatusCode::OK, content_type, body);
        let html = |page: String| ok(("text/html; charset=utf-8", page.into_bytes()));
        let page = if of(extraction::HOST) {
            if let Some(location) = extraction::moved(path).filter(|_| *method == Method::GET) {
                return Some(Reply::found(&location));
            }
            extraction::page(self.seed, path).map(ok)
        } else if of(encodings::HOST) {
            encodings::page(self.seed, path).map(ok)
        } else if of(languages::HOST) {
            languages::page(self.seed, name, path, query).map(html)
        } else if of(files::HOST) {
            files::page(self.seed, path).map(|file| (file.status, file.content_type, file.body))
        } else {
            return None;
        };
        Some(match (method, page) {
            (&Method::GET, Some((status, content_type, body))) => Reply {
                status,
                content_type,
                headers: Vec::new(),
                body: body.into(),
            },
            _ => Reply::not_found(),
        })
    }

    /// Answers one request as [`Self::respond`] does, with how long the
    /// server holds the reply first, if it does.
    pub(crate) fn respond_held(
        &self,
        host: &str,
        request: &Request<'_>,
    ) -> (Reply, Option<crawl::Held>) {
        let name = observation::host_name(host);
        if self.hosts.contains_key(&name) {
            let visit = crawl::Request {
                method: request.method,
                host: &name,
                authority: host,
                path: request.path,
                query: request.query,
                cookies: request.cookies,
                peer: request.peer,
                tls: request.tls,
            };
            if let Some(page) = self.crawl.respond(self.seed, &visit, &self.observations) {
                return page.into_reply();
            }
        }
        let held = browser_pages::hold(&name, request.path)
            .or_else(|| access::hold(&name, request.path))
            .or_else(|| self.solvers.hold(&name, request))
            .map(crawl::Held::after);
        (self.respond(host, request), held)
    }

    /// The connection a request asks the server to hold open, given its
    /// `Host` header: one of the `live` family's WebSocket and server-sent
    /// events stream, or the `access` family's page events WebSocket.
    pub(crate) fn push(host: &str, method: &Method, path: &str) -> Option<Push> {
        let name = observation::host_name(host);
        browser_pages::push(&name, method, path).or_else(|| access::push(&name, method, path))
    }

    /// The whole response, as bytes, of a request to `path` on `host` (its
    /// `Host` header) whose head hyper cannot write; `None` for any other
    /// request.
    pub(crate) fn raw_response(&self, host: &str, path: &str) -> Option<Vec<u8>> {
        hostile::raw_response(self.seed, &observation::host_name(host), path)
    }

    /// Whether a TLS connection to `name`, a host name without its port, is
    /// offered HTTP/1.1 alone, so a page whose head hyper cannot write is
    /// reached over it.
    pub(crate) fn http1_only(name: &str) -> bool {
        hostile::http1_only(name)
    }

    /// Answers one request, given its `Host` header.
    pub(crate) fn respond(&self, host: &str, request: &Request<'_>) -> Reply {
        let name = observation::host_name(host);
        if raw_site::serves(&name) {
            // The raw server answers these over TLS and plain HTTP/1.1,
            // never over plain HTTP/2.
            return Reply::error(StatusCode::MISDIRECTED_REQUEST, "tls_required");
        }
        if let Some(reply) = self.builds.respond(&name, request) {
            return reply;
        }
        if let Some((reply, recorded)) = browser_pages::respond(self.seed, &name, request) {
            if let Some(recorded) = recorded {
                self.observations.record(host, recorded);
            }
            return reply;
        }
        if let Some((reply, recorded)) = adversarial::respond(self.seed, host, &name, request)
            .or_else(|| protection::respond(self.seed, &name, request))
            .or_else(|| access::respond(self.seed, &name, request))
            .or_else(|| hostile::respond(self.seed, self.port, &name, request))
            .or_else(|| consistency::respond(&name, request))
        {
            if let Some(recorded) = recorded {
                self.observations.record(host, recorded);
            }
            return reply;
        }
        if let Some((reply, effect)) = self
            .portal
            .respond(&name, request)
            .or_else(|| handmade::respond(self.seed, self.port, &name, request))
        {
            if let Some(effect) = effect {
                self.observations.effect(host, effect);
            }
            return reply;
        }
        if let Some(reply) = canaries::respond(self.seed, &self.canaries, &name, request) {
            return reply;
        }
        if let Some(reply) = certificates::respond(&name, request.path) {
            return reply;
        }
        if let Some(reply) = clean_up::respond(&name, request) {
            return reply;
        }
        if let Some(reply) = consent::respond(&name, request) {
            return reply;
        }
        if let Some(reply) = page_load::respond(self.port, &name, request) {
            return reply;
        }
        if let Some(reply) = launch_switches::respond(&name, request) {
            return reply;
        }
        if let Some(reply) = google_hosts::respond(&name, request) {
            return reply;
        }
        if let Some(reply) = self.solvers.respond(self.seed, &name, request) {
            return reply;
        }
        if let Some(reply) = fonts::respond(&name, request) {
            return reply;
        }
        if let Some(reply) = codecs::respond(&name, request) {
            return reply;
        }
        if name == model::HOST || name == online::HOST {
            // The Fake model answers its own paths (`Self::model`), and the
            // online copy its vendors' (`Self::async_reply`).
            return Reply::not_found();
        }
        if replay::serves(&name) {
            return self.replay(request.method, &name, request.path);
        }
        if self.hosts.contains_key(&name) && agent::serves(&name) {
            return self.agent(host, &name, request);
        }
        if self.hosts.contains_key(&name) {
            if let Some(reply) = self.extraction(&name, request) {
                return reply;
            }
            return self.family(host, &name, request);
        }
        if let Some(reply) = crawl::url_identity_page(self.seed, host, request) {
            return reply;
        }
        self.control(request)
    }

    /// The reply of the family that serves `name`, its own host name or
    /// one of its tasks'.
    fn family(&self, host: &str, name: &str, request: &Request<'_>) -> Reply {
        let family = FAMILY_HOSTS
            .into_iter()
            .find(|family| {
                name == *family
                    || name
                        .strip_suffix(family)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
            .expect("invariant: every served host name is a family's or its task's");
        let time_step = self.observations.time_step();
        match family {
            catalog::HOST => self.catalog(host, request),
            rendered::HOST => rendered::respond(self.seed, request),
            login::HOST => login::respond(
                &login::Visit {
                    seed: self.seed,
                    logins: &self.logins,
                    time_step,
                },
                request,
            ),
            locales::HOST => locales::respond(self.seed, request),
            quotes::HOST => quotes::respond(self.seed, request),
            search::HOST => search::respond(self.seed, time_step, request),
            site_tools::HOST => site_tools::respond(self.seed, request),
            _ => schedule::respond(self.seed, time_step, request),
        }
    }

    /// Answers a request to the catalog family, recording the Effect of an
    /// order for the request's task.
    fn catalog(&self, host: &str, request: &Request<'_>) -> Reply {
        match (request.method, request.path) {
            (&Method::POST, "/orders") => match catalog::order(request.body) {
                Some((effect, page)) => {
                    self.observations.effect(host, effect);
                    Reply::html(page)
                }
                None => Reply::error(StatusCode::BAD_REQUEST, "unknown_product"),
            },
            (&Method::GET, path) => {
                catalog::page(self.seed, path).map_or_else(Reply::not_found, Reply::html)
            }
            _ => Reply::not_found(),
        }
    }

    /// Answers a request to the `agent` family: its pages at the current
    /// time step, and the Effects their script posts, recorded with it.
    fn agent(&self, host: &str, name: &str, request: &Request<'_>) -> Reply {
        let step = self.observations.time_step();
        match (request.method, request.path) {
            (&Method::POST, agent::EFFECTS_PATH) => match agent::effect(request.body, step) {
                Some(effect) => {
                    self.observations.effect(host, effect);
                    Reply::json(StatusCode::OK, &serde_json::json!({ "time_step": step }))
                }
                None => Reply::error(StatusCode::BAD_REQUEST, "malformed_effect"),
            },
            (&Method::GET, path) => {
                agent::page(self.seed, name, step, path).map_or_else(Reply::not_found, Reply::html)
            }
            _ => Reply::not_found(),
        }
    }
}
