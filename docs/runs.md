---
title: Runs
description: How a program's Run stops, finishes and resumes, and how a service closes it when the process is told to stop.
products: [collie, foxhound]
---

# Runs

This guide is for a person whose program starts a Run with `start()`, and for a service that must end cleanly when it is told to stop.

## Stopping and finishing

Use `close()` to stop work you intend to resume. Use `finish()` to finish a program's Run.

- **The scope stops.** TypeScript's `await using`, Python's `async with` and `with`, and dropping Rust's Run each stop a Run that still runs, `stopped` and `incomplete`, as `close()` does (ADR 0078). After a clean stop, starting with the same Run ID and inputs resumes from committed state. A Limit that still holds the Run can prevent this.
- **Only `finish()` ends it finished.** Finishing also judges the Run's Verdict and promotes its Plan versions, so it is never an implicit consequence of a block ending; and only Python's scope could tell a normal exit from an error (ADR 0117). Rust's `RunReport` is `#[must_use]`, so a program that drops `finish()`'s report is warned.
- **Closing is idempotent.** Closing again does nothing, and every later call on the Run, or on a value it opened, fails with `closed`.

## After a lost reply

If you lost the response to a start, look up the original Run ID before deciding whether to resume. Reading a Run does not restart it. Starting again can resume a stopped or failed Run, even if you only wanted its report. A live writer can cause `run_in_use`. A finished Run returns its ending without calling the handler again (ADR 0102).

Keep the Run ID until you finish checking the result. After you discard a Run, its name can identify new work. An earlier lookup alone cannot tell you that the current Run is still the one you selected.

Read Lifecycle, Verdict and Completeness separately. Progress can lead the committed results. The end of a progress stream alone gives no proof that the Run ended.

{/* products: foxhound */}
A crawl can finish with incomplete coverage. A successful check on the Records you have cannot tell you whether all the pages in scope were reached.
{/* end products */}

## Attached and detached Runs

A Run whose work needs the program to stay connected — `start()` and `startCrawl()` with handlers — stays attached and takes no `detached` option in TypeScript or Python (ADRs 0078, 0102). Only a code-free Run on a Daemon (`startRecipe`, `startCatalogRun`, or a code-free `startCrawl` given `extraction` or a `CrawlDeclaration` and no handler) accepts `detached`: closing its handle then frees only the handle while the Run keeps going on the Daemon.

