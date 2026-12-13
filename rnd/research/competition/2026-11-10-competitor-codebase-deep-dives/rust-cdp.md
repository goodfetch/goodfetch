# Competitors: the Rust CDP libraries and agent-browser

Read 2026-11-10 on host `ubuntu-64gb-fsn1-1`. Nothing was built, run or measured.

**Citations.** `CO:` is `chromiumoxide@v0.9.1:`; `CH:` is `chromey@2.58.2 (registry copy, VCS sha 623c0df):src/`; `HC:` is `rust-headless-chrome@1.0.22:src/`; `AB:` is `agent-browser@v0.42.0:cli/src/`; `ABD:` is `agent-browser@v0.42.0:docs/content/docs/`. Goodfetch's side is quoted from the review's reports, as "reported": `PD` is `code/page-driver.md`, `CA` is `traces/collie-action.md`. Marks: **[code]** I read the code that does it, **[docs]** its own documentation says so, **[claim]** a figure it asserts.

**Method.** The LSP answered on a clone: `documentSymbol` on `mattsse__chromiumoxide/src/conn.rs` returned `Connection`, its six fields and `poll_next`. I used it once, then Read and `rg`. Read in full: chromiumoxide's `conn.rs`, `handler/{mod,target,frame,network,page,commandfuture,httpfuture,target_message_future,job,session,domworld}.rs`, `cmd.rs`, `listeners.rs`, `browser/mod.rs`, `chromiumoxide_types/src/lib.rs`, `chromiumoxide_cdp/{src/lib.rs,tests/generate.rs}`, `element.rs:1-330`; chromey's `conn.rs:1-1066`, `handler/mod.rs`, `listeners.rs:1-300`, `handler/{commandfuture,sender}.rs`, `handler/page.rs:1-200` and its click and execute parts, `handler/parallel/{mod,ids}.rs` and the head of `router.rs`; headless_chrome's three `transport/` files, `util.rs`, `types.rs:1-140`, and `tab/mod.rs` and `tab/element/mod.rs` on the click path; agent-browser's `native/cdp/client.rs:1-700`, `native/daemon.rs:1-670`, `native/interaction.rs` on the click path, `native/element.rs:1-60, 420-700, 1000-1135`, `native/actions.rs:2976-3110, 7012-7165`, `connection.rs:1225-1348`, and its README, `AGENTS.md`, and the docs pages cited.

## 1. Identity

| | chromiumoxide | chromey | headless_chrome | agent-browser |
|---|---|---|---|---|
| Repository | `mattsse/chromiumoxide` | `spider-rs/chromey` | `rust-headless-chrome/rust-headless-chrome` | `vercel-labs/agent-browser` |
| Read at | tag v0.9.1, `a7e2bb8`, 2026-02-25 | crates.io 2.58.2, VCS sha `623c0df` (date not in the registry copy). The clone's tag v2.46.39 (`7d109fe`, 2026-04-20) was not used: Spider 2.53.9 asks for `chromey = "2.54"` (`spider@v2.53.9:spider/Cargo.toml:123-129`) | tag 1.0.22, `0a5c307`, 2026-06-11 | tag v0.42.0, `e751995`, 2026-11-09 |
| Manifest version | 0.9.1 | 2.58.2; its library is still named `chromiumoxide` (`Cargo.toml` `[lib]`) | 1.0.22 | 0.42.0 (`package.json`, `cli/Cargo.toml`) |
| Licence | MIT OR Apache-2.0 | MIT OR Apache-2.0 | MIT | Apache-2.0 |
| Language, size (`wc -l`) | Rust; `src/` 9,938; `chromiumoxide_{pdl,types,fetcher}` 5,062; generated `chromiumoxide_cdp/src/cdp.rs` 111,037 | Rust; `src/` 29,401; generated `spider_chromiumoxide_cdp-0.7.9/src/cdp.rs` 112,865 | Rust; `src/` 7,896; protocol types generated into `OUT_DIR` at build | Rust; `cli/src/` 140,581, of which `native/actions.rs` 23,728 and `native/e2e_tests.rs` 16,849; a Next.js dashboard and docs site beside it |
| What it says it is | "Library for interacting with a chrome instance with the chrome devtools protocol" (`Cargo.toml`) | "Concurrent chrome devtools protocol automation library for Rust"; "Forked from chromiumoxide" (README) | "Control Chrome programmatically"; "the Rust equivalent of Puppeteer" (`lib.rs:1-3`) | "Browser automation CLI for AI agents" (`package.json`); "a native Rust CLI that gives an AI agent a browser it can drive one command at a time" (README:13) |

All four reach the browser over a **WebSocket on a debugging port**; `rg remote-debugging-pipe` finds nothing in any of them [code].

## 2. chromiumoxide v0.9.1

### How it is built

- **Process model.** A library inside the caller's Tokio runtime. `Browser::launch` or `Browser::connect` returns `(Browser, Handler)` (`CO:src/browser/mod.rs:80-144`, `:154-220`). The `Handler` is a `Stream` marked `#[must_use = "streams do nothing unless polled"]` (`CO:src/handler/mod.rs:53`); **the caller spawns the task that polls it** (README, Usage). Nothing else runs. [code]
- **Main types.** `Connection` owns the WebSocket, a `VecDeque<MethodCall>` of commands to write and the id counter (`CO:src/conn.rs:22-33`). `Handler` owns the `Connection`, `pending_commands: FnvHashMap<CallId, (PendingRequest, MethodId, Instant)>`, `targets: HashMap<TargetId, Target>`, `sessions: HashMap<SessionId, Session>`, `navigations`, the browser-level `EventListeners` and an eviction timer (`CO:src/handler/mod.rs:55-86`). Each `Target` owns a page's whole state: `FrameManager`, `NetworkManager`, `EmulationManager`, its init state machine, its listeners and the receiving end of its page's channel (`CO:src/handler/target.rs:66-95`). `Page` is `Arc<PageInner>`: target id, session id and an `mpsc::Sender<TargetMessage>` (`CO:src/handler/page.rs:69-74`). `Element` holds node ids and the `Arc<PageInner>` (`CO:src/element.rs:29-37`). [code]
- **Concurrency.** One task: the handler's `poll_next` drains the browser channel, then **visits every target** (removing it from the map, polling it, putting it back), then drains the socket, then checks the eviction timer, and loops while the socket yielded anything (`CO:src/handler/mod.rs:530-651`). No lock anywhere: all state belongs to that task. Channels: `Browser`→handler and `Page`→target are `futures::mpsc::channel(1)` (`CO:src/browser/mod.rs:131`, `:196`; `CO:src/handler/page.rs:50`); answers are `oneshot`; event listeners are `mpsc::unbounded` (`CO:src/page.rs:314`, `CO:src/browser/mod.rs:445`). Inside the handler the write queue, each target's `queued_events` and each listener's `queued_events` are unbounded `VecDeque`s (`CO:src/conn.rs:24`, `CO:src/handler/target.rs:88`, `CO:src/listeners.rs:128`). [code]
- **State.** In memory only. A panic in the handler task or a dropped `Handler` ends every page.
- **Sessions and targets.** Flat sessions: `Target.attachToTarget {flatten: true}` per page (`CO:src/handler/target.rs:332-341`); the session id is put on each command (`CO:src/handler/page.rs:79`). An event with a known session goes straight to its `Target` (`CO:src/handler/mod.rs:399-405`).
- **Typing.** Commands and events are Rust types generated from Chromium's PDL files by `chromiumoxide_pdl`; the output is **committed** (`chromiumoxide_cdp/src/cdp.rs`) and a test regenerates and compares it (`CO:chromiumoxide_cdp/tests/generate.rs:8-36`). There is no `build.rs`, though the README still says the crate "invoke[s] the generator during its build process". `Command` ties a params type to its `Response` type (`CO:chromiumoxide_types/src/lib.rs:47-55`); all events are one enum `CdpEvent` (`CO:chromiumoxide_cdp/src/cdp.rs:365`). [code]
- **Extension.** `Page::execute` takes any generated `Command` (`CO:src/page.rs:235-237`); `CustomEvent` lets a caller register an event type the PDL lacks (`CO:chromiumoxide_cdp/src/cdp.rs:11-21`). One Cargo feature of substance, the `fetcher`.

