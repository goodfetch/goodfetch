# An Attended Session lets a person take control at any time, and an Automation call runs only while nobody holds it

Under [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md), a person may take control of a Session only during a Human pause: automation stops, asks, and waits. A Client that wants person-led turns must fake them, either by racing the engine's own automation over raw CDP ([ADR 0017](0017-egress-and-proxy-isolation.md)) or by opening an unintended Human pause and never ending it. Neither tells watchers who acts now, neither stops a running AI when a person takes control, and neither survives a dropped Connection or an engine restart.

Spec [#1957](https://github.com/goodfetch/goodfetch/issues/1957) (from [#1696](https://github.com/goodfetch/goodfetch/issues/1696)) adds **Attended Sessions**. Its choices were made under the owner's delegation (« fait ce que tu peux faire, to spec, to tickets etc ») and are recorded in the spec's decision log; they stay open to the owner's review. Per the owner's 2026-11-29 decision, Working copies ([#1689](https://github.com/goodfetch/goodfetch/issues/1689)), Proposals, Building conversations ([#1697](https://github.com/goodfetch/goodfetch/issues/1697)) and outside agents ([#1707](https://github.com/goodfetch/goodfetch/issues/1707)) were removed from `goodfetch/goodfetch` (`goodfetch-platform` implements the Builder); Attended Sessions remain in the engine.

## Decision

### Vocabulary and contract

- **Attended Session.** A Client opens a Session with `session.attended: true` (off by default, fixed for the Session's life). Set on a Run, it applies to the Run's default Session. A crawl's Session pool refuses `session.attended` with `setting_not_applicable`.
- **Automation call.** A Gesture, an AI verb or an Agent's task, from any Client or from the engine on a Client's behalf. The state is named `automation`, not `agent`: a single AI extraction is not an Agent, and a plain click is neither. The lock's release event keeps its name `hand_back`.
- **Settings** (each with its free off state per [ADR 0138](0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md), in `goodfetch-protocol` without versioning per [ADR 0066](0066-a-feature-inventory-gates-releases-and-public-contracts-freeze-at-first-publish.md)):
  - `session.attended` (`false` by default; Run and Session layers, fixed for the Session's life);
  - `session.attended.when_held` (`fail` by default, or `wait`);
  - `session.attended.keep_state` (`true` by default);
  - `session.attended.unwatched_stop` (`1 hour` by default; `null` never stops);
  - `session.attended.control_step_up` (`first` by default, or `every`; not settable by a Recipe or a model).
  - Idle and request timings stay `live_view.control.*` ([ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md)).
- **Operations:**

  | Operation | Class | Reach | Who |
  |---|---|---|---|
  | `session.control` | read, with `after` | every surface | anyone who can read the Run |
  | `session.take_control` | idempotent write (`granted` or `queued`, naming the holder) | SDK | a member; on a single-user Daemon, the OS user |
  | `session.hand_back` | idempotent write | SDK | the holder, else `session_control_held` |
  | `session.hand_over` | write, naming a watcher (completes at once) | SDK | the holder, else `session_control_held` |
  | `session.answer_request` | write | SDK | the holder |
  | `session.force_control` | write | SDK | an operator |

  SDK reach generates these for no CLI, MCP, skill, Code mode or adapter surface, and a relayed Connection's `third_party` surface ([#1645](https://github.com/goodfetch/goodfetch/issues/1645)) reaches them as an SDK does. They are not `Reach::PersonOnly`, which would force a passkey Step-up on every turn ([#1643](https://github.com/goodfetch/goodfetch/issues/1643)). Dispatch also refuses them with `permission_denied` on `mcp` and `worker` surfaces.
- **Event `session.control`**, class `telemetry` (coalescing, as `run.progress` is: a newer value of one Session replaces an unsent one). It carries `acting` (`waiting`, `person`, `automation`; open to future values under [ADR 0079](0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md)), the holder and since when, a pending request, how many calls are stopping, how many Human pauses wait, who is watching, and a `position`.
- **Error code `session_control_held`**, a retryable `RefusedError` ([ADR 0079](0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md)), carrying the holder (omitted for a Client acting for a model), the setting that chose it, and `released` (absent, or `idle` or `lost` when a waiting call failed because control fell back).
- **`call_cancelled`'s `by`** gains `person` in the protocol enum alongside `client`, `program` and `browser`; `closed` stays absent when a take stops a call, since nothing closed ([ADR 0113](0113-a-human-pause-whose-page-closes-raises-call-cancelled-naming-what-closed-and-a-lost-live-view-ends-no-pause.md)).

### One owner, no second lock

- The Control lock ([#974](https://github.com/goodfetch/goodfetch/issues/974)) stays the only holder of control, owned by `live_view`'s actor, with its states, timings (`live_view.control.*`) and Audit log entries.
- `goodfetch-page`'s `sessions` gains the turn, built once when an attended Session opens and absent otherwise, under [ADR 0128](0128-every-state-machine-in-the-engine-is-one-pure-transition-function-with-no-wildcard-arm.md) (one transition function, no wildcard, every pair a named case). It holds no person: only the running count and what the lock last published.
- Who acts now is derived: `person` if the lock is held, else `automation` if a call runs, else `waiting`.
- Automation beside automation is allowed (`Promise.all` over Gestures on two Pages, and [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)'s per-Page order); only a person's hold refuses or pauses automation.

| Turn state | Event | Next, and effect |
|---|---|---|
| `waiting` | Automation call | `automation(1)` |
| `waiting` | lock taken | `held(0)` |
| `waiting` | lock released | unchanged (late) |
| `automation(n)` | Automation call | `automation(n+1)`; [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)'s per-Page order still serializes one Page's Gestures |
| `automation(n)` | call ended, or paused | `automation(n-1)`, `waiting` at `0` |
| `automation(n)` | pause ended | `automation(n+1)` |
| `automation(n)` | lock taken | `held(n)`; each running call told to stop at its next Safe point |
| `held(n)` | Automation call | `when_held: fail`: `session_control_held`; `when_held: wait`: queued, bounded by its own timeout |
| `held(n)` | call ended, stopped or paused | `held(n-1)`; the holder's input waits for `held(0)` before reaching the Page |
| `held(n)` | lock changes holder (`hand_over` or `force_control`) | unchanged; the queue stays |
| `held(n)` | `hand_back`, or `pause_resolved` on an attended pause | `automation(n)`, or `waiting` at `0`; queued calls run in arrival order |
| `held(n)` | idle release, or the holder's Connection lost | the same, but each queued call fails with `session_control_held` naming `released` (`idle` or `lost`) |
| any | Session ended | `ended`; queued calls raise `closed` |

### The gate and the stop

- Every call reaches its Page through `PageLife::call`, which asks the page's table first. The turn's check sits there for `Gesture` and `Goto`. `Read` passes as it does under a Human pause, including `evaluate` and answers to routes and dialogs ([ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)).
- Under `session.attended.when_held: wait`, waiting calls are bounded by their own timeout ([ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)) and run in arrival order on explicit `hand_back`. An `idle` or `lost`-Connection release returns to `waiting` (never to automation) and fails queued calls with `session_control_held` naming `released` (`idle` or `lost`); a new call made after that fall-back runs.
- A Gesture sends input only while it holds the Page's one gesture order, so the stop is read right after that order is taken, before each attempt. Input already begun finishes as a pair (down with up), and any key or button left held is released first. The holder's input takes the same gesture order, keeping it from interleaving. A pending navigation is not recalled; the person's own navigation interrupts it.
- An Agent's task checks between steps and drops the model call in flight, returning `ended: stopped` with `abort` and `by: person` (keeping its steps and partial answer per [ADR 0100](0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md); no Plan is promoted). A stopped Gesture or AI verb raises `call_cancelled` with `by: person` and the person named. An Effect in flight finishes or is reported uncertain; one not yet sent is never sent.
- A Human pause (`page.pause()`, [ADR 0092](0092-sessions-open-from-their-source-page-pause-waits-for-a-person-and-a-secret-is-a-placeholder-bound-to-domains.md)) keeps its rules: taking control during a pause does not cancel the paused call; `hand_back` ends the pause as "Done" does; and `pause_resolved` under a take made before the pause began ends the pause and keeps the lock.
- Ways round the turn: `page.lend()` ([ADR 0089](0089-a-page-is-lent-through-an-endpoint-that-shows-only-its-session-and-collie-joins-other-crawlers-by-borrowing.md)) on an attended Session is refused with `setting_not_applicable` naming `session.attended`; a crawl's Session pool refuses `session.attended`; a Client acting for a model reads nothing of a Page while a person holds control ([#659](https://github.com/goodfetch/goodfetch/issues/659)'s rule widened from a Human pause to any held control, waiting bounded by its timeout). Two known limits are documented: a person's physical input in a headful desktop window cannot be seen by the engine, and `evaluate` keeps [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)'s `Read` class.

### Staying alive and resuming

- While a Session is attended and the program holds no handler ([ADR 0104](0104-a-crawl-declares-its-hooks-per-stage-in-code-a-hook-returns-its-change-and-a-program-registers-its-own-plugins-by-name.md)), the Run outlives its Connection ([ADR 0078](0078-an-sdk-program-opens-an-explicit-engine-connection-and-closes-only-what-it-started.md)) until `session.attended.unwatched_stop` (`1 hour` by default, `null` never stops) has passed with no Connection watching and nobody holding control; it then checkpoints and stops at a Safe point as `run.pause` does, resumable by its Run ID. The Daemon takes a hold for such a Run so its idle stop waits. A Run with a handler in the program stops as [ADR 0078](0078-an-sdk-program-opens-an-explicit-engine-connection-and-closes-only-what-it-started.md) says; on an Attached engine, the Run ends with the engine.
- Resuming (`run.resume` or a start by Run ID, [ADR 0102](0102-a-program-names-its-run-by-an-id-that-a-start-resumes-ends-it-with-a-run-report-and-reads-what-waits-and-why.md)) is asked by a Client, never automatic. From its committed state (the run file on this machine or an imported Checkpoint elsewhere), the Session comes back under its ID with its settings, the lock `free` and the turn `waiting` (no control restored, no call resumed).
- With `session.attended.keep_state` on (default `true`), the engine captures the Session's cookies, storage and open Page URLs and seals them under the Run's key ([ADR 0015](0015-secret-references-and-caller-held-run-keys.md)). Captures happen whenever the lock leaves `held`, when an AI verb or Agent's task ends, and at a Checkpoint or stop, never per Gesture. At a resume, each open Page navigates again through the guard and the domain policy; a refused URL stays blank with a warning. A Borrowed browser keeps its own state and only reattaches.

### Rights, records and Shared paths

- **Rights.** The holder is a Connection together with its principal, not the principal alone, so two Connections of one OS user are two parties. A viewer reads; a member takes, hands back and hands over; an operator forces; on a local Daemon with no accounts, the OS user holds all three. A Connection whose person is checked gives a Step-up on its first take in a Session (`session.attended.control_step_up: first`), or on every take when `every`, then signs each call with its session key.
- **Records.** Each take, hand back, hand-over, force, and idle or lost release goes to the Audit log with the person and surface; no keystroke ever does. The Run trace records each change of control. Time a person holds a Page counts as Usage and toward Limits as ever.
- **Shared paths ([ADR 0140](0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md)).** No new Shared path, and no Cost contract changes:
  - `C3` (`goodfetch-page`'s guard): adds 0 counted work; the turn is one in-memory read at admission and one after the gesture order, with a new B2 cell for an attended Session matching the plain cell.
  - `C2` (`goodfetch-page`'s driver): adds 0; a model's held read sends nothing until released; a person's own reads stay `C2.live_view_commands`.
  - `C1` (`goodfetch-cdp`'s connection): state capture commands are ordinary commands per capture, never per action.
  - `E1` (`rpc`): each new operation and event is 1 decode or 1 encode on B3; relayed messages enter `rpc`'s one framing.
  - `E2` (`audit`): 1 entry per change of control by a person, none for automation starting or ending.
  - `E5` (`run_trace`): 1 entry per change of control through its one writer.
  - `F2` (`run_state`): a capture is one write job through the writer per capture, never per attempt.

## Considered Options

- **Naming the state `agent` instead of `automation`:** rejected. A single AI extraction is not an Agent, and a program's plain click is neither.
- **Extending the Control lock with automation states:** rejected. The lock lives in `live_view` and `free` is what [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md) means; a separate turn in `sessions` keeps one holder while leaving the lock's table clean.
- **Allowing Automation calls only from `waiting`:** rejected. It would break `Promise.all` over Gestures on two Pages and [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md)'s side-by-side Pages.
- **A per-call `when_held` argument:** rejected. It would change every Gesture's parameters; `session.attended.when_held` stays a setting, and a per-call argument stays additive later.
- **Keeping queued calls waiting after an `idle` or `lost` release:** rejected. It would leave callers hanging until timeout with no signal, or start automation behind an absent holder against [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md).
- **`Reach::PersonOnly` on control operations:** rejected. It would require a passkey Step-up on every turn through [#1643](https://github.com/goodfetch/goodfetch/issues/1643); SDK reach with dispatch refusal on `mcp` and `worker` plus `session.attended.control_step_up` covers both.
- **`session.attended.keep_state: false` by default, or capturing per Gesture:** rejected. Defaulting `keep_state` off would reopen an empty window on resume; capturing per Gesture would add work on `C4` and `F2`.

## Consequences

- **Amends [ADR 0031](0031-console-is-an-ordinary-client-over-a-run-index.md):** taking control is no longer only during a Human pause; `pause_resolved` under a take made before the pause began ends the pause and keeps the lock on an attended Session; and the holder is a Connection together with its principal.
- **Amends [ADR 0078](0078-an-sdk-program-opens-an-explicit-engine-connection-and-closes-only-what-it-started.md):** a Run with an attended Session and no handler in the program outlives its Connection until `session.attended.unwatched_stop`.
- **Amends [ADR 0085](0085-collies-page-api-keeps-playwrights-names-strictness-waits-values-cross-as-json-and-unanswered-requests-fall-through.md):** Gestures on a held attended Session fail with `session_control_held` or wait under `session.attended.when_held`, and stop at their next Safe point when control is taken.
- **Amends [ADR 0092](0092-sessions-open-from-their-source-page-pause-waits-for-a-person-and-a-secret-is-a-placeholder-bound-to-domains.md):** `pause_resolved` under a take made before the pause began ends the pause and keeps the lock, and [#659](https://github.com/goodfetch/goodfetch/issues/659)'s rule withholding Page reads from a Client acting for a model is widened from a Human pause to any held control.
- **Amends [ADR 0100](0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md):** a person taking control stops an Agent's task between steps, dropping the model call in flight and returning `ended: stopped` with `abort` and `by: person`, without promoting a Plan.
- **Amends [ADR 0102](0102-a-program-names-its-run-by-an-id-that-a-start-resumes-ends-it-with-a-run-report-and-reads-what-waits-and-why.md):** a resume restores an attended Session in `waiting` with its sealed cookies, storage and open Page URLs when `session.attended.keep_state` is on, and resumes no call.
- **Amends [ADR 0113](0113-a-human-pause-whose-page-closes-raises-call-cancelled-naming-what-closed-and-a-lost-live-view-ends-no-pause.md):** `call_cancelled`'s `by` gains `person` from any Client taking control, with `closed` absent since nothing closed.
- **Notes on [ADR 0079](0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md), [ADR 0015](0015-secret-references-and-caller-held-run-keys.md) and [ADR 0089](0089-a-page-is-lent-through-an-endpoint-that-shows-only-its-session-and-collie-joins-other-crawlers-by-borrowing.md):** `session_control_held` joins `RefusedError`, the Session table gains the sealed state field under the Run's key, and `page.lend()` is refused on an attended Session with `setting_not_applicable`.
- **[ADR 0140](0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md):** no new Shared path and no Cost contract changes.
- **`GLOSSARY.md`:** **Attended Session** and **Automation call** join it, and **Live view** is updated to cover taking control at any time in an Attended Session.
