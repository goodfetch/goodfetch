//! Where a command's call runs (ADRs 0024, 0088, 0098 and 0099): an
//! Attached engine in the CLI's own process, which it reaches over the
//! in-memory transport pair, serves this one command's call and stops with
//! it, stopping the Runs it started; or the Daemon of the executable's
//! major, which outlives the command. Either is opened with `hello` as the
//! form `cli`, needing the executable's Product (ADRs 0095 and 0099).
//!
//! A command whose value outlives it, a value-bound command or an opener,
//! needs a long-lived engine, so it reaches the Daemon, which the
//! executable starts when none runs, unless `--attached` is given; any
//! other runs on an Attached engine unless a Daemon runs, or one is
//! configured through `GOODFETCH_URL`, or `--daemon` is given. A Daemon
//! that refuses the command's `hello` by Product or protocol version and
//! cannot hand over ends it under `--daemon` with the refusal, whose `fix`
//! names this executable's `daemon restart`, and exit `11` whichever of the
//! two refused it (ticket #1183), and so does a command whose value
//! outlives it, which an Attached engine would stop with the command;
//! otherwise the command warns of the refusal and runs on an Attached
//! engine, as `engine: "auto"` does (ADR 0098). A Daemon that hands over
//! is waited for, and so is one that went away while it still stops. A
//! Daemon that cannot be reached fails the command with
//! `daemon_unreachable`, and a Connection to it that drops before the call
//! is answered with `connection_lost`. The token the Daemon takes never
//! leaves its `hello`.
//!
//! A followed call is granted credits as what it sends is printed (ADR
//! 0024). An interrupt (`SIGINT`, Ctrl-C, or `CTRL_BREAK_EVENT` on Windows)
//! or `SIGTERM` sends a cancellable call's `$/cancel` and waits for the
//! engine to stop its work, or, for a command that stops what it started,
//! such as a followed crawl, makes the call that stops it and waits for its
//! answer; a second one, or one during a call that cannot be cancelled,
//! ends the command at once (ADRs 0069, 0080 and 0093).
//!
//! A person's session, `needs-you answer`, makes several calls on its one
//! Connection, beside a subscription whose events it reads while it waits
//! for the person: [`converse`] opens it on the engine chosen as any
//! command's, and an interrupt ends it at once.
//!
//! The Daemon is found, opened with `hello` and looked for again by the one
//! Daemon client, [`Machine`]'s, which the `daemon` commands open their
//! Connections through too, listening for no interrupt, so `SIGINT` keeps
//! its default.
mod input;
mod redirect;

use goodfetch_collie_client::ConnectTimeout;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Connection, Network};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::catalog::{Operation, Product};
use goodfetch_protocol::connection::{CANCEL, CancelParams, HELLO, HelloParams};
use goodfetch_protocol::events::{
    CREDIT, EVENTS, EVENTS_SUBSCRIBE, EventBatch, LastRead, StreamRedirect, SubscriptionEnded,
};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, RequestId};
use serde_json::{Map, Value};

use self::input::ready_values;
pub use self::input::{Input, ReadValues, Values};

use self::redirect::{
    DaemonRedirectConfig, REDIRECT_CALL_ID, open_redirected_link, run_moved_advertise_url,
    stream_redirect_error,
};
use super::daemon::{DaemonTarget, Machine, NotOpened, Wanted};
use super::exit_codes;
pub(super) use super::link::Link;
pub use super::link::{Failed, Interrupt, connection_lost, unreachable};
use super::link::{
    Interrupts, Opening, Turn, connection_lost_at, hello, notification, request, unanswered,
};
use crate::runtime::{self, Threads};

/// The id of the command's call.
const CALL_ID: i64 = 1;

/// How many events or chunks a followed call may send beyond those printed.
const CREDITS: u32 = 64;