### One click end to end: `page.find_element(sel).await?.click().await?`

1. `Page::find_element` (`CO:src/page.rs:497-501`): **`DOM.getDocument`** (`:488-491`), **`DOM.querySelector`** (`CO:src/handler/page.rs:122-127`), then `Element::new`: **`DOM.describeNode`** with depth 100 and **`DOM.resolveNode`** (`CO:src/element.rs:40-58`).
2. `Element::click` (`CO:src/element.rs:269-273`): `scroll_into_view`, a **`Runtime.callFunctionOn`** that awaits an `IntersectionObserver` and scrolls when the ratio is not 1 (`:229-263`); `clickable_point`, **`DOM.getContentQuads`**, the centre of the first quad whose area exceeds 1 (`:142-160`).
3. `PageInner::click_with` (`CO:src/handler/page.rs:199-227`): three **`Input.dispatchMouseEvent`** (moved, pressed, released), each awaited.

**Nine commands, five once the `Element` is held.** Each takes this path:

- **Caller task:** a `oneshot`; `serde_json::to_value(cmd)` (encode 1, `CO:src/cmd.rs:62-73`); the sender and the session id cloned (`CO:src/handler/page.rs:79`); `sender.send(...).await` (`:462`). **Hand-off 1** to the handler task.
- **Handler task:** `Target::poll` moves the message to `queued_events` (`CO:src/handler/target.rs:433-438`); `on_target_message` → `submit_external_command` gives it the next id, pushes a `MethodCall` on the write queue and inserts the `oneshot` in `pending_commands` (`CO:src/handler/mod.rs:260-273`, `CO:src/conn.rs:59-82`). `start_send_next` runs `serde_json::to_string(&cmd)` (encode 2) and starts one WebSocket send; the next command waits for that flush (`CO:src/conn.rs:86-101`, `:117-125`).
- **Answer:** `serde_json::from_str::<Message<T>>` (`CO:src/conn.rs:133`) into an `#[serde(untagged)]` enum whose `Response.result` is a `serde_json::Value` (`CO:chromiumoxide_types/src/lib.rs:190-210`); `pending_commands.remove`, then the `oneshot` (`CO:src/handler/mod.rs:196-197`, `:243-245`). **Hand-off 2.** The caller runs `serde_json::from_value` into the typed return (`CO:src/cmd.rs:17-33`).

No durable write. Nothing is checked after the click.

### What makes it capable, and its weak points

- **One owner for everything a browser's pages share** (above). It buys: no lock, and frame, lifecycle and request state that any page method can ask the handler for with a message (`TargetMessage::{MainFrame, Url, GetExecutionContext, WaitForNavigation}`, `CO:src/handler/target.rs:439-517`). [code]
- **A full typed protocol.** 606 `impl Command` blocks (`rg -c`), builders, typed returns and typed events.
- **Lifecycle tracked in the handler.** A new target runs a chain of init commands one at a time (`CommandChain`, `CO:src/cmd.rs:138-156`): attach, `Page.enable`, `Page.getFrameTree`, `Page.setLifecycleEventsEnabled`, `Runtime.enable`, the utility world, `Network.enable`, `Security.setIgnoreCertificateErrors`, `Target.setAutoAttach`, `Performance.enable`, `Log.enable` (`CO:src/handler/frame.rs:215-238`, `:533-558`; `CO:src/handler/network.rs:59-71`; `CO:src/handler/target.rs:571-594`), and the page is handed over only once its main frame saw `load` (`CO:src/handler/target.rs:398-415`). `goto` resolves when both the `Page.navigate` answer and the `load` lifecycle arrived (`CO:src/handler/mod.rs:148-193`); one navigation per target at a time (`CO:src/handler/frame.rs:300-335`).

Weak points its own code shows:

1. **The handler must be polled, and its loop is O(targets) per wake:** every pass removes and reinserts every target and polls the browser-level listeners once per target (`CO:src/handler/mod.rs:579-611`).
2. **Every event is decoded to its typed struct on the handler task, listener or not:** `CdpEventMessage`'s visitor picks the type by method name (`CO:chromiumoxide_cdp/src/cdp.rs:1238-1305`). Events with no known session are cloned whole first (`params.clone()`, `CO:src/handler/mod.rs:408`).
3. **Event listeners are unbounded** (`CO:src/listeners.rs:99`, `:126-128`): a slow listener grows its queue; it never stalls the handler and is never told it fell behind.
4. **Timeouts are coarse.** The handler evicts timed-out commands only when a timer of period `request_timeout` fires (`CO:src/handler/mod.rs:482-517`, `:642-645`); `Page::execute`'s `CommandFuture` carries a fixed 30 s delay that ignores the configured value (`CO:src/handler/commandfuture.rs:50-52`), and `PageInner::execute`, which `Element` uses, has no timer of its own (`CO:src/handler/page.rs:453-465`).
5. **Child sessions are not routed.** `Target.attachedToTarget` arriving on a page's session is handled inside `Target::on_event` (`CO:src/handler/target.rs:259-281`) and never reaches `Handler::on_attached_to_target`, so an auto-attached child's session is absent from `sessions` and its events fall to the browser-level listeners (`CO:src/handler/mod.rs:399-418`). The repository ships `examples/iframe-workaround.rs`, whose header says the workaround "will always fail to load the page". [code]
6. `panic!("Created target not present")` under "TODO can this even happen?" (`CO:src/handler/mod.rs:206-208`); `unwrap()` on serialization throughout the handler; "TODO remove the clone for event" (`CO:src/handler/network.rs:201`). `NetworkManager`'s `requests_will_be_sent` and `request_id_to_interception_id` have no eviction (`CO:src/handler/network.rs:28-30`).
7. README, Known Issues: the generated code does not compile with experimental types off.