A Hook in code or a registered SDK handler (`fetchBackends`, `sinks`, `extractors`, or any other Plugin kind) chosen by settings or by `registered` makes the Run non-detachable: starting it with `detached` fails with `detach_unsupported`, whose `fix` names the key that chose the handler (ADRs 0102, 0104). On edge runtimes (`workerd`, Vercel's edge runtime and Deno Deploy), whose request-scoped WebSocket connection ends with the request, registering `fetchBackends` or `sinks` fails at `connect()`, and starting a crawl with handlers or a Hook in code fails at `startCrawl()`, each at once with `edge_handlers_unsupported` and a `fix` naming a Recipe on the Daemon (ADR 0049).

## Signals

In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs no signal handler, and a signal the program does not handle ends it as a crash would (ADRs 0078, 0093).

After a crash, recover from the local run file if it is usable or from an independently saved Checkpoint.

{/* products: foxhound */}
In a crawl, the attempts that committed state still shows in flight count as `handler_lost` against `crawl.retry.max` (ADR 0093). A successful `close()` returns those requests to pending work without charging a lost attempt.
{/* end products */}

With effective `run_state.batch.sync: off`, recovery discards the marked Run folder after an abrupt exit. That can remove a Checkpoint kept inside it. A resume can report `run_not_found` and a start can begin new work. To keep a recovery point, complete a Checkpoint outside that folder while the Run is healthy. Do not try to turn the unclean state into a trusted Checkpoint after the crash. Check the destination before repeating a delivery, since it may already have the result.

The SDK starts its Attached engine in a process group of its own, so a terminal's Ctrl+C reaches only the program, and the engine is still there when the program closes its Run (ADR 0078).

- **Python:** `SIGINT` raises `KeyboardInterrupt`, which unwinds through `with` and `async with` into `close()`. `SIGTERM` ends the process at once unless the program handles it, for example with a `signal.signal` handler that raises an exception the scope unwinds through.
- **TypeScript (Node):** both signals end the process at once. Listen with `process.once("SIGINT", …)` and `process.once("SIGTERM", …)`, and close the Run in the listener before the process exits.
- **Rust:** both signals end the process at once. Wait for them with `tokio::signal::ctrl_c()` and `tokio::signal::unix::signal(SignalKind::terminate())`, and close the Run before `main` returns.

## Session recovery and persistence failures

When an action has already reached the site (for example a click, form fill, script, or navigation) and the engine fails to capture, verify consent scope for, encrypt, or store the resulting Session state, it raises `session_persistence_failed` (`unavailable`, `retryable: false`; ADRs 0048, 0092, 0142).

- **Do not automatically repeat dispatched input:** when `details.input_dispatched` is `true`, the action may already have reached the site. Verify the outcome at the site before continuing, rather than retrying the call. Even if a later read succeeds, the Run preserves the original delivery evidence and non-retryable classification.
- **Distinguish last durable state from latest observation:** the Run's report records `verdict: "needs_review"`, the `session_recovery_unconfirmed` warning, and per-Session entries in `session_recovery`. Both `session_recovery` and the Run's Timeline (`trace/provenance.jsonl`) keep `last_durable` (the last snapshot confirmed written to run state) separate from `latest_observation` (the latest live browser snapshot), reporting counts and domains only with zero raw credentials.
- **Unsafe saves are withheld and prior Saved identities stay intact:** if consent-scope capture times out or consent-scope evidence is lost across restart (`stage: "consent_scope"`), or if an explicit `session.save_identity` fails at `capture`, `encryption`, or `storage`, the engine withholds overwriting the Saved identity, retains any previous usable Saved identity intact (`details.saved_identity_retained`), and reports unconfirmed recovery.
- **Pre-input refusals stay distinct:** refusals raised before any site input — such as `session_not_savable` (`program`), `domain_not_allowed` (`refused`), or `secret_input_refused` (`refused`) — keep their own codes and never report `session_persistence_failed`.
- **Withheld proxied hops vs. sent proxy failures:** when a proxied Session cannot obtain its mandatory proxy Permit from the Politeness store (whether opening the store or taking a Permit fails), the engine withholds the hop unsent and raises `run_state_unavailable` (`retryable: false`, zero bytes sent to proxy or origin, never falling back to a direct connection and never blaming the site or proxy capacity). By contrast, `proxy_unavailable` and `proxy_auth_failed` report failures on requests that were actually sent to the proxy (ADR 0053).

### Handling `session_persistence_failed`

```ts no_run
import type { Page } from "{{npm}}";
declare const page: Page;
// ---cut---
import { SessionPersistenceFailedError } from "{{npm}}";

try {
  await page.locator("#submit").click();
} catch (error) {
  if (error instanceof SessionPersistenceFailedError) {
    // Non-retryable: inspect `inputDispatched` before deciding next steps.
    if (error.typedDetails?.inputDispatched) {
      // Do not repeat the click; reconcile at the site and inspect run.finish().
    }
  }
  throw error;
}
```

```python no_run
from goodfetch_collie_client.generated.errors import SessionPersistenceFailedError
from goodfetch_collie_client.generated.handles import AsyncPage


async def submit_form(page: AsyncPage) -> None:
    try:
        await page.locator("#submit").click()
    except SessionPersistenceFailedError as err:
        # Non-retryable: never repeat dispatched input automatically.
        if err.typed_details is not None and err.typed_details.input_dispatched:
            # Verify the site outcome and inspect RunReport.session_recovery.
            raise
        raise
```

```rust no_run
# use {{import}}::Error;
use {{import}}::ErrorCode;
use goodfetch_protocol::page::session::SessionPersistenceFailedDetails;

# fn handle(error: &Error) {
if error.code() == ErrorCode::SESSION_PERSISTENCE_FAILED {
    if let Some(details) = error.details::<SessionPersistenceFailedDetails>() {
        if details.input_dispatched {
            // Do not automatically repeat the action; verify at the site and
            // inspect the Run report's `session_recovery` and Timeline.
        }
    }
}
# }
```
