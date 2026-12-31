//! Connection opening, `hello` handshake, and post-`hello` redirect/relink
//! setup for [`ClientConnection`] (ADRs 0055, 0081, 0083, and 0132).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::connection::{HELLO, HelloParams, HelloResult};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::log::LogLevel;
use goodfetch_protocol::settings::ProjectSettings;
use goodfetch_rpc_client::call_bounds::CallBounds;
use tokio_util::task::TaskTracker;

use super::runtime::{enter_sleep_deadline, open_transport, timeout_on};
use super::{ClientConnection, ConnectionRuntime, Core, Inner};
use crate::connect_timeout::{self, ConnectTimeout};
use crate::error::Error;
use crate::handler::Streams;
use crate::listener_queue::ListenerQueue;
use crate::logging;
use crate::published::Published;
use crate::redirect::{RedirectConfig, RedirectSlot};
use crate::relink::Relinking;
use crate::rpc;
use crate::sync::{AtomicBool, Mutex};
use crate::trace_context::TraceContextSource;
use crate::transport::{Endpoint, Network};

impl ClientConnection {
    /// Opens a Connection as [`ClientConnection::open`] does, waiting for
    /// `hello`'s answer within `timeout` (ADR 0083); past it, the
    /// Connection is closed. Each stream of its own Subscription, such as a
    /// Session's, holds at most `listener_queue` (`max_listener_queue`,
    /// 1,024 by default) unread events before losing further events and
    /// ending with `listener_events_lost`. Each Run it starts and its own
    /// `config.explain` carry `project`, the project file its program read,
    /// if any (ADR 0083). Each call, `hello`'s included, carries the Trace
    /// context `trace_context_source` reads on the thread that makes it,
    /// and none without it (ADR 0132).
    ///
    /// # Errors
    ///
    /// As [`ClientConnection::open`], [`ConnectTimeout::check`]'s refusal,
    /// and `deadline_exceeded` when the transport's opening, such as an
    /// Exposed Daemon's WebSocket handshake, and `hello`'s answer did not
    /// both come within `timeout`, its `limit` naming `timeout.connect`
    /// and the layer that set it, and `waited_for` `hello`.
    #[expect(
        clippy::too_many_arguments,
        reason = "what a Product's connect() opens a Connection with, each the program's own or the opening's: bundled, they would only travel together to this one call"
    )]
    pub async fn open_within(
        runtime: ConnectionRuntime,
        network: &Network,
        endpoint: &Endpoint,
        hello: HelloParams,
        timeout: ConnectTimeout,
        listener_queue: ListenerQueue,
        project: Option<ProjectSettings>,
        trace_context_source: Option<Arc<dyn TraceContextSource>>,
    ) -> Result<(Self, HelloResult), Error> {
        timeout.check()?;
        let bounds = CallBounds::from_settings_map(&hello.settings)
            .map_err(|err| Error::from_bounds_error(&err))?;
        let (handle, owned) = runtime.split();
        let tasks = TaskTracker::new();
        let (network, endpoint) = (network.clone(), endpoint.clone());
        let deadline = timeout.deadline();
        // One expiry for the transport's opening and `hello`'s answer: an
        // Exposed Daemon's WebSocket handshake can hang as `hello` can.
        // Enter the Connection's runtime so the timer works on any executor
        // (ADR 0081).
        let expiry = deadline
            .as_ref()
            .and_then(|deadline| enter_sleep_deadline(&handle, deadline.remaining));
        let opened = open_transport(
            &tasks,
            &handle,
            &network,
            &endpoint,
            expiry,
            deadline.as_ref(),
        )
        .await?;
        if let Some(process) = opened.process {
            logging::spawn_under_opener(process.watch(), &handle, &tasks);
        }
        let streams = Streams::new(trace_context_source.clone(), hello.handlers.clone());
        let sender = rpc::start(
            opened.link,
            &handle,
            &tasks,
            streams.clone(),
            bounds,
            trace_context_source,
        );
        let redirect = RedirectSlot::new();
        let engine_instance = Arc::new(Mutex::new(None));
        let published = Published::new(
            sender.clone(),
            redirect.clone(),
            Arc::clone(&engine_instance),
            handle.clone(),
            tasks.clone(),
            listener_queue,
        );
        let is_daemon = matches!(endpoint, Endpoint::Daemon(_) | Endpoint::Exposed(_));
        let is_exposed = matches!(endpoint, Endpoint::Exposed(_));
        let log_level = Arc::new(Mutex::new(hello.log_level.unwrap_or_default()));
        let connection = Self(Core(Arc::new(Inner {
            sender,
            redirect,
            streams,
            published,
            handle,
            tasks,
            handed: TaskTracker::new(),
            runs: Mutex::new(Vec::new()),
            log_level: Arc::clone(&log_level),
            engine_instance,
            project,
            is_daemon,
            is_exposed,
            wait_timeout: OnceLock::new(),
            closed: AtomicBool::new(false),
            resolve_secret_declared: AtomicBool::new(false),
            default_empty_replay: AtomicBool::new(false),
            _runtime: owned,
        })));
        let said = connection.call::<HelloResult>(HELLO, &hello).no_timeout();
        let said = match expiry {
            Some(expiry) => timeout_on(&connection.0.0.handle, expiry, said)
                .await
                .unwrap_or_else(|_| Err(Error::timed_out())),
            None => said.await,
        };
        match said {
            Ok(said) => {
                connection.finish_opening(
                    network,
                    endpoint,
                    hello,
                    log_level,
                    bounds,
                    deadline.as_ref().map(|deadline| deadline.configured),
                    &said,
                );
                Ok((connection, said))
            }
            Err(error) => {
                connection.close().await?;
                Err(match (error, deadline) {
                    (error, Some(deadline))
                        if !error.is_answer() && error.code() == ErrorCode::DEADLINE_EXCEEDED =>
                    {
                        connect_timeout::exceeded(deadline.configured, deadline.limit)
                    }
                    (error, _) => error,
                })
            }
        }
    }

    /// Configures call cap, `run_moved` redirector, and relinking after `hello`.
    #[expect(
        clippy::too_many_arguments,
        reason = "post-hello setup fields moved directly from open_within"
    )]
    fn finish_opening(
        &self,
        network: Network,
        endpoint: Endpoint,
        hello: HelloParams,
        log_level: Arc<Mutex<LogLevel>>,
        bounds: CallBounds,
        connect_timeout: Option<Duration>,
        said: &HelloResult,
    ) {
        *self.0.0.engine_instance.lock() = Some(said.engine_instance.clone());
        let _already = self
            .0
            .0
            .wait_timeout
            .set(super::body::resolve_wait_timeout(&said.timeouts));
        let sender = &self.0.0.sender;
        sender.greeted(said.max_calls_in_flight, said.timeouts.clone());
        // Follow `run_moved` redirects to a Group member's
        // `advertise_url` once on Daemon connections (ADR 0055).
        if self.0.0.is_daemon {
            self.attach_redirector(
                &endpoint,
                network.clone(),
                hello.clone(),
                bounds,
                connect_timeout,
            );
        }
        // A remote Daemon is reached again once its link drops (spec 606).
        if matches!(endpoint, Endpoint::Exposed(_)) {
            let relinking = Relinking::new(
                network,
                endpoint,
                hello,
                log_level,
                Arc::clone(&self.0.0.engine_instance),
                connect_timeout,
                self.0.0.handle.clone(),
                self.0.0.tasks.clone(),
            );
            sender.relink_with(relinking, said.engine_instance.clone());
        }
    }

    /// Attaches the `run_moved` redirect follower to this Connection's sender.
    fn attach_redirector(
        &self,
        endpoint: &Endpoint,
        network: Network,
        hello: HelloParams,
        bounds: CallBounds,
        connect_timeout: Option<Duration>,
    ) {
        let ca_file = match endpoint {
            Endpoint::Exposed(exposed) => exposed.ca_file.clone(),
            _ => None,
        };
        let log_level = Arc::clone(&self.0.0.log_level);
        let engine_instance = Arc::clone(&self.0.0.engine_instance);
        self.0.0.redirect.attach(RedirectConfig {
            network,
            hello,
            log_level: Arc::new(move || *log_level.lock()),
            engine_instance: Arc::new(move || engine_instance.lock().clone()),
            streams: self.0.0.streams.clone(),
            bounds,
            ca_file,
            connect_timeout,
            runtime: self.0.0.handle.clone(),
            tracker: self.0.0.tasks.clone(),
        });
    }
}