**Its performance claims:** none found. The README says of the generated code "expect the compiling to take some time" [docs].

## 3. chromey 2.58.2: what Spider changed

Same shape and the same types (`Handler`, `Target`, `FrameManager`, `NetworkManager`, `Page` as `Arc<PageInner>`). Differences read in code:

- **Three ways to drive the handler.**
  - The `Stream` impl, now with budgets per pass (128 browser messages, 128 events per target, 512 socket messages) and a self-wake (`CH:handler/mod.rs:1235-1474`). **Spider uses this one** (`spider@v2.53.9:spider/src/features/chrome.rs:1072`).
  - `Handler::run()`: `Connection::into_async` splits the socket into a **reader task** and a **writer task** (`CH:conn.rs:614-646`); the handler is a `tokio::select!` over the browser channel, decoded messages, a `Notify` that pages raise, the eviction timer and the writer's end (`CH:handler/mod.rs:764-1146`).
  - `run_parallel()`, behind the `parallel-handler` feature: a `Router` task plus one `SessionTask` per page, each owning its `Target`; answers are routed through a shared `DashMap<CallId, slot>` after an id-bits scheme failed against Chrome's number encoding (`CH:handler/parallel/mod.rs:1-10`, `CH:handler/parallel/ids.rs:1-14`). Its module doc lists navigation tracking, detach and crash handling, eviction and browser listeners as "Deferred" (`CH:handler/parallel/mod.rs:19-24`) [docs]; tests named `parallel_handler_navigation` and `parallel_handler_detach` exist (`Cargo.toml`), not read.
- **Bounds.** Tokio channels with stated capacities: browser→handler `channel_capacity`, default 4,096, though its doc comment says 1,000 (`CH:handler/mod.rs:1551-1553`, `:1607`); page→handler 2,048, configurable (`CH:handler/page.rs:75`); in `run()`, handler→writer 2,048 and reader→handler 1,024, the reader parking when the handler is behind so TCP pushes back on Chrome (`CH:conn.rs:536-546`). When the writer's channel is full the handler **drops the command** with a warning (`CH:handler/mod.rs:809-814`). WebSocket write buffer capped at 4 MiB (`CH:conn.rs:264-266`).
- **Listeners are still unbounded,** and the code says why: "`flush()` is called synchronously from the handler's poll loop and cannot await a bounded channel's back-pressure … Consumers that register a listener must poll the resulting `EventStream` to prevent unbounded growth" (`CH:listeners.rs:195-203`).
- **Writes are batched:** every queued command is fed to the sink, then one flush (`CH:conn.rs:496-533`, `:867-887`).
- **Decode off the handler:** in `run()`, the reader task decodes; frames of 256 KiB or more go to `spawn_blocking`, at most 32 in flight, emitted in arrival order through `FuturesOrdered` (`CH:conn.rs:548-572`, `:740-864`). Messages cross as `Box<Message<T>>`.
- **Per-call timeouts** from the configured `request_timeout`, with a `try_send` fast path (`CH:handler/page.rs:1156-1198`; `CH:handler/commandfuture.rs:48`, `:69-117`).
- **A crashed target fails its in-flight commands at once** (`CH:handler/mod.rs:612-682`); the attach answer seeds the session id before the event (`:126-134`); stale network and context entries are evicted on the timer (`:1098-1104`).
- **Connection:** retries with backoff, upgrade headers, a DNS cache, an optional `io_uring` connect, Nagle off (`CH:conn.rs:40-60`, `:257-463`).
- **Capability added in the handler:** resource blocking decided in `NetworkManager::on_fetch_request_paused` from lists, first-party rules, an optional `adblock` engine, byte budgets and redirect caps (`CH:handler/network.rs:1053`, `:1446`; `CH:handler/mod.rs:1476-1574`); stealth scripts from `spider_fingerprint` by tier and OS (`CH:page.rs:244-303`); `SmartMouse` with Bezier paths and a pre-click dwell (`CH:mouse.rs:1-6`; `CH:handler/page.rs:527-536`); shadow-piercing finds (`CH:page.rs:1577-1650`); waits for selector and network idle (`CH:page.rs:659-745`); AX tree reads; an HTTP cache; HTML read in slices (`CH:content_stream.rs:1-9`); hand-written bindings for vendor domains (`WebMCP`, a navigation deadline, `Interception.setPolicy`) sent as raw method strings (`CH:webmcp.rs:1-9`, `CH:navigate_deadline.rs:1-14`).

**Unchanged from chromiumoxide:** two encodes per command (`CH:conn.rs:515`, `:872`); `Message` still `#[serde(untagged)]` with `result` a `Value` (`spider_chromiumoxide_types@0.7.6:src/lib.rs:202-217`); every event decoded typed; the per-pass walk of all targets (`CH:handler/mod.rs:839-954`), which its own benchmark names: "constant-factor cost the handler pays for each tracked page" (`benches/parallel_pages_bench.rs:17-20`).

**One click:** the same nine commands (`CH:page.rs:1507-1511`; `CH:element.rs:41-75`, `:257-261`). The press is sent **without awaiting its answer** (`send_command`), the release awaited (`CH:handler/page.rs:527-545`). In `run()` a command makes four hand-offs: page→handler, handler→writer, reader→handler, handler→caller.

**Its performance claims** [claim], none with a machine or date:

- README: the `simd` feature is "Fast CDP message parsing (default)". In 2.58.2 `crate::serde_json` is `sonic_rs` under `simd` (`CH:lib.rs:130-133`) and is used for the writer's encode (`CH:conn.rs:872`) and one HTTP read (`CH:browser.rs:159`); inbound frames decode with `serde_json::from_slice` (`CH:conn.rs:1004`). Spider builds chromey with `default-features = false`, so without `simd` unless `chrome_simd` is on (`spider@v2.53.9:spider/Cargo.toml:123-129`, `:304`).
- "The mock peaks at ~140k cmds/s; real Chrome adds … (~hundreds of µs per evaluate)" (`benches/parallel_e2e_bench.rs:7-12`).
- "~10-30 µs `spawn_blocking` hand-off cost" (`CH:conn.rs:567-569`); "Per-step CDP round-trips (~1-2ms each)" (`CH:handler/page.rs:407-408`).

## 4. headless_chrome 1.0.22

### How it is built

- **Process model.** A synchronous library on plain threads; no async runtime. Per browser: a WebSocket reader thread (`HC:browser/transport/web_socket_connection.rs:103`), a transport loop thread (`HC:browser/transport/mod.rs:240`), a browser-events thread (`HC:browser/mod.rs:395`); plus **one event thread per tab** (`HC:browser/tab/mod.rs:321`). [code]
- **Who owns the socket.** Nobody alone: `Arc<Mutex<WebSocket>>` is shared by the reader thread and every caller (`HC:browser/transport/web_socket_connection.rs:76-80`). The reader holds the lock across a blocking `read()` whose socket timeout is 100 ms (`:16`, `:143-144`); a sender takes the same lock (`:290-295`).
- **Pending commands.** `WaitingCallRegistry`: `Mutex<HashMap<CallId, mpsc::Sender<Result<Response>>>>`, one `std::sync::mpsc` channel per call (`HC:browser/transport/waiting_call_registry.rs:17-19`, `:50-56`). Ids from an `AtomicU32` (`HC:browser/transport/mod.rs:121-123`).
- **Events.** One unbounded `std::sync::mpsc` per session, in `Arc<Mutex<HashMap<ListenerId, Sender<Event>>>>` (`HC:browser/transport/mod.rs:55`, `:213-220`); the tab's thread calls user listeners and the interceptor inline (`HC:browser/tab/mod.rs:321-456`).
- **Sessions are not flat.** `AttachToTarget { flatten: None }` (`HC:browser/tab/mod.rs:219-222`); every tab command is wrapped in **`Target.sendMessageToTarget`** and its answer returns inside a `Target.receivedMessageFromTarget` event (`HC:browser/transport/mod.rs:145-161`, `:286-311`).
- **Typing.** Generated at build time by the `auto_generate_cdp` crate from committed JSON (`build.rs`; `HC:protocol.rs:1`); `Method` ties a command to its `ReturnObject`; one `Event` enum.
- **State.** In memory, behind about a dozen `Arc<Mutex<…>>` and `Arc<RwLock<…>>` fields of `Tab` (`HC:browser/tab/mod.rs:157-171`).

### One click: `tab.wait_for_element(sel)?.click()?`

1. `wait_for_element` polls `find_element` every 100 ms until it succeeds (`HC:browser/tab/mod.rs:631-641`; `HC:util.rs:23-29`, `:107-127`).
2. `find_element`: **`DOM.getDocument`**, **`DOM.querySelector`**, then `Element::new`: **`DOM.describeNode`**, **`DOM.resolveNode`** (`HC:browser/tab/mod.rs:724-729`, `:757-771`; `HC:browser/tab/element/mod.rs:50-70`).
3. `Element::click`: `scroll_into_view` (**`Runtime.callFunctionOn`**), `get_midpoint` (**`DOM.getContentQuads`**), `click_point` (three **`Input.dispatchMouseEvent`**) (`HC:browser/tab/element/mod.rs:266-272`, `:450-484`, `:523-543`; `HC:browser/tab/mod.rs:995-1075`).

Nine commands, as in chromiumoxide, but **each is two protocol calls** (`HC:browser/transport/mod.rs:125-183`): the command is encoded to text (`:140`), registered, cloned into `SendMessageToTarget.message`, and `call_method_on_browser` runs the same function again for the wrapper: a second id, a second encode that escapes the first text, a second registry entry, a send under the socket lock. The caller's thread then **polls `try_recv` with a 5 ms sleep**, once for the wrapper's answer and once for its own (`:179-180`; `HC:util.rs:81-97`). Incoming, the reader thread decodes each frame into the untagged `Message` (`HC:types.rs:51-57`, `:119-121`), sends it to the transport thread, which decodes the inner string a second time (`HC:browser/transport/mod.rs:286-290`) and resolves the call; the caller decodes the `Value` into the typed return (`HC:types.rs:37-49`). `Transport::call_method` and `Tab::call_method` each build a `Debug` string of the params or the result on every call, before the `trace!` that uses it (`HC:browser/transport/mod.rs:172`; `HC:browser/tab/mod.rs:520`).

### Capable, and weak

- **Capable:** a blocking API that needs no runtime; request interception as a closure returning `Continue`, `Fulfill` or `Fail` (`HC:browser/tab/mod.rs:350-383`, `:1315`); response handlers with a lazy body read (`:411-432`); JS coverage, PDF, screencast, a stealth mode (`:1897`).
- **Weak, from its own code and README:**
  - the legacy session wrapping doubles every tab command;
  - the 5 ms polling puts a floor under each answer;
  - the transport thread ends the connection when no message arrives for `idle_browser_timeout`, 30 s by default (`HC:browser/transport/mod.rs:252-266`; `HC:browser/process.rs:166-167`);
  - every channel is unbounded;
  - `received_event_params` gains an entry per `Network.responseReceived` and nothing removes one (`HC:browser/tab/mod.rs:319`, `:405-410`);
  - the tab thread formats every unhandled event with `Debug` (`:448`);
  - README, "What can't it do?": "Dealing with frames", file choosers, network conditions, HTTP Basic Auth, WebSocket inspection [docs].

**Its performance claims:** none found.

## 5. agent-browser v0.42.0

### How it is built