/// Which engine the command line asks for (ADR 0024).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Neither flag: the Daemon when the command's value outlives it, or
    /// when one runs or is configured; an Attached engine otherwise, or
    /// when the Daemon refuses the command.
    #[default]
    Auto,
    /// `--attached`: an Attached engine in this process, whatever runs.
    Attached,
    /// `--daemon`: the Daemon, started when none runs; its refusal ends the
    /// command.
    Daemon,
}

// A hand-written command's `--attached` and `--daemon`, as every generated
// command takes them. Plain comments: a doc comment would become the help
// of every command that flattens it.
#[expect(
    missing_docs,
    reason = "a doc comment would become the help of every command that flattens it"
)]
#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct EngineFlags {
    /// Runs the call on an Attached engine in this process, even when a
    /// Daemon runs.
    #[arg(long, conflicts_with = "daemon")]
    pub attached: bool,
    /// Runs the call on the Daemon of the major, starting it if none runs;
    /// its refusal ends the command.
    #[arg(long)]
    pub daemon: bool,
}

impl EngineFlags {
    /// The engine they ask for.
    pub fn choice(self) -> Choice {
        if self.attached {
            Choice::Attached
        } else if self.daemon {
            Choice::Daemon
        } else {
            Choice::Auto
        }
    }
}

/// What the command's call needs of its engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    /// Its value outlives the command, as a value-bound command's or an
    /// opener's does: a long-lived engine, the Daemon.
    Lasting,
    /// Nothing outlives the command.
    Passing,
}

/// The engine a command runs on: what its command line chose, and the
/// executable's machine, whose Daemon it reaches.
pub struct EngineChoice<'a> {
    /// The command line's choice.
    pub choice: Choice,
    /// What its call needs.
    pub lifetime: Lifetime,
    /// The executable's machine, through whose one Daemon client the call
    /// reaches the Daemon.
    pub machine: &'a Machine<'a>,
    /// Prints a warning, such as the refusal a command falls back from.
    pub warn: &'a dyn Fn(&str),
}

impl<'a> EngineChoice<'a> {
    /// The engine of a command whose value does not outlive it, as
    /// `choice` chooses: the Daemon when one runs or `--daemon` is given,
    /// else an Attached engine; refusals warned of through `warn`.
    pub fn passing(choice: Choice, machine: &'a Machine<'a>, warn: &'a dyn Fn(&str)) -> Self {
        Self {
            choice,
            lifetime: Lifetime::Passing,
            machine,
            warn,
        }
    }
}

/// Receives each notification a followed call sends, by its method and
/// params, and answers how many credits printing it used; `None` once the
/// command can print nothing more, as when stdout takes no more bytes: the
/// call is then cancelled, and the command ends once the engine answered.
pub type Follower<'a> = &'a mut dyn FnMut(&str, &Value) -> Option<u32>;

/// Receives each answer of a command's calls, and answers the call the
/// command makes next on the same Connection, such as the next page of a
/// call that answers page by page, or `None` when the answer is the last.
pub type Pager<'a> = &'a mut dyn FnMut(&Value) -> Option<Next>;

/// Answers, at the command's first interrupt, the call that stops what it
/// started in place of `$/cancel`, such as a crawl's `run.stop`, which
/// checkpoints its Run; `None` to cancel as any call is.
pub type Stopper<'a> = &'a mut dyn FnMut() -> Option<Next>;

/// A call a command makes after another on the same Connection.
pub struct Next {
    /// The operation.
    pub method: &'static str,
    /// Its params.
    pub params: Value,
    /// Whether `$/cancel` stops it.
    pub cancellable: bool,
    /// Whether it is a sequence whose notifications the command's follower
    /// receives, granted credits as it uses them.
    pub followed: bool,
}

