// Runs that keep handlers in the program stay attached (spec #611, issue #1498;
// ADRs 0078, 0102, 0104): a code-free crawl detaches on a Daemon and outlives
// closing its handle and Connection, while a detached start on an Attached
// engine or a Run with a Hook in code, a handler, or a registered SDK handler
// (`fetchBackends` via `registered`, `sinks` via settings) fails with
// `detach_unsupported` whose `fix` names the choosing key.
import {
  DetachUnsupportedError,
  Foxhound,
  type CrawlDeclaration,
  type CrawlSettings,
  type JSONValue,
} from "@goodfetch/foxhound";
import { taskStartUrl, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

function asObject(value: JSONValue): Readonly<Record<string, JSONValue>> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new TypeError(`expected JSON object, got ${JSON.stringify(value)}`);
  }
  return Object.fromEntries(Object.entries(value));
}

const fastSettings: CrawlSettings = {
  politeness: { domain: { delay: 0 } },
  sitePreferences: { respectRobotsTxt: false },
};

describe("attached runs and detached refusals", { tags: ["hermetic"] }, () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 1498);

  test(
    "code-free crawl detaches on a Daemon while Hook in code, handler, registered fetchBackend, sink and Attached engine refuse with detach_unsupported naming the choosing key",
    { tags: ["story:11-1084"] },
    async ({ env, testEnv, provingGround, processes }) => {
      const productUrl = await taskStartUrl(provingGround, "catalog/2");
      const foxhoundBin = toolPath(testEnv.tools, "foxhound");

      // 1. Attached engine refuses detached code-free crawl naming `engine: daemon`.
      {
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        await using attached = await Foxhound.connect({ env, engine: "attached" });
        let refused: unknown;
        try {
          await attached.startCrawl(
            { extraction: { formats: { markdown: true }, follow: "none" } },
            {
              seeds: [{ url: productUrl, label: "page" }],
              detached: true,
              settings: fastSettings,
            },
          );
        } catch (error) {
          refused = error;
        }
        expect(refused).toBeInstanceOf(DetachUnsupportedError);
        expect(refused).toMatchObject({
          code: "detach_unsupported",
          fix: expect.stringContaining("engine: daemon"),
          details: { key: "engine" },
        });
      }

      // 2. Daemon: code-free crawl detaches; Hook in code, handler, and SDK handlers refuse.
      let daemonClient: Foxhound | undefined;
      let withFetchBackend: Foxhound | undefined;
      let withSink: Foxhound | undefined;
      let observer: Foxhound | undefined;
      let daemonAttempted = false;
      let stopExit: { readonly code: number | null } | undefined;
      try {
        daemonAttempted = true;
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        daemonClient = await Foxhound.connect({ env, engine: "daemon" });
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        observer = await Foxhound.connect({ env, engine: "daemon" });

        // 2a. Code-free crawl (`extraction`) starts detached and outlives closing handle + Connection.
        const detachedId = "ts-attached-runs-code-free";
        const detachedRun = await daemonClient.startCrawl(
          { extraction: { formats: { markdown: true }, follow: "none" } },
          {
            seeds: [{ url: productUrl, label: "page" }],
            runId: detachedId,
            detached: true,
            settings: { ...fastSettings, crawl: { keepAlive: true } },
          },
        );
        await detachedRun.close();

        // 2b. Detached `crawl.start` with a Hook in code fails naming `hooks`.
        let hookRefused: unknown;
        try {
          await daemonClient.call("crawl.start", {
            seeds: [{ url: productUrl, label: "page" }],
            extraction: { formats: { markdown: true }, follow: "none" },
            hooks: [{ name: "inspect", stage: "before_request" }],
            detached: true,
          });
        } catch (error) {
          hookRefused = error;
        }
        expect(hookRefused).toBeInstanceOf(DetachUnsupportedError);
        expect(hookRefused).toMatchObject({
          code: "detach_unsupported",
          fix: expect.stringContaining("hooks"),
          details: { key: "hooks" },
        });

        // 2c. Detached `crawl.start` with handlers (no extraction/declaration) fails naming `extraction`.
        let handlerRefused: unknown;
        try {
          await daemonClient.call("crawl.start", {
            seeds: [{ url: productUrl, label: "page" }],
            labels: { page: {} },
            detached: true,
          });
        } catch (error) {
          handlerRefused = error;
        }
        expect(handlerRefused).toBeInstanceOf(DetachUnsupportedError);
        expect(handlerRefused).toMatchObject({
          code: "detach_unsupported",
          fix: expect.stringContaining("extraction"),
          details: { key: "extraction" },
        });

        // 2d. Registered `fetchBackends` (chosen by `registered`) fails naming `fetch.backend`.
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        withFetchBackend = await Foxhound.connect({
          env,
          engine: "daemon",
          fetchBackends: {
            "own-http": async () => ({ status: 200, headers: {}, body: new Uint8Array() }),
          },
        });
        let fetchRefused: unknown;
        try {
          await withFetchBackend.startCrawl(
            { extraction: { formats: { markdown: true }, follow: "none" } },
            {
              seeds: [{ url: productUrl, label: "page" }],
              detached: true,
              settings: fastSettings,
            },
          );
        } catch (error) {
          fetchRefused = error;
        }
        expect(fetchRefused).toBeInstanceOf(DetachUnsupportedError);
        expect(fetchRefused).toMatchObject({
          code: "detach_unsupported",
          fix: expect.stringContaining("fetch.backend"),
          details: { key: "fetch.backend" },
        });

        // 2e. Registered `sinks` chosen by a declaration's `settings` fails naming `sinks.own-sink`.
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        withSink = await Foxhound.connect({
          env,
          engine: "daemon",
          sinks: {
            "own-sink": async () => {},
          },
        });
        const declWithSink: CrawlDeclaration = {
          labels: [{ name: "page" }],
          datasets: [{ name: "pages" }],
          settings: {
            sinks: {
              "own-sink": { datasets: ["pages"], mode: "append" },
            },
          },
        };
        let sinkRefused: unknown;
        try {
          await withSink.startCrawl(declWithSink, {
            seeds: [{ url: productUrl, label: "page" }],
            detached: true,
            settings: fastSettings,
          });
        } catch (error) {
          sinkRefused = error;
        }
        expect(sinkRefused).toBeInstanceOf(DetachUnsupportedError);
        expect(sinkRefused).toMatchObject({
          code: "detach_unsupported",
          fix: expect.stringContaining("sinks.own-sink"),
          details: { key: "sinks.own-sink" },
        });

        // Close starter connection and confirm detached code-free crawl is still alive & finishes.
        await daemonClient.close();
        const finished = asObject(await observer.call("run.finish", { run_id: detachedId }));
        expect(finished["lifecycle"]).toBe("finished");
      } finally {
        await Promise.allSettled([
          withSink?.close(),
          withFetchBackend?.close(),
          daemonClient?.close(),
          observer?.close(),
        ]);
        if (daemonAttempted) {
          const stop = processes.spawn(foxhoundBin, ["daemon", "stop"], { env });
          stop.child.stdout.resume();
          stop.child.stderr.resume();
          stopExit = await stop.exit;
        }
      }
      expect(stopExit).toMatchObject({ code: 0 });
    },
  );
});