- **Process model.** Three kinds of process from one Rust binary. The **CLI** runs once per command and exits. A **daemon** per `--session` starts on the first command, holds the browser and exits after one idle hour by default (README:50-52; `AB:native/daemon.rs:33`, `:212-330`). The **MCP server** (`agent-browser mcp`, stdio) runs each tool call by **spawning the CLI binary as a child process** (`AB:mcp.rs:4499-4504`). CLI and daemon speak one JSON object per line over a Unix socket, TCP on Windows (`AB:native/daemon.rs:98-101`, `:576-651`). The daemon drives the browser with **its own CDP client**; no Playwright ("The Node.js/Playwright daemon has been removed", `ABD:native-mode.mdx`). [code, docs]
- **Main types.** `DaemonState` (160 lines of fields, `AB:native/actions.rs:561-721`): the browser manager, the `RefMap`, iframe sessions, routes, recording, the flow recorder, policy. `CdpClient` (`AB:native/cdp/client.rs:158-173`). `RefMap` (`AB:native/element.rs:27-31`).
- **Concurrency.** Tokio. Each socket connection is a task; **every command runs under one `tokio::sync::Mutex<DaemonState>`** held for the whole command (`AB:native/daemon.rs:237-244`, `:624-631`), so a session's commands run one after another. A 100 ms tick drains CDP events and autosaves when it gets the lock with `try_lock` (`:527-554`).
- **The CDP client is not an actor.** A reader task; the write half behind `Arc<tokio::Mutex<SplitSink>>` that each caller locks to send; the pending map behind `Arc<tokio::Mutex<HashMap<u64, oneshot::Sender>>>`; ids from an `AtomicU64` (`AB:native/cdp/client.rs:22-32`, `:483-521`). Events go three ways: a `broadcast` of 4,096 where a slow receiver loses events (`:261`; callers skip `Lagged`, `AB:native/interaction.rs:1045`); **lossless unbounded taps** by method "for events that must each get a reply" (`:42-46`, `:553-563`); and a private bounded queue of 16 per session that drops when full, for screencasts (`:34-40`, `:571-578`). A 30 s ping keeps proxies from closing the socket (`:404-425`).
- **Typing.** Commands are a method string and a `serde_json::Value`, or hand-written param structs, answering `Result<Value, String>` (`AB:native/cdp/client.rs:483-488`, `:603-616`). `build.rs` generates types from the protocol JSON into `OUT_DIR`, included at `AB:native/cdp/types.rs:585`; `rg "generated::"` finds no user outside that file. Errors are `String`s.
- **State.** In the daemon's memory; on disk, session files (pid, version, socket, stream port; `AB:native/daemon.rs:92-97`), saved cookies and storage, the auth vault, and flows in `~/.agent-browser/flows/<origin>/<name>.json` (`skill-data/core/references/commands.md:291`). A daemon crash loses the refs and every in-memory setting.
- **Extension.** Credential and launch plugins as local executables (`ABD:plugins.mdx`); engines by `--engine` (Chrome, Lightpanda, Obscura); cloud providers; skills served by the CLI.

### One click end to end: `agent-browser click @e1`

1. **CLI process:** builds `{id, action: "click", selector: "@e1"}`, starts the daemon if none answers (`AB:connection.rs:966`), connects, writes one line, waits under a read timeout of 30 s or more (`AB:connection.rs:1334-1348`). A mutating command already written is **never sent again**: it fails with `outcome_unknown` (`:1234-1265`).
2. **Daemon, connection task:** parses the line to a `Value`, takes the state lock, calls `execute_command` (`AB:native/daemon.rs:602-631`) → `"click" => handle_click` (`AB:native/actions.rs:3537`, `:7012`). The default input mode is `instant` (`:845`).
3. `interaction::click` → `resolve_element_center` (`AB:native/interaction.rs:58-75`; `AB:native/element.rs:425-466`): the ref's `RefEntry` gives a `backendNodeId` and the frame's session. **`DOM.scrollIntoViewIfNeeded`** (`:686-694`), **`DOM.getBoxModel`** (`:445-455`), the content quad's centre, then `check_node_interception`: **`DOM.resolveNode`** and one **`Runtime.callFunctionOn`** that returns why the click cannot reach the element (not visible, disabled, outside the viewport) and which element `elementFromPoint` finds there instead, walking same-origin iframes and shadow hosts (`:612-677`, `:1003-1047`). Either answer fails the click before any input. A stale `backendNodeId` falls back to the one node with the same role and name, when the ref was unique (`:469-503`).
4. `dispatch_click`: three **`Input.dispatchMouseEvent`**, each raced against `Page.javascriptDialogOpening` on a fresh broadcast subscription, so a dialog opened by the handler ends the wait (`AB:native/interaction.rs:1009-1167`).
5. `{"clicked": "@e1"}` back as one line (`AB:native/actions.rs:7162`; `AB:native/daemon.rs:645-647`).

**Seven CDP commands by ref; four by CSS selector** (one `Runtime.evaluate` finds, scrolls and hit-tests, `AB:native/element.rs:1049-1113`). Each: params → `Value` → `CdpCommand` (method and session id copied to `String`s) → text; two mutex takes; the reader parses the envelope into `CdpMessage` with `result` a `Value`, takes the pending lock, fires the `oneshot`; the caller decodes the `Value` (`AB:native/cdp/client.rs:322-361`, `:489-543`). **No durable write** on a click outside a capture or recording session. Nothing is checked after the input.

### Capable, and weak

- **The unit is a shell call that leaves the browser open,** so any agent with a shell can use it, and its instructions travel with the binary (`agent-browser skills get core`, README:56-66).
- **Refs from the accessibility tree** (`Accessibility.getFullAXTree`, `AB:native/snapshot.rs:430`) keep the page's text small and survive DOM updates while the node lives (`ABD:snapshots.mdx:59-69`).
- **A click that would hit the wrong element fails with the blocker's name** (step 3).
- **Saved flows:** a task recorded once replays its first-party requests over HTTP, then from the page, then by replaying the commands; each tier checks the response's shape; a write is sent once and never retried (`ABD:network.mdx:104-270`).
- **Weak, from its code and docs:**
  - one lock serializes a session, and the idle timer must queue for it (`AB:native/daemon.rs:287-289`);
  - `native/actions.rs` is 23,728 lines around one state struct;
  - errors are strings classified by substring, with a comment recording that `"os error 11"` once matched `"os error 111"` (`AB:connection.rs:1289-1319`);
  - the active frame is a process-wide `static` (`AB:native/element.rs:273`);
  - the hit test is "best effort" and the actionability check "fails open" (`AB:native/element.rs:608-611`, `:1036`);
  - a click neither waits for its target nor retries; waiting is a separate `wait` command (`ABD:commands.mdx:142-159`);
  - an MCP tool call costs a process spawn on top of the socket hop.

**Its performance claims:** "Fast browser automation CLI for AI agents" (`cli/Cargo.toml`) [claim, no figure]. `benchmarks/README.md` describes a harness (a Vercel Sandbox microVM, 10 iterations, 1 warmup, 8 vCPUs) and states no result; it says "Command latency is dominated by Chrome DevTools Protocol round trips" [docs].