/// The one call a command makes, or, for a call that answers page by page,
/// the calls of its pages, on one Connection.
pub struct CommandCall<'a> {
    /// The operation.
    pub method: &'a str,
    /// Its params.
    pub params: Value,
    /// Whether `$/cancel` stops it.
    pub cancellable: bool,
    /// For a sequence, what receives what it sends, granted credits as it
    /// uses them.
    pub follower: Option<Follower<'a>>,
    /// For a command that makes more than one call, such as one that asks
    /// for page after page under `--follow`, what asks for the next.
    pub pager: Option<Pager<'a>>,
    /// For a call that takes a stream of values, where they come from.
    pub input: Option<Input<'a>>,
    /// For a command that stops what it started at its first interrupt,
    /// the call that stops it.
    pub stopper: Option<Stopper<'a>>,
}

impl<'a> CommandCall<'a> {
    /// The one call of `operation` with `params`, which nothing follows.
    pub fn of(operation: &'a Operation, params: Value) -> Self {
        Self {
            method: operation.name,
            params,
            cancellable: operation.cancellable,
            follower: None,
            pager: None,
            input: None,
            stopper: None,
        }
    }
}

/// How a call, or a conversation of several, ended.
pub enum Answer<T = Value> {
    /// Its result.
    Result(T),
    /// The engine's error, or its refusal of `hello`.
    Error(ErrorObject),
    /// Under `--daemon`, the Daemon's refusal of `hello` by Product or by
    /// protocol version, its `fix` naming this executable's `daemon
    /// restart`: the command exits [`exit_codes::DAEMON_REFUSED`].
    Refused(ErrorObject),
    /// No call was made, for the reason its Error code says: no Daemon
    /// could be reached (`daemon_unreachable`), a `GOODFETCH_URL` or
    /// `GOODFETCH_TOKEN` it cannot take (`setting_invalid`), or an Attached
    /// engine that took no Connection, a bug (`internal_error`). It prints
    /// as an error does, naming no operation.
    Unanswered(ErrorObject),
    /// The command was interrupted, or sent `SIGTERM`, and its call
    /// cancelled when it could be.
    Interrupted(Interrupt),
}

impl<T> Answer<T> {
    /// Its result, or how the call failed.
    pub fn into_result(self) -> Result<T, Failed> {
        match self {
            Self::Result(value) => Ok(value),
            Self::Error(error) => Err(Failed::Error(error)),
            Self::Refused(error) => Err(Failed::Refused(error)),
            Self::Unanswered(error) => Err(Failed::Unanswered(error)),
            Self::Interrupted(interrupt) => Err(Failed::Interrupted(interrupt)),
        }
    }
}

impl<T> From<Result<T, Failed>> for Answer<T> {
    fn from(ended: Result<T, Failed>) -> Self {
        match ended {
            Ok(value) => Self::Result(value),
            Err(Failed::Error(error)) => Self::Error(error),
            Err(Failed::Refused(error)) => Self::Refused(error),
            Err(Failed::Unanswered(error)) => Self::Unanswered(error),
            Err(Failed::Interrupted(interrupt)) => Self::Interrupted(interrupt),
        }
    }
}

/// Calls `call` on the engine `reach` chooses: the Daemon, or an Attached
/// engine in this process, `engine` on `dependencies`; either opened by a
/// Client that needs `needs`, on a runtime whose threads the machine's
/// settings choose.
///
/// # Panics
///
/// If Tokio cannot build its runtime.
pub fn call(
    engine: &Engine,
    dependencies: Dependencies,
    needs: Product,
    reach: &EngineChoice<'_>,
    call: CommandCall<'_>,
) -> Answer {
    let reads = call.reads();
    on(
        engine,
        dependencies,
        needs,
        reach,
        reads,
        async move |link: &mut Link, redirect: Option<DaemonRedirectConfig>| {
            run_call(link, call, redirect).await
        },
    )
}

