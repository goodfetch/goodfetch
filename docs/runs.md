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
