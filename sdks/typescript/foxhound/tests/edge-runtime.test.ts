// Edge runtimes are Clients only (ADR 0049; spec #611, issue #1498): an edge
// function running under `workerd`'s `navigator.userAgent` or Vercel's
// `EdgeRuntime` global connects to a Daemon over WebSocket. `fetchBackends`,
// `sinks`, a crawl's handlers, and a Hook in code each fail locally with
// `edge_handlers_unsupported` and a `fix` naming a Recipe on the Daemon before
// anything is sent, while a code-free crawl detaches cleanly over WebSocket.
// Full runs on native `workerd` and Vercel's runtime binary wait on #1421.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { startScriptedDaemon, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const DAEMON_TOKEN = "edge-daemon-token";
const SCRIPT = "connect/foxhound-edge-remote-daemon.json";

const EDGE_RUNTIMES = [
  { id: "cloudflare_workers", label: "workerd (Cloudflare Workers)" },
  { id: "vercel_edge", label: "Vercel's edge runtime" },
] as const;

describe(
  "Foxhound on edge runtimes against a Daemon over WebSocket",
  { tags: ["hermetic"] },
  () => {
    for (const runtime of EDGE_RUNTIMES) {
      test(
        `${runtime.label}: handlers, Hooks in code, fetchBackends and sinks fail edge_handlers_unsupported naming a Recipe while a code-free crawl detaches`,
        // Declares stories alone: the error is raised locally before any wire
        // frame, so the unit test in collie-client declares `error:edge_handlers_unsupported`.
        { tags: ["story:11-7", "story:11-1126"] },
        async ({ testEnv, processes }) => {
          const daemon = await startScriptedDaemon(testEnv, processes, SCRIPT, "websocket");
          const out = join(testEnv.folder, `edge-${runtime.id}.json`);
          try {
            const program = processes.spawn(
              process.execPath,
              [
                "--no-warnings",
                join(import.meta.dirname, "fixtures", "edge-function.ts"),
                runtime.id,
                out,
                `ws://${daemon.address}`,
                DAEMON_TOKEN,
              ],
              { env: testEnv.env, cwd: testEnv.folder },
            );
            const stderr: Buffer[] = [];
            program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
            program.child.stdin.end();
            const exit = await program.exit;

            expect({ exit, stderr: Buffer.concat(stderr).toString() }).toMatchObject({
              exit: { code: 0, signal: null },
              stderr: "",
            });

            const daemonExit = await daemon.exit;
            expect(daemonExit).toMatchObject({ code: 0, signal: null });
          } finally {
            await daemon.kill();
          }

          const expectedHandlerError = (operation: string) => ({
            name: "EdgeHandlersUnsupportedError",
            code: "edge_handlers_unsupported",
            operation,
            fix: expect.stringContaining("Recipe on the Daemon"),
            details: { runtime: runtime.id, operation },
          });

          expect(JSON.parse(readFileSync(out, "utf8"))).toMatchObject({
            fetchBackends: expectedHandlerError("connect"),
            sinks: expectedHandlerError("connect"),
            crawlHandlers: expectedHandlerError("crawl.start"),
            hookInCode: expectedHandlerError("crawl.start"),
            detachedRunId: "edge-code-free",
          });
        },
      );
    }
  },
);