/// Holds `conversation`, several calls and what they send, over one
/// Connection to the engine `reach` chooses, as [`call`] chooses it for a
/// command's one call, and answers what it ended with, or how it failed. It
/// reads what a person types on a blocking thread, which its runtime does
/// not wait for at its end.
///
/// # Panics
///
/// If Tokio cannot build its runtime.
pub(super) fn converse<T>(
    engine: &Engine,
    dependencies: Dependencies,
    needs: Product,
    reach: &EngineChoice<'_>,
    conversation: impl AsyncFnOnce(&mut Link) -> Result<T, Failed>,
) -> Result<T, Failed> {
    on(
        engine,
        dependencies,
        needs,
        reach,
        true,
        async move |link: &mut Link, _redirect: Option<DaemonRedirectConfig>| {
            Answer::from(conversation(link).await)
        },
    )
    .into_result()
}

/// Runs `conversation` over one Connection to the engine `reach` chooses,
/// opened by a Client that needs `needs`, on a runtime whose end waits for
/// its blocking work unless it `reads` values on a blocking thread.
///
/// # Panics
///
/// If Tokio cannot build its runtime.
fn on<T, F>(
    engine: &Engine,
    dependencies: Dependencies,
    needs: Product,
    reach: &EngineChoice<'_>,
    reads: bool,
    conversation: F,
) -> Answer<T>
where
    F: AsyncFnOnce(&mut Link, Option<DaemonRedirectConfig>) -> Answer<T>,
{
    // Settings it cannot read leave their defaults here: the engine, or
    // the Daemon, refuses the call with their Error code.
    let threads = Threads::of(reach.machine.settings().ok());
    let attached = |conversation: F| {
        on_attached(
            engine,
            dependencies,
            needs,
            threads,
            reads,
            async move |link| conversation(link, None).await,
        )
    };
    let start = match (reach.choice, reach.lifetime) {
        (Choice::Attached, _) => return attached(conversation),
        (Choice::Daemon, _) | (Choice::Auto, Lifetime::Lasting) => true,
        (Choice::Auto, Lifetime::Passing) => false,
    };
    let runtime = runtime::multi_thread(threads);
    let wanted = Wanted {
        start,
        remote: true,
        needs,
    };
    let (mut link, found) = match reach.machine.open_daemon(
        &runtime,
        &wanted,
        Interrupts::listening,
    ) {
        Ok(Some(opened)) => opened,
        Ok(None) => {
            drop(runtime);
            return attached(conversation);
        }
        Err(NotOpened::Interrupted(interrupt)) => return Answer::Interrupted(interrupt),
        Err(NotOpened::Refused(refusal)) => return Answer::Error(refusal),
        Err(NotOpened::Failed(failure)) => return Answer::Unanswered(failure.into_error()),
        Err(NotOpened::RefusedByProductOrVersion(refusal)) => {
            // An Attached engine stops with the command, so a value
            // that outlives it cannot run on one.
            if reach.choice == Choice::Daemon || reach.lifetime == Lifetime::Lasting {
                return Answer::Refused(refusal);
            }
            (reach.warn)(&format!(
                "the Daemon refused this command, which runs on an Attached engine instead: {} {}",
                refusal.message,
                refusal.data.details["fix"].as_str().unwrap_or_default()
            ));
            drop(runtime);
            return attached(conversation);
        }
    };
    let ca_file = match &found.target {
        DaemonTarget::Tls {
            ca_file: Some(path),
            ..
        } => Some(path.clone()),
        _ => crate::discovery::ca_file_of(reach.machine.environment),
    };
    let connect_timeout =
        match crate::discovery::resolve_project_connect_timeout(std::env::current_dir()) {
            Ok(timeout) => timeout,
            Err(error) => {
                (reach.warn)(&format!(
                    "ignoring invalid project `timeout.connect` for Daemon redirects: {error}"
                ));
                ConnectTimeout::default()
            }
        };
    let redirect = Some(DaemonRedirectConfig {
        ca_file,
        connect_timeout,
        hello: hello(reach.machine.identity, needs, Some(&found.token)),
    });
    let answer = runtime.block_on(async {
        let answer = conversation(&mut link, redirect).await;
        link.close().await;
        answer
    });
    end(runtime, reads);
    match answer {
        // The call in flight, the command's own or a later one on the same
        // Connection, is the one whose answer is lost.
        Answer::Unanswered(_) => Answer::Error(super::link::connection_lost_at(
            &found.target,
            link.method(),
        )),
        answer => answer,
    }
}

