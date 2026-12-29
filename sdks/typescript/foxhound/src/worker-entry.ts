// Entry point for forked TypeScript Crawl worker processes (ADR 0024).
// Phase 1 (`init`): imports the user's Crawl module and connects to the
// Attached engine's private endpoint or Daemon before `crawl.start`.
// Phase 2 (`serve`): joins `runId` via `crawl.serve` and serves
// `crawl_request.handle` requests until the Run ends or `stop` arrives.
import {
  fromWire,
  openWorkerConnection,
  toWire,
  type ClientConnection,
} from "@goodfetch/collie-client/runtime";
import { ActiveAttempts, AttemptRunner } from "./attempt.ts";
import { Crawl } from "./crawl.ts";
import type { CrawlReadHost } from "./crawl-reads.ts";
import { CrawlRun } from "./crawl-run.ts";
import {
  type CrawlHookHandleParams,
  type CrawlRequestHandleParams,
  type FoxhoundOperationTypes,
} from "./generated/index.ts";
import { foxhoundWire, type FoxhoundWireType } from "./generated/wire.ts";
import { foxhound } from "./product.ts";
import type { ParentToWorkerMessage, WorkerToParentMessage } from "./workers.ts";

let pendingSend: Promise<void> = Promise.resolve();

function sendToParent(message: WorkerToParentMessage): Promise<void> {
  if (typeof process.send !== "function" || !process.connected) {
    return Promise.resolve();
  }
  const send = process.send.bind(process);
  const sent = new Promise<void>((resolveSend) => {
    try {
      send(message, () => {
        // Parent disconnect/EPIPE during exit is expected; resolve so shutdown continues.
        resolveSend();
      });
    } catch {
      // Parent already disconnected or exited.
      resolveSend();
    }
  });
  pendingSend = pendingSend.then(() => sent);
  return sent;
}

function isParentMessage(value: unknown): value is ParentToWorkerMessage {
  if (typeof value !== "object" || value === null || !("type" in value)) return false;
  return value.type === "init" || value.type === "serve" || value.type === "stop";
}

let loadedCrawl: Crawl | undefined;
let activeConnection: ClientConnection | undefined;
let activeRun: CrawlRun | undefined;
let stopController: AbortController | undefined;
let shuttingDown = false;

async function shutdown(): Promise<void> {
  if (shuttingDown) return;
  shuttingDown = true;
  stopController?.abort();
  try {
    await activeRun?.close();
  } catch {
    // Closing an already-ended worker run is best-effort.
  }
  try {
    await activeConnection?.close();
  } catch {
    // Closing an already-ended worker connection is best-effort.
  }
  await pendingSend;
  process.exit(0);
}

async function initWorker(
  message: Extract<ParentToWorkerMessage, { readonly type: "init" }>,
): Promise<void> {
  let loaded: unknown;
  try {
    loaded = await import(message.moduleUrl);
  } catch (cause) {
    await sendToParent({
      type: "error",
      kind: "not_importable",
      message: `worker failed to import Crawl module ${message.module}: ${String(cause)}`,
      module: message.module,
      exportName: message.exportName,
    });
    process.exit(1);
  }
  const exported =
    typeof loaded === "object" && loaded !== null
      ? Reflect.get(loaded, message.exportName)
      : undefined;
  if (!(exported instanceof Crawl)) {
    await sendToParent({
      type: "error",
      kind: "not_importable",
      message: `export "${message.exportName}" of ${message.module} is not a Crawl`,
      module: message.module,
      exportName: message.exportName,
    });
    process.exit(1);
  }
  loadedCrawl = exported;

  try {
    activeConnection = await openWorkerConnection(foxhound, message.target);
  } catch (cause) {
    await sendToParent({
      type: "error",
      kind: "other",
      message: `worker failed to connect to engine: ${String(cause)}`,
    });
    process.exit(1);
  }
  await sendToParent({ type: "connected", pid: process.pid });
}

async function serveRun(runId: string): Promise<void> {
  const connection = activeConnection;
  const crawl = loadedCrawl;
  if (connection === undefined || crawl === undefined) {
    await sendToParent({
      type: "error",
      kind: "other",
      message: "worker received serve before init completed",
    });
    process.exit(1);
  }
  const calls = connection.caller<FoxhoundOperationTypes>(foxhoundWire);
  const crawlHost: CrawlReadHost = { connection, calls };
  const attempts = new ActiveAttempts();
  const run = await connection.startRun<CrawlRun>(
    "crawl.serve",
    () =>
      Promise.resolve({
        runId,
        lifecycle: "running",
        startedAs: "resumed",
        needs: "foxhound",
      }),
    (host, started) => new CrawlRun(host, started, crawl, crawlHost, { detached: true, attempts }),
  );
  activeRun = run;
  const runner = new AttemptRunner({
    runId: run.id(),
    crawl,
    crawlHost,
    attempts,
    run,
  });

  connection.serve("crawl_request.handle", async (params, signal) =>
    runner.handleRequest(
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine requests are not validated beyond `hello`'s protocol version (STYLE.md).
      fromWire(
        params,
        { type: "CrawlRequestHandleParams" satisfies FoxhoundWireType },
        foxhoundWire.types,
      ) as CrawlRequestHandleParams,
      signal,
    ),
  );
  connection.serve("crawl_hook.handle", async (params, signal) =>
    toWire(
      await runner.handleHook(
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine requests are not validated beyond `hello`'s protocol version (STYLE.md).
        fromWire(
          params,
          { type: "CrawlHookHandleParams" satisfies FoxhoundWireType },
          foxhoundWire.types,
        ) as CrawlHookHandleParams,
        signal,
      ),
      { type: "CrawlHookHandled" satisfies FoxhoundWireType },
      foxhoundWire.types,
    ),
  );

  stopController = new AbortController();
  const serving = calls.call("crawl.serve", { runId }, { signal: stopController.signal });
  // Attach a rejection handler synchronously before awaiting `sendToParent` so an
  // early abort, cancellation, or transport close cannot trigger `ERR_UNHANDLED_REJECTION`
  // while the ready IPC handshake is in flight.
  void serving.catch(() => undefined);
  try {
    await sendToParent({ type: "ready", pid: process.pid });
    await serving;
  } catch {
    // Run ended, cancelled, engine stopped, or parent IPC send failed.
  }
  await shutdown();
}

process.on("message", (raw: unknown) => {
  if (!isParentMessage(raw)) return;
  if (raw.type === "stop") {
    void shutdown();
    return;
  }
  if (raw.type === "init") {
    void initWorker(raw);
    return;
  }
  void serveRun(raw.runId);
});

process.on("disconnect", () => {
  void shutdown();
});