## 6. The questions beyond the common ones

**Q1. The idiomatic shape.** chromiumoxide and chromey are the shape the brief describes: **one task owns the connection and multiplexes; handles send over a channel and await a `oneshot`.** Two things differ from a bare connection actor. The owner is **the caller's task**, since the library hands back a `Stream` to poll; and it owns far more than the socket: targets, sessions, frames, requests, navigations and listeners, so it is a browser actor. chromey's `run()` adds a reader and a writer task around it, and its opt-in parallel handler one task per page. headless_chrome is threads and mutexes around a shared socket. agent-browser is a reader task with the sink and the pending map behind async mutexes. The weak points their own code names: the handler must be polled (`#[must_use]`, both READMEs); unbounded listeners (chromey's own comment, `CH:listeners.rs:195-203`); the per-pass walk of every target (chromey's benchmark header); decode time on the handler (the reason chromey gives for its reader task, `CH:conn.rs:576-581`); a full command channel dropping commands (`CH:handler/mod.rs:809-814`); compile time of the generated file (chromiumoxide's README).

**Q2. What one command and one event cost** [code]:

| | Per command | Per event |
|---|---|---|
| chromiumoxide | 2 encodes (`to_value`, `to_string`); 1 `mpsc` hop and 1 `oneshot`; a session-id `String` clone; a `VecDeque` push; an `FnvHashMap` insert and remove; the answer parsed into the untagged `Message` with `result` as a `Value`, then `from_value` | parsed into its **typed** struct on the handler task whether or not anyone listens; two map lookups (session, target); a match for the frame and network managers; a listener lookup by method; when one exists, one `Arc<dyn Event>`, a clone per listener, an unbounded send |
| chromey (`run()`) | the same encodes and decodes; 4 hops (page→handler, handler→writer, reader→handler, handler→caller); a `Notify`; a `tokio` timer per call; a `Box` per inbound message; one flush per batch | the same, decoded on the reader task; frames ≥ 256 KiB on the blocking pool |
| headless_chrome | 2 ids, 2 encodes (the second escapes the first), 2 registry entries under a mutex, 2 `std::mpsc` channels, a send under the socket mutex, 2 polled waits of 5 ms steps, 2 `Debug` strings; inbound: outer typed decode, inner decode, `from_value` | outer typed decode on the reader thread, a thread hop, the inner string decoded again, a mutex and map lookup, an unbounded send to the tab's thread, which runs listeners inline |
| agent-browser | 2 encodes; 2 `String`s for method and session; 2 async mutex takes to send; a `oneshot`; inbound: envelope parse with `result` as a `Value`, a mutex take, `from_value`; no channel hop on the send side | parsed to `Value`; method, params and session cloned into a `CdpEvent`; a mutex and map lookup for private sessions; a walk of the taps; a `broadcast` send that each receiver clones |

**Q3. What a coding agent gets from agent-browser.**

- **Commands:** 69 named in the README's table, in eleven groups (README:82-98): navigate and read, interact, wait, capture, page and network state, tabs and frames, debug, sessions and auth, integrations, observe, setup. `batch` runs several in one call; `--json` on every command.
- **The snapshot:** the accessibility tree as text, one line per node with a ref: `- link "Learn more" [ref=e1]` in the README, `@e2 [button] "Submit"` in `ABD:snapshots.mdx:36-48`. `-i` keeps interactive nodes, `-c` compacts, `-d` limits depth, `-s` scopes. Iframes are inlined one level deep and their refs carry the frame. `screenshot --annotate` labels the same refs on an image.
- **Sessions:** `--session` names a daemon with its own browser; state can persist and be encrypted; settings can change on a running session (`ABD:sessions.mdx`).
- **Safety for an agent:** an auth vault whose passwords "are never included in LLM context", content boundary markers with a per-process nonce, a domain allowlist, an action policy, confirmation with a 60 s auto-deny, an output cap (`ABD:security.mdx:20-29`, `:233-309`).
- **MCP:** tools named `agent_browser_*` in profiles (`core` by default; `network`, `state`, `debug`, `tabs`, `react`, `mobile`, `all`), and `mcp call` for one tool without a session (`ABD:commands.mdx:746-800`).
- **As Goodfetch's ADRs cite it:** one Rust binary carrying a CLI, an MCP server and a daemon holds [code].

## 7. Feature checklists

### The three libraries (the rows a library can answer)

| Feature | chromiumoxide | chromey | headless_chrome |
|---|---|---|---|
| Browsers, through what | Chrome or Chromium, CDP over WebSocket; launch reads the URL from stderr (`CO:src/browser/mod.rs:534-581`) | the same, plus remote endpoints with retries and upgrade headers (`CH:conn.rs:241-330`) | Chrome or Chromium, CDP over WebSocket, legacy non-flat sessions (`HC:browser/tab/mod.rs:219-222`) |
| Checks before and after a click | scroll into view, first content quad of area > 1; nothing after (`CO:src/element.rs:142-160`, `:229-273`) | the same; optional human-like approach and dwell (`CH:element.rs:257-276`) | scroll into view, first content quad, else polls `getBoundingClientRect` up to 20 s; nothing after (`HC:browser/tab/element/mod.rs:523-579`) |
| CDP commands for one click | 5 with the element held, 9 with `find_element` | the same counts; the press is not awaited | 9 logical, 18 protocol calls |
| Interception | `Fetch.enable` on `*` by config; the caller answers `EventRequestPaused` itself; auth challenges answered in the handler (`CO:src/handler/network.rs:116-171`) | block and allow decided in the handler (`CH:handler/network.rs:1053`) | a closure per tab, run on the tab's thread (`HC:browser/tab/mod.rs:350-383`) |
| iframes, shadow DOM | frames and two worlds per frame tracked (`CO:src/handler/frame.rs:186-199`); child sessions not routed (section 2, point 5); XPath search includes user-agent shadow DOM (`CO:src/handler/page.rs:157-160`); no piercing find | adds `find_in_shadow_root`, `find_elements_pierced` (`CH:page.rs:1577-1650`); closed roots: not found | README: "Dealing with frames" is missing; `getDocument` with `pierce: false` (`HC:browser/tab/mod.rs:792-800`) |
| Attaching to a running browser | `Browser::connect(url)`, `fetch_targets` to adopt its pages (`CO:src/browser/mod.rs:80`, `:231`) | the same | `Browser::connect(ws_url)` (`HC:browser/mod.rs:123`) |
| Stealth | `enable_stealth_mode`: five init scripts and a user agent (`CO:src/page.rs:48-78`) | fingerprint tiers by OS, emulation profiles, `SmartMouse` (`CH:page.rs:244-303`) | `enable_stealth_mode`, six `bypass_*` scripts (`HC:browser/tab/mod.rs:1804-1897`) |

### agent-browser (Collie's checklist)

| Feature | Answer | Source |
|---|---|---|
| Page API: locators, strictness, auto-waiting | **partial.** Refs, CSS, text, XPath, `find role … --name`; a stale ref recovers only when unambiguous; **no wait before an action** | README:44-46; `AB:native/element.rs:425-503`, `:875`; `ABD:commands.mdx:142` |
| What an action checks before and after | before: visible, enabled, inside the viewport, not covered; **not** stability; after: nothing, except a dialog opening | `AB:native/element.rs:1003-1047`; `AB:native/interaction.rs:1009-1054` |
| CDP round trips for one click | 7 by ref, 4 by CSS selector | section 5 |
| Browsers, through what | Chrome for Testing by its own CDP client; Lightpanda and Obscura by CDP; Mobile Safari in the iOS Simulator by WebDriver/Appium; five cloud providers | README:52; `AB:native/cdp/{lightpanda,obscura}.rs`; `AB:native/webdriver/` |
| AI verbs | **partial.** `chat` turns natural language into commands through the Vercel AI Gateway; no `act`, `observe`, `extract` | `ABD:commands.mdx:557-566`; `AB:chat.rs:10` |
| Agent loop: step cap, stop rules, tools | 50 steps, 5 minutes in all, 60 s per tool; its tool list: not read | `AB:chat.rs:225-233` |
| Replay without a model call; where the cache lives | **yes, experimental:** saved flows, HTTP first, then the page, then a command replay; `~/.agent-browser/flows/<origin>/<name>.json` | `ABD:network.mdx:104-217`; `skill-data/core/references/commands.md:291` |
| Self-heal when a target moved | **partial:** a stale ref falls back to the unique node of the same role and name; a flow falls to its next tier | `ABD:snapshots.mdx:69`; `ABD:network.mdx:213-217` |
| Verification of success | **partial:** a flow checks each response against the recorded shape (`drifted`); `diff`, `is`, `get` for the agent; no grounding | `ABD:network.mdx:219-237` |
| Protection against repeating a side effect | **yes:** the CLI never resends a written mutating command (`outcome_unknown`); a flow sends a write once, lists writes and asks before one `--allow-write` does not cover | `AB:connection.rs:1234-1265`; `ABD:network.mdx:240-264` |
| Sessions, saved logins, secrets | cookies and storage saved and restored, optional encryption; Chrome profile reuse; an auth vault kept from the model | `ABD:sessions.mdx`; `ABD:security.mdx:44-96` |
| Human in the loop | action confirmation (`confirm`, `deny`, interactive prompt); a dashboard with a live stream and mouse, keyboard and touch injection | `ABD:security.mdx:287-309`; `ABD:streaming.mdx:171` |
| Routes, downloads, uploads, dialogs | `network route` abort or fulfil, HAR; `download`, `wait --download`; `upload`; `dialog` | `ABD:network.mdx:14`; `ABD:commands.mdx:150-168`; `ABD:debugging.mdx:34` |
| iframes, shadow DOM, service workers | iframes inlined one level, cross-process ones by auto-attach; open shadow roots walked; closed roots: not found; service workers recognised as targets, their interception: not found | `ABD:snapshots.mdx:90-113`; `AB:native/browser.rs:1049-1057`; `AB:native/snapshot.rs:1498-1500`; `AB:native/actions.rs:4293-4298` |
| Stealth, proxies, cloud browsers | stealth **not in core**: left to `launch.mutate` plugins; proxies yes; five cloud providers | `ABD:plugins.mdx:29`; `ABD:proxy.mdx`; README:52 |
| Attaching; lending its page | `--cdp`, `--auto-connect`; `get cdp-url` reports the WebSocket URL; `inspect` proxies DevTools | `ABD:cdp-mode.mdx`; `ABD:commands.mdx:78`; `AB:native/inspect_server.rs` |
| Tracing, recording | Chrome trace, profiler, HAR, console and errors, video through `ffmpeg` | `ABD:debugging.mdx:57`; `ABD:recording.mdx` |
| SDKs, CLI, MCP, where the engine runs | no SDK; CLI; MCP over stdio; the engine is the per-session daemon | README:50, :80 |
| Telemetry by default | **not found.** One request by default to the Chrome Releases feed for a version check, turned off by `AGENT_BROWSER_NO_VERSION_CHECK=1` | `ABD:security.mdx:14-18`; `AB:browser_security.rs:8` |
| Cost per action it states | no number: "each step is one short shell call"; latency "dominated by … round trips" | README:13; `benchmarks/README.md` |

## 8. Against Goodfetch, structure only

| Aspect | The competitor | Goodfetch, as reported | What the difference favours |
|---|---|---|---|
| Transport | all four: WebSocket (`CO:src/conn.rs:26`) | a pipe with NUL framing, one task owning both ends; a WebSocket only for a Borrowed browser, bridged into that framing by two more tasks (PD §2, Q8) | The pipe removes WebSocket framing and the port for a launched browser; the competitors' single transport serves launched and remote browsers by one path. |
| Owner of the socket and pending map | chromiumoxide, chromey: one handler task; headless_chrome, agent-browser: shared mutexes | one `Driver` task owns the pipe and a `BTreeMap` of pending commands (PD Q2) | Goodfetch and chromiumoxide match on safety; both differ from the two lock-based clients. |
| Who runs the owner | chromiumoxide, chromey: the caller must poll it (`CO:src/handler/mod.rs:53`) | the engine runs it inside the browser's `supervise` task (PD §4) | Goodfetch's is safer against a forgotten or starved poll loop. |
| What the owner holds | chromiumoxide: also targets, frames, requests, navigations, listeners (`CO:src/handler/mod.rs:55-86`) | the connection only; no task owns a page's state, `PageDriver` clones share locks and `watch` values (PD §6) | chromiumoxide's gives page state one owner and no lock; Goodfetch's keeps the connection task small and lets pages work on separate tasks. |
| Bounds | chromiumoxide: unbounded listeners and internal queues; chromey: bounded channels, unbounded listeners, a dropped command when the writer's queue is full; agent-browser: lossy broadcast, unbounded taps | every channel bounded; a subscription 4,096 behind is ended with a reason (PD §4, Q2) | Goodfetch's favours memory safety and tells the listener; the lossy and unbounded designs never end a listener. |
| Event decoding | chromiumoxide, chromey, headless_chrome: every event decoded to its typed struct once, eagerly | parsed once to a `Value`, shared as `Arc<Event>`, decoded again by each reader that wants it (PD §5) | Eager typing does the work once, including for events nobody reads; Goodfetch's skips unread events and repeats the decode per reader. |
| Event routing | chromiumoxide: session → target by map, then listeners by method (`CO:src/listeners.rs:38-45`) | every event visits every subscription of the browser under a lock; delivery by session, no filter by method (PD §5, Q8) | chromiumoxide's routing does less per event as pages and listeners grow. |
| Encodes and decodes per command | 2 and 2 in chromiumoxide, chromey and agent-browser; more in headless_chrome | 2 and 2 through `serde_json::Value` (PD §5; CA §9b) | No difference among the async clients. |
| Typed protocol | chromiumoxide: committed generated commands **and events**; agent-browser: strings and `Value` | generated commands; events untyped (`method: String`, `params: Value`); typed `Failure`, `Refusal`, `NetError` in one place (PD §2, §6) | chromiumoxide is ahead on typed events; Goodfetch is ahead of all four on typed failures. |
| Detached or crashed target | chromiumoxide: pending commands wait for eviction; chromey: failed at once (`CH:handler/mod.rs:612-682`) | in-flight commands failed at once; an oversized answer fails only its command (PD §7) | Goodfetch and chromey favour latency on failure. |
| Timed-out command | chromiumoxide, chromey: evicted from the map on a timer; agent-browser: removed by a drop guard (`AB:native/cdp/client.rs:175-198`) | stays in the pending map until answered, detached or closed (PD §6) | The competitors bound the map; Goodfetch bounds the caller's wait only. |
| Writes | chromey: batched, one flush per wake (`CH:conn.rs:867-887`) | one `write_all` per command, awaited inside the driver's select arm (PD Q8) | chromey's favours throughput under bursts; Goodfetch's is the simpler ordering. |
| Page bring-up | chromiumoxide: about 13 commands one at a time, then waits for `load` | eight awaits in sequence (PD §5) | Fewer commands on Goodfetch's side. |
| A click's checks | libraries: scroll and a quad's centre; agent-browser: visible, enabled, in viewport, hit-tested, before only | one call checks unique, shown, enabled, scrolled, stable and hit-tested and arms a listener; a second call tells whether the event reached the target; a miss is replayed (CA §3) | Goodfetch's favours safety: none of the four verifies that the click landed. |
| A click's round trips | 5 (libraries, element held); 7 or 4 (agent-browser) | 5; 6 or 7 when the kept world is missing or stale (CA §9a) | Equal counts for more checks on Goodfetch's side. |
| Waiting before an action | chromiumoxide, agent-browser: none; headless_chrome: a 100 ms poll in Rust | the check waits in the page, per frame or 20 ms, in slices of 1 s (CA §3) | Goodfetch's favours capability and fewer round trips while waiting. |
| Where a session's commands serialize | agent-browser: one lock per daemon | each call its own task; a per-page input-order lock; six engine-wide tables behind locks (CA §5, §8) | Goodfetch's allows parallel pages in one engine; agent-browser's is simpler to reason about. |
| Engine and surfaces | agent-browser: CLI process per command → daemon; MCP spawns the CLI per tool call | one engine process behind SDK, CLI and MCP over one Operation catalog (CA §3) | Goodfetch's path has no process spawn per action. |
| What exists for a user today | agent-browser: CLI, MCP, daemon, dashboard and skills in a release | no hand-written `Page` or `Locator` in any SDK; a click is reachable from the generated CLI command or raw JSON-RPC; a locator is a CSS selector only (CA §2) | agent-browser is ahead on delivered surface and locator kinds. |
| Element references | agent-browser: refs from an accessibility snapshot, held by `backendNodeId` | none in the trace; the selector is resolved in the page at each use (CA §3) | Refs favour an agent's token use; resolving at each use favours freshness. |
| Repeating a side effect | agent-browser: `outcome_unknown`, write-once flows | no Effect journal on a click; `OperationClass::Effect` is read by no code (CA §6) | agent-browser is ahead here today. |
| Durable writes per click | none in all four | one CDP log line per command, the file reopened per group (CA §6) | The competitors do less per click; Goodfetch keeps a trace. |
| Browsers | all four: Chromium over CDP; agent-browser adds Safari by WebDriver | Chromium over CDP; Firefox and WebKit in doc comments only (CA §9d) | agent-browser is ahead on engines. |

## Not verified

- **Nothing was built or run.** Counts of commands, encodes and hops are read from code; no figure was measured.
- **Library behaviour outside these repositories:** that serde's untagged enums buffer the input before trying each variant; that a `futures::mpsc::channel(1)` grants each sender clone a slot, which would make chromiumoxide's command channels bounded only by the number of concurrent callers; fairness of `std::sync::Mutex` between headless_chrome's reader and its senders.
- **chromey:** read from the registry's 2.58.2, not the clone; its commit date is unknown. Not read: `handler/network.rs` beyond its outline, `handler/frame.rs`, `handler/target.rs` beyond `on_event`, `parallel/{router,session}.rs` beyond the router's head, `cache/`, `page.rs` beyond the cited ranges. Which of the parallel handler's "Deferred" items its newer tests now cover. That `serde_json::from_slice` in `conn.rs` resolves to the `serde_json` crate under `simd` is read from the imports, not compiled.
- **chromiumoxide:** that child-session events miss the page's `FrameManager` is read from `on_event`'s control flow, not observed; `page.rs` and `element.rs` beyond the cited ranges; `chromiumoxide_pdl`'s generator.
- **headless_chrome:** `browser/process.rs` (launch), `tab/mod.rs` beyond the click, event and interception paths; the generated protocol file.
- **agent-browser:** `native/actions.rs` beyond `execute_command`'s head and `handle_click`; `native/browser.rs`, `snapshot.rs`, `mcp.rs`, `flow/`, `stream/`, `state.rs`, `auth.rs` and `policy.rs` were read through their docs and a few cited lines only; the number of commands and MCP tools is from the README's table, not counted; `chat`'s tool list; whether the hosted providers or the dashboard send data anywhere (not in the repository beyond the version check); the `evals/` and `benchmarks/` code.
- **Goodfetch's column** quotes `code/page-driver.md` and `traces/collie-action.md`; I opened no Goodfetch source.
