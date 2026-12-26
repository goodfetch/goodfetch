//! An Attached engine a test drives over stdio (ADRs 0024 and 0062): a
//! Product's executable run as `attached-engine` under the test's
//! environment, its stdout read through `StrictStdout`, so a log line there
//! fails the test, and each message it sends read as one of the protocol's
//! (ADR 0038). When it is killed or dropped while it runs rather than
//! ended by the test, it records the calls it read answered in the test's
//! answer record: the killed engine's log loses the dispatch records its
//! writer's thread had not written yet (ADR 0122), which the exercise audit
//! reads (#1779). An engine that writes no JSON log, such as one refusing
//! its configuration, is ended with [`Attached::finish_unlogged`], which
//! records them too (#1635). Dropped while it runs, its input ends and the drop waits,
//! up to the message deadline, for it to exit, so the test's teardown finds
//! it gone (ADR 0069).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::time::Duration;

use goodfetch_protocol::cli::ATTACHED_ENGINE;
use goodfetch_protocol::events::EVENTS_SUBSCRIBE;
use goodfetch_protocol::jsonrpc::Message;
use goodfetch_test_support::{
    AnsweredCalls, MESSAGE_DEADLINE, Process, StrictStdout, TestEnv, record_command_in,
};
use serde_json::{Map, Value, json};

use crate::exchange::{handler_reply, reply_id, reply_to};
use crate::hello::Hello;

/// The operation that starts a crawl, which [`Attached::send`] declares its
/// default Datasets on. Spelled here: Collie's tests take this crate, and no
/// crate outside Foxhound's names the `foxhound` module (ADR 0099).
const CRAWL_START: &str = "crawl.start";

/// An operation that resumes a Run with settings of its own, which
/// [`Attached::send`] gives its default settings as it does a `crawl.start`.
const RUN_RESUME: &str = "run.resume";
/// The other operation that resumes a Run with settings of its own.
const RUN_RETRY_FAILED: &str = "run.retry_failed";

/// A running Attached engine, started in a test's setup.
pub struct Attached {
    process: Process,
    stdin: Option<ChildStdin>,
    stdout: StrictStdout,
    /// The engine instance its `hello` named, once [`Attached::open`] said
    /// it.
    engine_instance: Value,
    /// The Datasets a `crawl.start` that declares none declares, if any.
    declared_by_default: Vec<String>,
    /// The settings each call that takes a Run's settings takes when it
    /// does not set them, nested by key.
    settings_by_default: Map<String, Value>,
    /// The test's folder, which holds its answer and command records.
    folder: PathBuf,
    answered: AnsweredCalls,
    /// Whether the engine exited by itself, its log written whole.
    exited: bool,
}

impl Attached {
    /// Starts `executable`'s Attached engine, its `log.level` at `trace`,
    /// each message awaited for up to [`MESSAGE_DEADLINE`].
    pub fn start(env: &TestEnv, executable: impl AsRef<OsStr>) -> Self {
        Self::start_with(env, executable, MESSAGE_DEADLINE, |_| {})
    }

    /// Starts it as [`Attached::start`] does after `configure` changed its
    /// command, such as its environment, each message awaited for up to
    /// `deadline`, as a call that launches a browser needs.
    pub fn start_with(
        env: &TestEnv,
        executable: impl AsRef<OsStr>,
        deadline: Duration,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        Self::start_logging(env, executable, deadline, "trace", configure)
    }

    /// Starts it as [`Attached::start_with`] does, its `log.level` at
    /// `level` rather than `trace`.
    pub fn start_logging(
        env: &TestEnv,
        executable: impl AsRef<OsStr>,
        deadline: Duration,
        level: &str,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        env.log_level(level);
        let mut command = env.process_command(executable);
        command.arg(ATTACHED_ENGINE);
        configure(&mut command);
        Self::started(env, deadline, &mut command)
    }

    /// Starts `command`, which runs a Product's `attached-engine` as its
    /// last arguments, such as inside a cgroup a service manager made or a
    /// mount namespace of its own, its `log.level` at `trace`, each message
    /// awaited for up to `deadline`.
    ///
    /// # Panics
    ///
    /// When the command does not start.
    pub fn spawned(env: &TestEnv, deadline: Duration, command: &mut Command) -> Self {
        env.log_level("trace");
        Self::started(env, deadline, command)
    }