/// Runs `conversation` on an Attached engine in this process, `engine` on
/// `dependencies` and a runtime of `threads`, opened by a Client that
/// needs `needs`; the runtime ends as [`on`]'s does.
///
/// # Panics
///
/// If Tokio cannot build its runtime.
fn on_attached<T>(
    engine: &Engine,
    dependencies: Dependencies,
    needs: Product,
    threads: Threads,
    reads: bool,
    conversation: impl AsyncFnOnce(&mut Link) -> Answer<T>,
) -> Answer<T> {
    let runtime = runtime::multi_thread(threads);
    let hello = hello(engine.identity(), needs, None);
    let (network, dialer) = transport::in_memory();
    let answer = runtime.block_on(async {
        let client = async {
            match dialer.connect().await {
                Ok(connection) => exchange(connection, &hello, conversation).await,
                Err(error) => Answer::Unanswered(exit_codes::internal(format!(
                    "The Attached engine took no Connection: {error}."
                ))),
            }
        };
        let (served, answer) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        match (served, answer) {
            (Err(error), Answer::Unanswered(_)) => Answer::Unanswered(exit_codes::internal(
                format!("The Attached engine failed: {error}."),
            )),
            (_, answer) => answer,
        }
    });
    end(runtime, reads);
    answer
}

/// Ends the runtime of a command's call once the call ended: waiting for
/// its blocking work, unless the call `reads` values on a blocking thread
/// that only new input wakes, such as stdin's, which an ended call no
/// longer waits for.
fn end(runtime: tokio::runtime::Runtime, reads: bool) {
    if reads {
        runtime.shutdown_background();
    } else {
        drop(runtime);
    }
}

impl CommandCall<'_> {
    /// Whether its values are read as they come, on a blocking thread.
    fn reads(&self) -> bool {
        matches!(
            self.input,
            Some(Input {
                values: Values::Read(_),
                ..
            })
        )
    }
}

/// Opens `connection` with `hello`, then runs `conversation`, and closes
/// the Connection once it ended, which stops the Attached engine.
async fn exchange<T>(
    connection: Connection,
    hello: &HelloParams,
    conversation: impl AsyncFnOnce(&mut Link) -> Answer<T>,
) -> Answer<T> {
    let mut link = Link::of(connection, Interrupts::listening());
    let answer = match link.hello(hello).await {
        Ok(()) => conversation(&mut link).await,
        Err(Opening::Interrupted(interrupt)) => Answer::Interrupted(interrupt),
        Err(Opening::Refused(error) | Opening::HandOver(error)) => Answer::Error(error),
        Err(Opening::Gone | Opening::Unreachable) => closed(HELLO),
    };
    link.close().await;
    // The call was made: an Attached engine that ended it unanswered fails
    // it, as a bug does.
    match answer {
        Answer::Unanswered(error) => Answer::Error(error),
        answer => answer,
    }
}

struct CallStart<'a> {
    id: i64,
    method: &'a str,
    params: Value,
    cancellable: bool,
    credited: bool,
    is_stream_redirect: bool,
}

fn link_dropped(peer_label: Option<&str>, method: &str) -> Answer {
    match peer_label {
        Some(url) => Answer::Error(connection_lost_at(&url, method)),
        None => closed(method),
    }
}

