// An edge function exercising Foxhound against a remote Daemon over WebSocket
// (ADR 0049): sets the marker of `workerd` (`navigator.userAgent ===
// "Cloudflare-Workers"`) or Vercel's edge runtime (`globalThis.EdgeRuntime`)
// before loading the SDK, then proves that:
// 1. `fetchBackends` and `sinks` on `connect()` fail `edge_handlers_unsupported`
//    with a `fix` naming a Recipe on the Daemon before sending anything;
// 2. `startCrawl` with a crawl's handlers or a Hook in code fails
//    `edge_handlers_unsupported` with a `fix` naming a Recipe on the Daemon
//    before sending `crawl.start`;
// 3. A code-free crawl (`extraction` + `detached: true`) succeeds over the
//    request-scoped WebSocket connection and closes without aborting.
import { writeFileSync } from "node:fs";

declare global {
  /** Vercel's edge runtime's own global, which names it. */
  var EdgeRuntime: string | undefined;
}

const [runtimeKind, out, url, token] = process.argv.slice(2);
if (
  (runtimeKind !== "vercel_edge" && runtimeKind !== "cloudflare_workers") ||
  out === undefined ||
  url === undefined ||
  token === undefined
) {
  throw new TypeError(
    "usage: edge-function.ts <vercel_edge|cloudflare_workers> <out-file> <ws-url> <token>",
  );
}

if (runtimeKind === "vercel_edge") {
  globalThis.EdgeRuntime = "edge-runtime";
} else {
  // oxlint-disable-next-line no-restricted-properties -- Node's `globalThis.navigator` is getter-only; this fixture runs in its own child process to emulate workerd's `navigator.userAgent` global (ADR 0049).
  Object.defineProperty(globalThis, "navigator", {
    value: { userAgent: "Cloudflare-Workers" },
    configurable: true,
  });
}

const { Crawl, Foxhound, isFoxhoundError, seed } = await import("@goodfetch/foxhound");

function serializeError(error: unknown): Record<string, unknown> {
  return isFoxhoundError(error)
    ? {
        name: error.name,
        code: error.code,
        operation: error.operation,
        message: error.message,
        fix: error.fix,
        details: error.details,
      }
    : { failed: String(error) };
}

async function captureFailure(run: () => Promise<unknown>): Promise<Record<string, unknown>> {
  try {
    await run();
    return { unexpected: "succeeded" };
  } catch (error) {
    return serializeError(error);
  }
}

const remote = { url, token };

// 1. SDK handlers (`fetchBackends` and `sinks`) fail locally before opening a WebSocket.
const fetchBackends = await captureFailure(() =>
  // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
  Foxhound.connect({
    engine: remote,
    project: null,
    env: {},
    fetchBackends: {
      own: async () => ({ status: 200, headers: {}, body: new Uint8Array() }),
    },
  }),
);

const sinks = await captureFailure(() =>
  // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
  Foxhound.connect({
    engine: remote,
    project: null,
    env: {},
    sinks: {
      own: async () => {},
    },
  }),
);

// 2. Connect to the Daemon over WebSocket with no SDK handlers.
// oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
const foxhound = await Foxhound.connect({
  engine: remote,
  project: null,
  env: {},
});

const crawlWithHandler = new Crawl();
const page = crawlWithHandler.label("page");
crawlWithHandler.handle(page, async () => {});

const crawlHandlers = await captureFailure(() =>
  foxhound.startCrawl(crawlWithHandler, { seeds: [seed("https://example.com/", page)] }),
);

const crawlWithHook = new Crawl();
const hooked = crawlWithHook.label("page");
crawlWithHook.handle(hooked, async () => {});
crawlWithHook.beforeRequest(() => ({}), { name: "edge-hook" });

const hookInCode = await captureFailure(() =>
  foxhound.startCrawl(crawlWithHook, { seeds: [seed("https://example.com/", hooked)] }),
);

// 3. Code-free detached crawl succeeds over WebSocket on the edge runtime.
const detachedRun = await foxhound.startCrawl(
  { extraction: { formats: { markdown: true } } },
  { seeds: [{ url: "https://example.com/", label: "page" }], detached: true },
);
const detachedRunId = detachedRun.id();
await detachedRun.close();
await foxhound.close();

writeFileSync(
  out,
  JSON.stringify({
    fetchBackends,
    sinks,
    crawlHandlers,
    hookInCode,
    detachedRunId,
  }),
);