    /// Starts `command` under the `log.level` the test's user configuration
    /// holds.
    fn started(env: &TestEnv, deadline: Duration, command: &mut Command) -> Self {
        command.stderr(Stdio::piped());
        let process = env.spawn(command).expect("the Attached engine starts");
        let stdin = process.child().stdin.take();
        let stdout = StrictStdout::of(&process)
            .expect("the Attached engine's stdout and stderr are piped")
            .within(deadline);
        Self {
            process,
            stdin,
            stdout,
            engine_instance: Value::Null,
            declared_by_default: Vec::new(),
            settings_by_default: Map::new(),
            folder: env.folder().to_owned(),
            answered: AnsweredCalls::default(),
            exited: false,
        }
    }

    /// The same engine, a `crawl.start` sent through it that declares no
    /// Dataset declaring `datasets`, with no schema or key (ADR 0103).
    #[must_use]
    pub fn declaring_by_default(mut self, datasets: &[&str]) -> Self {
        self.declared_by_default = datasets.iter().map(|name| (*name).to_owned()).collect();
        self
    }

    /// The same engine, each call sent through it that takes a Run's
    /// settings, a `crawl.start`, a `run.resume` or a `run.retry_failed`,
    /// taking each key of `settings`, nested by key, that it does not set
    /// itself: the site a test's crawls fetch, such as its forced tier and
    /// its hosts' addresses.
    #[must_use]
    pub fn settings_by_default(mut self, settings: &Value) -> Self {
        self.settings_by_default = settings.as_object().cloned().unwrap_or_default();
        self
    }

    /// Says `hello` and answers the engine's reply, keeping the engine
    /// instance it names for [`Attached::subscribe_from_start`].
    ///
    /// # Panics
    ///
    /// When the engine closes before replying.
    pub fn open(&mut self, hello: &Hello) -> Value {
        let message = hello.message();
        self.send(&message);
        let reply = reply_to(&message["id"], || self.next()).expect("the engine replies to hello");
        self.engine_instance = reply["result"]["engine_instance"].clone();
        reply
    }

    /// Sends `message`.
    ///
    /// # Panics
    ///
    /// When the engine's input is closed already.
    pub fn send(&mut self, message: &Value) {
        let mut message = message.clone();
        if !self.declared_by_default.is_empty()
            && message["method"] == CRAWL_START
            && message["params"].get("datasets").is_none()
        {
            message["params"]["datasets"] = self
                .declared_by_default
                .iter()
                .map(|name| json!({ "name": name }))
                .collect();
        }
        if !self.settings_by_default.is_empty()
            && [CRAWL_START, RUN_RESUME, RUN_RETRY_FAILED]
                .iter()
                .any(|method| message["method"] == **method)
        {
            for (group, keys) in &self.settings_by_default {
                for (key, value) in keys.as_object().into_iter().flatten() {
                    let set = &mut message["params"]["settings"][group];
                    if set.get(key).is_none() {
                        set[key] = value.clone();
                    }
                }
            }
        }
        self.answered.sent(&message);
        self.write_line(serde_json::to_vec(&message).expect("invariant: a message serializes"));
    }

    /// Sends `text`, one message's JSON text, as written: its members keep
    /// the order the test wrote them in, which a [`Value`] would sort.
    ///
    /// # Panics
    ///
    /// When `text` is no JSON or the engine's input is closed already.
    pub fn send_text(&mut self, text: &str) {
        let message: Value = serde_json::from_str(text).expect("a message is JSON");
        self.answered.sent(&message);
        self.write_line(text.as_bytes().to_vec());
    }

    /// Writes `message` and the newline that ends it to the engine's input,
    /// in one write.
    fn write_line(&mut self, mut message: Vec<u8>) {
        message.push(b'\n');
        let stdin = self.stdin.as_mut().expect("the engine's input is open");
        stdin
            .write_all(&message)
            .and_then(|()| stdin.flush())
            .expect("the engine reads its input");
    }