/// Makes the call on the opened Connection and reads its answer; for a
/// command that makes more than one call, makes each next call the
/// pager asks for, and answers the last one's answer. At its first
/// interrupt, a command whose stopper gives a call makes it and ends
/// once it is answered; any other cancels its call when it can. A
/// follower that can print nothing more has its call cancelled, and the
/// command then ends with whatever the engine answers. An error whose
/// id is null, the engine's answer to a message it could not read, such
/// as one past its size limit, ends the command with that error: no
/// answer to the call in flight follows it.
async fn run_call(
    link: &mut Link,
    mut call: CommandCall<'_>,
    redirect: Option<DaemonRedirectConfig>,
) -> Answer {
    let params = std::mem::take(&mut call.params);
    // A call that takes a stream grants the credits itself, and a
    // command that makes more than one call credits only those its
    // pager says are followed.
    let credited = call.follower.is_some() && call.input.is_none() && call.pager.is_none();
    let readers = TaskOwner::root(BlockingPolicy::Threads);
    if let Some(Input {
        values: Values::Read(read),
        ..
    }) = call.input.as_mut()
    {
        read.start(&readers);
    }
    let start = CallStart {
        id: CALL_ID,
        method: call.method,
        params,
        cancellable: call.cancellable,
        credited,
        is_stream_redirect: false,
    };
    run_call_on_link(link, &mut call, start, redirect.as_ref(), None).await
}

