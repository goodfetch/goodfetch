# Attended Sessions let a person take control at any time and run Automation calls only while nobody holds it

Status: Accepted

Under [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md), a person can take control of a Session only during a Human pause: automation stops, asks, and waits. A person working interactively on a live page wants the reverse as well — clicking and typing whenever they choose, handing the page to a program or an AI, and taking it back while others watch. Without an explicit turn model in the engine, a Client has to race automation over raw CDP ([ADR 0017](0017-one-egress-policy-and-one-endpoint-rule.md)) or fake an open Human pause, neither of which tells watchers who acts now, stops a running AI when the person takes control, or survives a dropped Connection or an engine restart.

Spec [#1957](https://github.com/goodfetch/goodfetch/issues/1957) (from [#1696](https://github.com/goodfetch/goodfetch/issues/1696)) builds Attended Sessions on the Control lock ([#974](https://github.com/goodfetch/goodfetch/issues/974)), hand back ([#978](https://github.com/goodfetch/goodfetch/issues/978)), and the Live view ([#959](https://github.com/goodfetch/goodfetch/issues/959)) carried by ADR 0137's person-facing spec ([ADR 0149](0149-a-persons-passkey-is-checked-by-the-engine-over-the-connection-its-ceremony-is-the-clients-and-only-a-local-person-surface-answers-as-the-os-user.md)). Per the owner's 2026-11-29 decision, engine Working copies ([#1689](https://github.com/goodfetch/goodfetch/issues/1689)), Proposals, Building conversations ([#1697](https://github.com/goodfetch/goodfetch/issues/1697)), and outside-agent orchestration ([#1707](https://github.com/goodfetch/goodfetch/issues/1707)) left `goodfetch/goodfetch` for `goodfetch-platform`; Attended Sessions stay in the engine. Its choices were made under the owner's delegation of 2026-11-01 and are recorded in Spec #1957's decision log; they stay open to the owner's review and were not read by the owner.

## Decision

### Vocabulary

- **Attended Session.** A Session opened with `session.attended` on, fixed for the Session's life. It is off by default so every existing program keeps its behaviour. Set at the Run layer, it applies to the Run's default Session; set on a crawl's Session pool, it is refused with `setting_not_applicable`.
- **Automation call.** A Gesture, an AI verb, or an Agent's task, sent from any Client or from the engine on a Client's behalf. The acting state is named `automation`, not `agent`, because a single AI extraction is not an Agent (`GLOSSARY.md`) and a program's plain click is neither.
- **`hand_back`.** Explicit release of control keeps the Control lock's existing `hand_back` verb rather than introducing a second verb for the same event.

### Contract, settings, operations, events, and errors

The contract changes in place in `goodfetch-protocol`, unversioned before first publish ([ADR 0066](0066-upgrades-are-tested-from-a-frozen-corpus-and-skew-from-every-released-minor.md)).

- **Settings** (each with a zero-cost off state per [ADR 0138](0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md)):
  - `session.attended` (`false` by default; Run and Session layers; fixed for the Session's life; refused with `setting_not_applicable` on a crawl's Session pool);
  - `session.attended.when_held` (`fail` by default, or `wait`);
  - `session.attended.keep_state` (`true` by default);
  - `session.attended.unwatched_stop` (`1 hour` by default; `null` disables the unwatched stop);
  - `session.attended.control_step_up` (`first` by default, or `every`; cannot be set by a Recipe or a Client acting for a model).

  Idle-holder warning/expiry and control-request timings stay under `live_view.control.*`.

- **Operations:**

  | Operation | Class | Reach | Who |
  |---|---|---|---|
  | `session.control` | read, with `after` coalescing as `run.progress` has it | every surface | anyone who can read the Session; a Client acting for a model receives `acting` without the person |
  | `session.take_control` | idempotent write, answers `granted` or `queued` naming the holder | SDK | a member; on a single-user Daemon, its OS user |
  | `session.hand_back` | idempotent write | SDK | the holder, else `permission_denied` |
  | `session.hand_over` | write, naming a person watching | SDK | the holder, else `permission_denied` |
  | `session.answer_control_request` | write | SDK | the holder |
  | `session.force_control` | write | SDK | an operator |

  These catalog operations drive the same Control lock as the Live view channel's control messages, so a Client can take control without opening a Live view channel and over a relay. Taking control again while already holding it changes nothing; being second returns `queued` naming the holder as a value rather than raising ([ADR 0079](0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md)); `hand_over` completes at once with no acceptance step, since idle release covers an absent receiver.

  SDK reach generates none of the write operations for the CLI, MCP, skills, Code mode, or Framework adapters, while a relayed Connection's `third_party` surface ([#1645](https://github.com/goodfetch/goodfetch/issues/1645)) reaches them as an SDK does. They are not `Reach::PersonOnly`, which would mandate a passkey Step-up on every turn ([#1643](https://github.com/goodfetch/goodfetch/issues/1643)). Dispatch also refuses them with `permission_denied` to `mcp` and `worker` surfaces, since surface generation alone does not block a hand-sent request (a surface remains a claim, [ADR 0029](0029-runs-reported-on-three-axes-and-uncertain-effects-reconciled-by-a-person.md)).

- **Event `session.control`**, class `telemetry` (as `run.progress` is): a newer value for one Session replaces an unsent one so fast Gestures do not flood slow watchers. Its value carries `acting` (`waiting`, `person`, or `automation`, open per ADR 0079 so later turn kinds can be added compatibly), the holder and since when, any pending request, how many calls are stopping, how many Human pauses wait, who is watching, and `position`.
- **Error code `session_control_held`**, a `RefusedError`, retryable, with typed details: the holder (omitted for a Client acting for a model), the setting that chose the refusal, and `released` — absent on a direct refusal under `when_held: fail`, or `idle` / `lost` when a waiting call fails because control fell back without an explicit hand back.
- **`call_cancelled` with `by: person` and no `closed`.** A Gesture or AI verb stopped when a person takes control raises `call_cancelled` with `by: person`, `person` naming who took control, and `closed` absent since nothing closed. (`CancelledBy::Person` and `StoppedBy::Person` landed in `goodfetch-protocol` under [#3073](https://github.com/goodfetch/goodfetch/issues/3073) and [#3210](https://github.com/goodfetch/goodfetch/issues/3210), noted in [ADR 0113](0113-a-human-pause-whose-page-closes-raises-call-cancelled-naming-what-closed-and-a-lost-live-view-ends-no-pause.md); Attended Sessions extend `by: person` to stopping an Automation call from any Client with `closed` absent.)

### One Control lock owner and the turn state machine

- **One lock.** The Control lock of [#974](https://github.com/goodfetch/goodfetch/issues/974), owned by `live_view`'s actor, stays the sole holder of control with its states, timings (including ADR 0031's 2-minute warning, 3-minute idle expiry, and 30-second control-request timeout), and Audit log entries.
- **Holder identity.** A holder is a **Connection together with its principal**, not the principal alone, so two Connections of the same OS user (for example two local windows) are two parties and cannot both type into the same page.
- **The turn.** `goodfetch-page`'s `sessions` module gains the turn, built once when an Attended Session opens and absent when `session.attended` is off, structured under [ADR 0128](0128-a-session-a-page-the-engine-and-a-run-each-change-state-through-one-transition-function-that-refuses-an-invalid-transition.md) (one pure transition function, no wildcard, every pair a named case). It holds no person identity — only the running call count and what the Control lock last published.
- **Derived `acting`:** `person` while the Control lock is held, else `automation` while an Automation call runs, else `waiting`.

| Turn state | Event | Next, and effect |
|---|---|---|
| `waiting` | Automation call | `automation(1)` |
| `waiting` | lock taken | `held(0)` |
| `waiting` | lock released | unchanged (late) |
| `automation(n)` | Automation call | `automation(n+1)`; ADR 0085's per-page order applies |
| `automation(n)` | call ended, or paused | `automation(n-1)`, `waiting` at 0 |
| `automation(n)` | pause ended | `automation(n+1)` |
| `automation(n)` | lock taken | `held(n)`; each running call told to stop at its next Safe point; the holder's input waits until `n` is 0 |
| `held(n)` | Automation call | `when_held: fail`: `session_control_held`. `wait`: queued in arrival order under its own timeout |
| `held(n)` | call ended, stopped, or paused | `held(n-1)`; the holder's input flows at 0 |
| `held(n)` | lock changes holder (`hand_over`, `force_control`, request granted) | unchanged; the queue stays |
| `held(n)` | explicit `hand_back`, or `pause_resolved` under a take made during that pause | `automation(n)`, or `waiting` at 0; queued calls run in arrival order |
| `held(n)` | idle release, or the holder's Connection lost | the same, but each queued call fails `session_control_held` with `released` (`idle` or `lost`); no automation starts |
| any | Session ended | `ended`; queued calls raise `closed` |

Multiple Automation calls running concurrently are allowed: Attended Sessions forbid automation under a person, not automation beside automation, so `Promise.all` across pages keeps working while [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md) orders one page's Gestures. After an idle or lost-Connection fall-back to `waiting`, no queued call starts automatically, while a fresh Automation call issued afterwards runs normally because nobody holds control.

### The gate, Safe-point stop, and Human pauses

- **Where the gate sits.** Every call reaches its page through `PageLife`'s `call`, which consults the page's table first. The turn gate checks `Gesture` and `Goto` (and AI verbs and Agent tasks before spending a model call). `Read` calls — including `evaluate` and answers to routes and dialogs (ADR 0085's classes) — continue running while a person holds control so the page does not stall.
- **No interleaving and Safe-point stop.** A Gesture sends input only while holding the page's one gesture order (ADR 0085), so the turn stop is checked both at admission and immediately after taking that order, before each attempt. Input already begun finishes as a matched pair (down with up), and any key or button the stopped call held is released first. The holder's input takes the same gesture order and waits until stopping calls drain (`n = 0`), preventing interleaved keystrokes or pointer events. A navigation already pending is not recalled; the person's own navigation interrupts it (P37).
- **Stopping AI verbs, Agents, and Effects.** An Agent's task checks between steps, drops any model call in flight, returns `ended: stopped` with reason `abort` naming who (`by: person` and the person), keeps its steps and partial answer ([ADR 0100](0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md)), and promotes no Plan. A stopped Gesture or AI verb raises `call_cancelled` with `by: person` and no `closed`. An Effect in flight finishes or is reported uncertain, and an Effect not yet sent is never sent ([ADR 0010](0010-every-ai-action-goes-through-the-effect-journal.md)).
- **Human pauses.** `page.pause()` keeps [ADR 0092](0092-sessions-open-from-their-source-page-pause-waits-for-a-person-and-a-secret-is-a-placeholder-bound-to-domains.md)'s rules inside an Attended Session. Taking control during a Human pause does not cancel the paused call; `hand_back` ends a program's pause as "Done" does; a paused call without a holder shows as `waiting` with its pause count; and new Automation calls on a paused page wait per ADR 0092. **One Control lock cell changes for Attended Sessions:** `pause_resolved` (including `until` holding) under a take made *before* that pause began ends the pause and keeps the Control lock, so a program's condition never pulls control from under a person's hands. The Consent prompt runner and Resource governor treat any held control in an Attended Session as [#978](https://github.com/goodfetch/goodfetch/issues/978) treats control held during a Human pause.

### Boundaries and ways round the turn

- **`page.lend()` is refused** on an Attended Session with `setting_not_applicable` naming `session.attended`, because an external library attached over CDP cannot be stopped at a Safe point and would race the person.
- **A crawl's Session pool refuses `session.attended`** with `setting_not_applicable`.
- **Model reads during held control.** [#659](https://github.com/goodfetch/goodfetch/issues/659)'s rule widens from a Human pause to any held control: a Client acting for a model reads nothing of a page while a person holds control (reads wait under their own timeouts), so what a person types never reaches a model.
- **Documented limits.** Two limits are knowingly left and documented: (1) a person's physical input directly in a headful desktop window cannot be observed by the engine; (2) a program's own `evaluate` keeps ADR 0085's `Read` class and runs during held control.

### Staying alive and resuming with kept state

- **Outliving a dropped Connection.** Under [ADR 0078](0078-an-sdk-program-opens-an-explicit-engine-connection-and-closes-only-what-it-started.md), a Run normally ends with the Connection that started it, and `detached` exists only for Recipe and code-free catalog runs ([ADR 0102](0102-a-program-names-its-run-by-an-id-that-a-start-resumes-ends-it-with-a-run-report-and-reads-what-waits-and-why.md)). While a Run on a Daemon or Goodfetch Cloud holds an Attended Session and the program holds no handler ([ADR 0104](0104-a-crawl-declares-its-hooks-per-stage-in-code-a-hook-returns-its-change-and-a-program-registers-its-own-plugins-by-name.md)), the Run outlives a dropped Connection until `session.attended.unwatched_stop` has passed with no Connection watching and nobody holding control. It then checkpoints and stops at a Safe point as `run.pause` does, resumable by its Run ID. The Daemon keeps an active-run hold for such a Run so its idle stop waits. A Run with a handler in the program still stops as ADR 0078 says, and on an Attached engine a Run still ends with the engine.
- **Explicit resume.** A resume is asked by a Client via `run.resume` or a start with the Run ID (ADR 0102): nothing resumes automatically after a restart. From committed state — the run file on the same machine, or an imported Checkpoint elsewhere — the Session comes back under its ID with its settings, the Control lock `free`, and the turn `waiting`, holding no control and resuming no call.
- **Kept state (`session.attended.keep_state`).** Because reopening a Session otherwise creates a fresh browser context with no cookies, storage, or tabs, with `session.attended.keep_state` on (default `true`) the engine captures the Session's cookies, storage, and open tab URLs and stores them sealed under the Run's data key ([ADR 0015](0015-secret-references-and-caller-held-run-keys.md)) in a new sealed field of the run file's Session state. Captures happen whenever the Control lock leaves `held`, when an AI verb or an Agent's task ends, and at a Checkpoint or stop — never per Gesture, so a crash loses changes since the last capture. On resume, each restored tab navigates again through the Guard and the domain policy; a tab refused stays blank with a warning. With `keep_state: false`, nothing is sealed or restored. A Borrowed browser keeps its own state and only reattaches.

### Rights, Step-up, and records

- **Principals and roles.** Principals, roles, and Checked persons come from ADR 0149 and [#1642](https://github.com/goodfetch/goodfetch/issues/1642). A viewer reads; a member takes, hands back, and hands over; an operator forces control. On a local Daemon without accounts, the OS user holds all three roles. A Live view grant holder follows [#1014](https://github.com/goodfetch/goodfetch/issues/1014)'s rule: it acts in the page but answers nothing.
- **Step-up (`session.attended.control_step_up`).** On a Connection with a Checked person, `first` (default) requires a passkey Step-up on that Connection's first take in a Session, after which later calls are signed by the Connection's non-extractable session key. Setting `session.attended.control_step_up: every` requires a fresh Step-up on every take for stricter operators.
- **Audit log, Run trace, and Usage.** Each take, hand back, hand-over, force, and idle or lost-Connection release is recorded in the Audit log (with the person and surface) and in the Run trace. Automation starting or ending writes no Audit entry, since it is no person's act (ADR 0113's reasoning). Keystrokes never enter the Audit log, and password fields stay masked ([ADR 0067](0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md), ADR 0092). Time a person holds a page still counts as Usage and toward Limits ([ADR 0041](0041-limits-across-runs-through-a-per-user-usage-ledger.md), ADR 0092).

### Shared paths (ADR 0140)

No new Shared path and no Cost contract changes ([ADR 0140](0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md)):

- **C3 (one action, `goodfetch-page` guard):** adds 0 counted work; the turn is one in-memory read at admission and one after taking the gesture order, built once per Attended Session and absent when off. B2 gains an attended cell whose figures match the plain cell (`C3.commands`, `C3.check_commands`, `C3.script_sends`).
- **C2 (one page read, `goodfetch-page` driver):** adds 0; a model's held read sends nothing until released (`C2.commands`, `C2.world_creations` on B2); a person's Live view reads stay `C2.live_view_commands`.
- **C1 (one CDP command, `goodfetch-cdp` connection):** state-capture commands are ordinary commands per capture, never per action (`C1.encodes`, `C1.sends` on B2).
- **E1 (one message, `rpc`):** each new operation and event is 1 decode or 1 encode (`E1.deep_copies`, `E1.encodes` on B3); relayed messages share `rpc`'s framing.
- **E2 (one Audit entry, `audit`):** 1 entry per change of control by a person, 0 for automation starting or ending (`E2.configuration_reads`, `E2.opens`, `E2.prepares`, `E2.prunes`, `E2.transactions` on B3).
- **E5 (one Run-trace entry, `run_trace`):** 1 entry per change of control through its one writer (`E5.file_opens`, `E5.spawns`, `E5.formatting_off` on B2).
- **F2 (Run-state writer, `run_state`):** a state capture is one write job per capture, never per attempt (`F2.transactions`, `F2.prepares`, `F2.writer_reads` on B1).

## Considered Options

- **Naming the state `agent` and the call "agent call" (as #1696's brief wrote):** rejected. A single AI extraction is not an Agent, and a program's plain click is neither.
- **Adding a `release` verb beside `hand_back`:** rejected. One Control lock event needs one verb.
- **Admitting Automation calls only from `waiting` (one call per Session at a time):** rejected. It would break `Promise.all` across pages and ADR 0085's side-by-side pages; only a person's hold blocks automation.
- **Extending `live_view`'s Control lock with automation states:** rejected. The Control lock lives in `live_view` and its `free` state keeps ADR 0031's meaning; a separate ADR 0128 turn in `sessions` reads the lock while preserving one lock owner.
- **Checking the turn only at admission, not after acquiring the gesture order:** rejected. Misses retries and allows interleaving with the holder's input.
- **A per-call `when_held` argument:** rejected. It would change every Gesture's parameters and remains additive later.
- **Starting queued calls on idle or lost-Connection release, or leaving them waiting silently:** rejected. Starting automation violates ADR 0031's "never to automation" rule; leaving them waiting gives no signal until timeout. Failing them typed with `session_control_held` and `released` is explicit, while fresh calls issued afterwards run.
- **A separate timeout setting for `when_held: wait`:** rejected. The call's own timeout already bounds waiting behind another Gesture (ADR 0085).
- **A lossless `session.control` event stream:** rejected. Fast Gestures would emit two lossless events per Gesture and flood slow watchers; `telemetry` coalescing matches `run.progress`, while the Audit log and Run trace record every change by a person losslessly.
- **`Reach::PersonOnly` on control operations:** rejected. It would require a passkey Step-up on every turn through #1643. SDK reach plus explicit `mcp`/`worker` dispatch refusal paired with `session.attended.control_step_up` blocks models without breaking turn-taking.
- **Mandatory Step-up on every take as the only behaviour (#1646's brief):** rejected as default; kept as `session.attended.control_step_up: every` while `first` makes taking turns usable over session-key-signed Connections.
- **Keying the Control lock holder by principal alone:** rejected. Two windows of one OS user would both count as the holder and interleave input.
- **An acceptance step on `hand_over`:** rejected. Adds a lock state when idle release already handles an absent receiver.
- **Cancelling a paused call when taking control during a Human pause, or releasing a pre-existing hold on `pause_resolved`:** rejected. Cancelling breaks ADR 0092; releasing a pre-existing hold lets a program's `until` condition pull control away from a person who held it before the pause.
- **Treating `page.lend()` as a long Automation call:** rejected. An attached external library cannot be stopped at a Safe point.
- **Splitting `PageEvent::Read` so `evaluate` blocks during held control:** rejected for now because it touches every read; documented as a limit.
- **Extending `detached` to `collie.start` instead of outliving a dropped Connection on attended Sessions:** rejected by type in ADR 0102; `unwatched_stop` bounds attended Runs without widening `detached`.
- **Automatic resume after restart, `keep_state: false` by default, or capturing state per Gesture:** rejected. Automatic resume would open browsers for nobody; `keep_state: false` makes resume an empty window; per-Gesture capture adds work on C4 and F2.
- **Control only on the Live view channel (no catalog operations):** rejected. Clients need control without an open Live view channel and through relays.

## Consequences

- **Amends [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md).** In an Attended Session a person can take control at any time (not only during a Human pause) through catalog operations as well as the Live view channel, a holder is a Connection together with its principal, `pause_resolved` under a take made before the pause keeps the Control lock, and Step-up follows `session.attended.control_step_up`.
- **Amends [ADR 0078](0078-an-sdk-program-opens-an-explicit-engine-connection-and-closes-only-what-it-started.md).** A Run with an Attended Session and no handler in the program outlives its Connection on a Daemon or Goodfetch Cloud until `session.attended.unwatched_stop` elapses with no watcher and no holder, then checkpoints and stops resumably; the Daemon holds an idle-stop hold while it runs.
- **Amends [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md).** Gestures on a held Attended Session fail with `session_control_held` or wait in arrival order under `session.attended.when_held: wait`; taking control stops a running Gesture at its next Safe point; the holder's input takes the page's gesture order; reads, waits, `evaluate`, and route/dialog answers stay concurrent.
- **Amends [ADR 0092](0092-sessions-open-from-their-source-page-pause-waits-for-a-person-and-a-secret-is-a-placeholder-bound-to-domains.md).** Taking control during a Human pause does not cancel the paused call; `pause_resolved` under a take made before the pause keeps the Control lock; and #659's rule that a Client acting for a model reads nothing of a page widens from a Human pause to any held control.
- **Amends [ADR 0100](0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md).** Taking control during an Agent's task stops it at its next Safe point, drops any model call in flight, returns `ended: stopped` with reason `abort` (`by: person`, naming the person), keeps its steps and partial answer, and promotes no Plan; starting a task while held fails or waits by `session.attended.when_held`.
- **Amends [ADR 0102](0102-a-program-names-its-run-by-an-id-that-a-start-resumes-ends-it-with-a-run-report-and-reads-what-waits-and-why.md).** Resuming a Run with an Attended Session restores the Session in `waiting` (Control lock `free`, no call resumed) with its kept cookies, storage, and open tab URLs when `session.attended.keep_state` is on, navigating each tab through the Guard and domain policy.
- **Amends [ADR 0113](0113-a-human-pause-whose-page-closes-raises-call-cancelled-naming-what-closed-and-a-lost-live-view-ends-no-pause.md).** `call_cancelled` with `by: person` (and the person named) also applies when a person takes control of an Attended Session from any Client, with `closed` absent since nothing closed.
- **Notes on [ADR 0079](0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md), [ADR 0015](0015-secret-references-and-caller-held-run-keys.md), and [ADR 0089](0089-a-page-is-lent-through-an-endpoint-that-shows-only-its-session-and-collie-joins-other-crawlers-by-borrowing.md).** `session_control_held` joins `RefusedError` (retryable) and `session.take_control` returns `granted` or `queued` as a value (ADR 0079); the run file's Session state gains a new sealed field under the Run's data key for kept state (ADR 0015); and `page.lend()` is refused on an Attended Session with `setting_not_applicable` naming `session.attended` (ADR 0089).
- **ADR 0140.** No new Shared path and no Cost contract changes; B2 gains an attended cell matching its plain cell on C3.
- **Glossary.** `GLOSSARY.md` adds **Attended Session** and **Automation call**, and updates **Live view** (and **Control lock**) to reflect taking control during a Human pause or at any time in an Attended Session.
- **Out of this ADR.** Working copies, Proposals, Building conversations, and outside-agent orchestration (moved to `goodfetch-platform` on 2026-11-29); the Control lock (#974), hand back (#978), Live view tiers and input (#959, #987), and grants (#1014); person-only answers from other Clients (#1643) and agent-surface links (#1708); pick/hover/match reads (#1683) and recorder (#1684, #1050); CLI control commands; and per-call `when_held`.