    /// The next message, read as one of the protocol's (ADR 0038); `None`
    /// once the engine closed its stdout.
    ///
    /// # Panics
    ///
    /// When nothing comes within the deadline, a line is no JSON or no
    /// protocol message, or the engine logged on stdout.
    #[expect(
        clippy::should_implement_trait,
        reason = "each read waits up to the deadline and panics past it, which an Iterator's `next` would hide"
    )]
    pub fn next(&mut self) -> Option<Value> {
        let message = self
            .stdout
            .try_next()
            .unwrap_or_else(|error| panic!("{error}"))?;
        serde_json::from_value::<Message>(message.clone())
            .unwrap_or_else(|error| panic!("not a protocol message ({error}): {message}"));
        self.answered.read(&message);
        Some(message)
    }

    /// Sends the call `id` of `method` with `params` and answers its reply,
    /// skipping any intervening notifications or requests.
    ///
    /// # Panics
    ///
    /// When the engine closes before replying to `id`.
    pub fn ask(&mut self, id: impl Into<Value>, method: &str, params: &Value) -> Value {
        let id = id.into();
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        reply_to(&id, || self.next())
            .unwrap_or_else(|| panic!("the engine closed before replying to `{method}` (id {id})"))
    }

    /// Sends each of `calls`, its id, its method's name and its params,
    /// before reading any answer, so the engine runs them at the same time;
    /// answers each one's reply, in the order of `calls`.
    ///
    /// # Panics
    ///
    /// When the engine closes before replying to every call.
    pub fn at_once(&mut self, calls: &[(i64, &str, Value)]) -> Vec<Value> {
        for (id, method, params) in calls {
            self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        }
        let mut replies = BTreeMap::new();
        while replies.len() < calls.len() {
            let message = self.next().expect("the engine answers every call");
            if let Some(id) = reply_id(&message).and_then(Value::as_i64)
                && calls.iter().any(|(call_id, ..)| *call_id == id)
            {
                replies.insert(id, message);
            }
        }
        calls
            .iter()
            .map(|(id, ..)| replies.remove(id).expect("one reply per call"))
            .collect()
    }

    /// Sends the call `id`, answers each `crawl_request.handle` or
    /// `crawl_hook.handle` request with what `handler` makes of its params
    /// (none when it gives none), skips every other message, and answers the
    /// call's reply.
    ///
    /// # Panics
    ///
    /// When the engine closes before replying.
    pub fn call(
        &mut self,
        id: &str,
        method: &str,
        params: &Value,
        handler: &mut impl FnMut(&Value) -> Option<Value>,
    ) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self.next().expect("the engine closed before replying");
            if let Some(reply) = handler_reply(&message, handler) {
                self.send(&reply);
            } else if reply_id(&message).and_then(Value::as_str) == Some(id) {
                return message;
            }
        }
    }

    /// Whether the engine writes nothing on its stdout for `quiet`; a
    /// message written meanwhile is kept for the next read.
    pub fn is_quiet_for(&mut self, quiet: Duration) -> bool {
        self.stdout.is_quiet_for(quiet)
    }

    /// Subscribes to the event stream as the call `id`, from the start of
    /// the engine instance its `hello` named: it reads every event, even
    /// those of calls that answered before it was armed.
    pub fn subscribe_from_start(&mut self, id: &str) {
        let after = json!({ "engine_instance": self.engine_instance, "position": 0 });
        self.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": EVENTS_SUBSCRIBE.name, "params": { "after": after },
        }));
    }

    /// Waits for a governor sample that measured at least one browser process
    /// (`memory.browsers > 0`), cancelling its subscription once received so
    /// later `ask` calls see no leftover event notifications.
    ///
    /// # Panics
    ///
    /// When the engine closes before sending a matching sample or returns a
    /// JSON-RPC error on `events.subscribe`.
    pub fn wait_for_browser_sample(&mut self, id: &str) {
        self.wait_for_system_info(id, 1, |event| {
            event["data"]["memory"]["browsers"]
                .as_u64()
                .is_some_and(|browsers| browsers > 0)
        });
    }

    /// Waits for `samples` fresh `engine.system_info` notifications, cancelling
    /// its subscription once received so later calls see no leftover events.
    ///
    /// # Panics
    ///
    /// When the engine closes before sending `samples` notifications or
    /// returns a JSON-RPC error on `events.subscribe`.
    pub fn wait_for_governor_samples(&mut self, id: &str, samples: usize) {
        self.wait_for_system_info(id, samples, |_| true);
    }

    /// Subscribes to `engine.system_info` events as `id`, waits for `samples`
    /// events satisfying `matches`, and cancels the subscription before
    /// returning.
    fn wait_for_system_info(
        &mut self,
        id: &str,
        samples: usize,
        mut matches: impl FnMut(&Value) -> bool,
    ) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": EVENTS_SUBSCRIBE.name,
            "params": { "system_info": true },
        }));
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": 1 },
        }));
        let mut seen = 0;
        while seen < samples {
            let message = self.next().expect("the engine sends the governor sample");
            assert!(
                message.get("error").is_none(),
                "events.subscribe failed: {message}"
            );
            if message["method"] != "$/events" {
                continue;
            }
            seen += message["params"]["events"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|event| event["event"] == "engine.system_info" && matches(event))
                .count();
            if seen < samples {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": id, "credits": 1 },
                }));
            }
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        }));
        reply_to(&json!(id), || self.next()).expect("the engine answers the cancel");
    }

    /// The engine's process ID, which names its log file.
    pub fn pid(&self) -> u32 {
        self.process.child().id()
    }

    /// Kills the engine (`kill -9`, `TerminateProcess` on Windows) and
    /// waits for it to end, as a power cut or a crash ends it; the calls it
    /// answered go to the test's answer record.
    ///
    /// # Panics
    ///
    /// When it cannot be killed or reaped.
    pub fn kill(self) {
        self.process
            .stop()
            .expect("the engine is killed and reaped");
    }

    /// Ends the input and waits for the engine to exit, answering whatever
    /// it still sent and whether it exited successfully. Records
    /// `attached-engine` and its exit code in the test's command record,
    /// for the exercise audit (ADR 0072).
    pub fn finish(mut self) -> (Vec<Value>, bool) {
        self.end()
    }

    /// As [`Attached::finish`], answering only whether it exited
    /// successfully.
    pub fn finished(mut self) -> bool {
        self.end().1
    }

    /// As [`Attached::finish`], answering what it still sent and
    /// everything it wrote on stderr.
    pub fn finish_with_stderr(mut self) -> (Vec<Value>, String) {
        let (rest, _) = self.end();
        (rest, self.stdout.stderr_to_end())
    }

    /// As [`Attached::finish`], for an engine that writes no JSON log, such
    /// as one that refuses its configuration: the calls it answered also go
    /// to the test's answer record, which then stands in for the dispatch
    /// records its log would hold (#1635).
    ///
    /// # Panics
    ///
    /// When the answer record cannot be written.
    pub fn finish_unlogged(mut self) -> (Vec<Value>, bool) {
        let ended = self.end();
        self.answered
            .record_in(&self.folder)
            .expect("the test's answer record is written");
        ended
    }

    fn end(&mut self) -> (Vec<Value>, bool) {
        drop(self.stdin.take());
        let mut rest = Vec::new();
        while let Some(message) = self.next() {
            rest.push(message);
        }
        let status = self.process.child().wait().expect("the engine is reaped");
        self.exited = status.success();
        record_command_in(&self.folder, &[ATTACHED_ENGINE], status.code())
            .expect("the test's command record is written");
        (rest, self.exited)
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        // An Attached engine exits once its input ends and its Connection
        // closes. Dropped while it runs, it is waited for here, up to the
        // message deadline, so the test's teardown does not race its exit
        // (issue 2805). One still running then is left to the teardown,
        // which stops it and fails the test (ADR 0069). A test already
        // panicking skips the wait: its teardown stops what still runs.
        drop(self.stdin.take());
        if !std::thread::panicking() {
            // Best effort: a wait that fails leaves the engine to the teardown.
            let _ = self.process.wait_within(MESSAGE_DEADLINE);
        }
        // A folder already gone means the test's teardown ran, copying the
        // record that nothing can add to any more.
        if self.exited || !self.folder.is_dir() {
            return;
        }
        if let Err(error) = self.answered.record_in(&self.folder)
            && !std::thread::panicking()
        {
            panic!("the test's answer record cannot be written: {error}");
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod ask_reply_tests {
    use goodfetch_test_support::{MESSAGE_DEADLINE, TestEnv};
    use serde_json::json;

    use super::Attached;

    /// `Attached::ask` must match the JSON-RPC reply for its own `id`,
    /// skipping intervening notifications (`$/log`, `$/events`) and incoming
    /// engine requests that reuse the same `id`.
    #[test]
    fn ask_skips_intervening_notifications_and_same_id_engine_requests() {
        let env = TestEnv::new();
        let mut command = env.process_command("sh");
        command.args([
            "-ec",
            r#"
read -r call
echo '{"jsonrpc":"2.0","method":"$/log","params":{"level":"debug","target":"goodfetch::rpc::dispatch","message":"async notification"}}'
echo '{"jsonrpc":"2.0","id":7,"method":"route.handle","params":{"id":"route","route_id":"r1","page_id":"p1","request":{"url":"https://shop.test/","method":"GET","headers":{},"resource_type":"document","is_navigation_request":true}}}'
echo '{"jsonrpc":"2.0","id":7,"result":{"product":"collie","product_version":"0.0.0","protocol_version":"0.1","product_major":0}}'
cat > /dev/null
"#,
        ]);
        let mut engine = Attached::spawned(&env, MESSAGE_DEADLINE, &mut command);

        let reply = engine.ask(7, "engine.info", &json!({}));

        assert_eq!(
            reply,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "result": {
                    "product": "collie",
                    "product_version": "0.0.0",
                    "protocol_version": "0.1",
                    "product_major": 0,
                }
            })
        );
        assert_eq!(engine.finish(), (vec![], true));
    }
}