#[expect(
    clippy::too_many_lines,
    reason = "single protocol loop drives primary and single-hop redirected CLI calls with shared interrupt, input, paging, and credit state"
)]
async fn run_call_on_link(
    link: &mut Link,
    call: &mut CommandCall<'_>,
    start: CallStart<'_>,
    redirect: Option<&DaemonRedirectConfig>,
    peer_label: Option<&str>,
) -> Answer {
    let mut id = start.id;
    let mut method = start.method;
    link.set_method(method);
    let mut cancellable = start.cancellable;
    let mut credited = start.credited;
    let run_id_for_error = start
        .params
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut saved_params = redirect.map(|_| start.params.clone());
    if !link.send(&request(id, method, start.params)).await {
        return link_dropped(peer_label, method);
    }
    if credited && !link.credit(id, CREDITS).await {
        return link_dropped(peer_label, method);
    }
    // Once the follower printed nothing more, what the call sends is
    // no longer given it.
    let mut abandoned = false;
    let mut cancelled = None;
    // The stopping call, once the first interrupt made one.
    let mut stopping: Option<(i64, Interrupt)> = None;
    // The credits the stream's call granted that its values have not
    // spent yet, and whether its last values were sent.
    let mut owed: usize = 0;
    let mut input_ended = false;
    let mut input_sent = false;
    let mut items_received = false;
    let mut last_read: Option<LastRead> = None;

    loop {
        let wants_values = owed > 0 && !input_ended && cancelled.is_none() && stopping.is_none();
        match link
            .next_or_input(ready_values(call.input.as_mut(), owed), wants_values)
            .await
        {
            Turn::Interrupted(interrupt_now) => {
                if cancelled.is_some() || stopping.is_some() {
                    return Answer::Interrupted(interrupt_now);
                }
                if let Some(stop) = call.stopper.as_mut().and_then(|stopper| stopper()) {
                    let stop_id = id + 1;
                    if !link.send(&request(stop_id, stop.method, stop.params)).await {
                        return Answer::Interrupted(interrupt_now);
                    }
                    stopping = Some((stop_id, interrupt_now));
                    continue;
                }
                if !cancellable {
                    return Answer::Interrupted(interrupt_now);
                }
                let cancel = notification(
                    CANCEL,
                    &CancelParams {
                        id: RequestId::Number(id),
                    },
                );
                if !link.send(&cancel).await {
                    return Answer::Interrupted(interrupt_now);
                }
                cancelled = Some(interrupt_now);
            }
            Turn::Input((values, end)) => {
                owed = owed.saturating_sub(values.len());
                input_ended = end;
                let Some(input) = call.input.as_ref() else {
                    continue;
                };
                input_sent = true;
                let mut batch = Map::new();
                batch.insert("id".to_owned(), Value::from(id));
                batch.insert(input.field.to_owned(), Value::Array(values));
                batch.insert("end".to_owned(), Value::Bool(end));
                if !link.send(&notification(input.method, &batch)).await {
                    return link_dropped(peer_label, method);
                }
            }
            Turn::Message(message) => match message {
                None => return link_dropped(peer_label, method),
                // The engine could not read a message the command
                // sent, so the call it belongs to is never answered.
                Some(Message::Error(failure)) if failure.id.is_none() => {
                    return match stopping.map(|(_, interrupt)| interrupt).or(cancelled) {
                        Some(interrupt) => Answer::Interrupted(interrupt),
                        None => Answer::Error(failure.error),
                    };
                }
                // The stopping call's answer, whatever it is, ends the
                // command as interrupted.
                Some(Message::Response(response))
                    if stopping
                        .is_some_and(|(stop_id, _)| response.id == RequestId::Number(stop_id)) =>
                {
                    return Answer::Interrupted(
                        stopping.map_or(Interrupt::Interrupted, |(_, interrupt)| interrupt),
                    );
                }
                Some(Message::Error(failure))
                    if stopping.is_some_and(|(stop_id, _)| {
                        failure.id == Some(RequestId::Number(stop_id))
                    }) =>
                {
                    return Answer::Interrupted(
                        stopping.map_or(Interrupt::Interrupted, |(_, interrupt)| interrupt),
                    );
                }
                // While it stops, the command's own calls are no longer
                // read.
                Some(_) if stopping.is_some() => {}
                Some(Message::Response(response)) if response.id == RequestId::Number(id) => {
                    if let Some(interrupt) = cancelled {
                        return Answer::Interrupted(interrupt);
                    }
                    if (start.is_stream_redirect || method == EVENTS_SUBSCRIBE.name)
                        && response.result.get("redirect").is_some()
                        && let Ok(SubscriptionEnded {
                            redirect: Some(StreamRedirect { url, owner }),
                        }) = serde_json::from_value::<SubscriptionEnded>(response.result.clone())
                    {
                        let run_id = saved_params
                            .as_ref()
                            .and_then(|p| p.get("run_id").and_then(Value::as_str))
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                            .or_else(|| run_id_for_error.clone());
                        let message = if peer_label.is_some() {
                            format!(
                                "The event Subscription redirected a second time to Group member `{owner}`."
                            )
                        } else {
                            format!("The event Subscription redirected to Group member `{owner}`.")
                        };
                        let fallback_error =
                            stream_redirect_error(run_id.as_deref(), &owner, &url, message);
                        let Some(cfg) = redirect else {
                            return Answer::Error(fallback_error);
                        };
                        if run_id.is_none() {
                            return Answer::Error(fallback_error);
                        }
                        let mut next_params = saved_params.take().unwrap_or(Value::Null);
                        if let Some(after) = last_read.take()
                            && let Some(map) = next_params.as_object_mut()
                            && let Ok(val) = serde_json::to_value(after)
                        {
                            map.insert("after".to_owned(), val);
                        }
                        return follow_redirected_call(
                            link,
                            cfg,
                            call,
                            &url,
                            &fallback_error,
                            CallStart {
                                id: REDIRECT_CALL_ID,
                                method,
                                params: next_params,
                                cancellable,
                                credited,
                                is_stream_redirect: true,
                            },
                        )
                        .await;
                    }
                    let next = call
                        .pager
                        .as_mut()
                        .and_then(|pager| pager(&response.result));
                    let Some(next) = next else {
                        return Answer::Result(response.result);
                    };
                    id += 1;
                    method = next.method;
                    link.set_method(next.method);
                    cancellable = next.cancellable;
                    items_received = false;
                    last_read = None;
                    saved_params = redirect.map(|_| next.params.clone());
                    if !link.send(&request(id, method, next.params)).await {
                        return link_dropped(peer_label, method);
                    }
                    credited = next.followed && call.follower.is_some();
                    if credited && !link.credit(id, CREDITS).await {
                        return link_dropped(peer_label, method);
                    }
                }
                Some(Message::Error(failure)) if failure.id == Some(RequestId::Number(id)) => {
                    if let Some(interrupt) = cancelled {
                        return Answer::Interrupted(interrupt);
                    }
                    if !items_received
                        && !input_sent
                        && (method != EVENTS_SUBSCRIBE.name || run_id_for_error.is_some())
                        && let Some(cfg) = redirect
                        && let Some(advertise_url) = run_moved_advertise_url(&failure.error)
                        && let Some(retry_params) = saved_params.take()
                    {
                        let url = advertise_url.to_owned();
                        return follow_redirected_call(
                            link,
                            cfg,
                            call,
                            &url,
                            &failure.error,
                            CallStart {
                                id: REDIRECT_CALL_ID,
                                method,
                                params: retry_params,
                                cancellable,
                                credited,
                                is_stream_redirect: false,
                            },
                        )
                        .await;
                    }
                    return Answer::Error(failure.error);
                }
                Some(Message::Notification(sent)) => {
                    let params = sent.params.unwrap_or(Value::Null);
                    if params["id"] != id {
                        continue;
                    }
                    if call.input.is_some() && sent.method == CREDIT {
                        let credits = params["credits"].as_u64().unwrap_or(0);
                        owed = owed.saturating_add(usize::try_from(credits).unwrap_or(usize::MAX));
                        continue;
                    }
                    if abandoned {
                        continue;
                    }
                    if redirect.is_some()
                        && method == EVENTS_SUBSCRIBE.name
                        && sent.method == EVENTS
                        && let Ok(batch) = serde_json::from_value::<EventBatch>(params.clone())
                        && let (Some(last), Some(instance)) =
                            (batch.events.last(), link.engine_instance())
                    {
                        last_read = Some(LastRead {
                            engine_instance: instance.clone(),
                            position: last.position,
                        });
                    }
                    let Some(follower) = call.follower.as_mut() else {
                        continue;
                    };
                    items_received = true;
                    if let Some(used) = follower(&sent.method, &params) {
                        if credited && used > 0 && !link.credit(id, used).await {
                            return link_dropped(peer_label, method);
                        }
                    } else {
                        // It prints nothing more: the call stops, and
                        // its answer ends the command.
                        abandoned = true;
                        let cancel = notification(
                            CANCEL,
                            &CancelParams {
                                id: RequestId::Number(id),
                            },
                        );
                        if !cancellable || !link.send(&cancel).await {
                            return link_dropped(peer_label, method);
                        }
                    }
                }
                Some(_) => {}
            },
        }
    }
}

async fn follow_redirected_call(
    primary: &mut Link,
    cfg: &DaemonRedirectConfig,
    call: &mut CommandCall<'_>,
    advertise_url: &str,
    original_error: &ErrorObject,
    start: CallStart<'_>,
) -> Answer {
    let mut redirected = match open_redirected_link(
        cfg,
        primary.take_interrupts(),
        advertise_url,
        original_error,
        &start.params,
    )
    .await
    {
        Ok(link) => link,
        Err(failed) => {
            let (answer, interrupts) = *failed;
            primary.restore_interrupts(interrupts);
            return answer;
        }
    };
    let answer = Box::pin(run_call_on_link(
        &mut redirected,
        call,
        start,
        None,
        Some(advertise_url),
    ))
    .await;
    redirected.close().await;
    primary.restore_interrupts(redirected.take_interrupts());
    answer
}

/// The answer of a call whose Connection ended before `method` was
/// answered: a Daemon's call fails with `connection_lost`; an Attached
/// engine never ends it first but by a bug.
fn closed<T>(method: &str) -> Answer<T> {
    Answer::Unanswered(unanswered(method))
}
