// Daemon groups from the client (ADR 0055; issue 1358): the
// `daemon-group-client` client conformance case and streaming `run_moved`
// redirect played against the Scripted engine in WebSocket mode using
// corpus scripts under `test-support/fixtures/engine-scripts/daemon/`.
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { describe, expect } from "vitest";
import {
  Collie,
  LeadUnreachableError,
  RunMovedError,
  UnavailableError,
  type RunProgress,
} from "@goodfetch/collie";
import { startScriptedDaemon, test, type TestEnvDescription } from "@goodfetch/test-support";

const RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const TOKEN = "test-group-token";
const PLACEHOLDER_B1 = "ws://127.0.0.1:10001";
const PLACEHOLDER_B2 = "ws://127.0.0.1:10002";
const COVERS = ["story:11-133", "error:run_moved", "error:lead_unreachable"] as const;

async function patchCorpusScript(
  testEnv: TestEnvDescription,
  corpusRel: string,
  name: string,
  replacements: ReadonlyArray<readonly [string, string]>,
): Promise<string> {
  const source = new URL(
    `../../../../test-support/fixtures/engine-scripts/${corpusRel}`,
    import.meta.url,
  );
  let text = await readFile(source, "utf8");
  for (const [from, to] of replacements) {
    text = text.replaceAll(from, to);
  }
  const path = join(testEnv.folder, name);
  await writeFile(path, text);
  return pathToFileURL(path).href;
}

describe("Daemon groups from the client (ADR 0055)", { tags: ["hermetic"] }, () => {
  test(
    "follows run_moved once, pins groupMember, and surfaces lead_unreachable",
    { tags: ["client_case/daemon-group-client", "daemon", ...COVERS] },
    async ({ testEnv, processes, clientCase }) => {
      const b1 = await startScriptedDaemon(
        testEnv,
        processes,
        "daemon/group-member-b1.json",
        "websocket",
      );
      const b2 = await startScriptedDaemon(
        testEnv,
        processes,
        "daemon/group-member-b2.json",
        "websocket",
      );
      const scriptA = await patchCorpusScript(
        testEnv,
        "daemon/group-member-a.json",
        "member-a.json",
        [
          [PLACEHOLDER_B1, `ws://${b1.address}`],
          [PLACEHOLDER_B2, `ws://${b2.address}`],
        ],
      );
      const a = await startScriptedDaemon(testEnv, processes, scriptA, "websocket");

      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const collie = await Collie.connect({
        env: testEnv.env,
        engine: { url: `ws://${a.address}`, token: TOKEN },
      });
      try {
        const run = await collie.start({ groupMember: "member-a" });
        await clientCase.check("groupMember pins the Run start on the wire", () => {
          expect(run.id()).toBe(RUN_ID);
        });

        const items: RunProgress[] = [];
        for await (const item of run.progress()) {
          items.push(item);
        }
        const progress = items[0];
        await clientCase.check(
          "run_moved follows advertise_url once and progress() carries lead_unreachable warning",
          () => {
            expect(items).toHaveLength(1);
            expect(progress?.warning?.code).toBe("lead_unreachable");
            expect(progress?.warning?.message).toContain("Lead Daemon");
          },
        );

        let secondMoved: unknown;
        try {
          for await (const item of run.progress()) {
            expect(item).toBeUndefined();
          }
        } catch (error) {
          secondMoved = error;
        }
        await clientCase.check("a second run_moved redirect raises RunMovedError", () => {
          expect(secondMoved).toBeInstanceOf(RunMovedError);
          expect(secondMoved).toBeInstanceOf(UnavailableError);
          expect(secondMoved).toMatchObject({ code: "run_moved", retryable: true });
        });

        let leadError: unknown;
        try {
          await collie.start({ groupMember: "member-a" });
        } catch (error) {
          leadError = error;
        }
        await clientCase.check(
          "a call needing an unreachable lead raises retryable LeadUnreachableError",
          () => {
            expect(leadError).toBeInstanceOf(LeadUnreachableError);
            expect(leadError).toBeInstanceOf(UnavailableError);
            expect(leadError).toMatchObject({ code: "lead_unreachable", retryable: true });
          },
        );
      } finally {
        await collie.close();
      }

      const [exitB1, exitB2, exitA] = await Promise.all([b1.exit, b2.exit, a.exit]);
      await clientCase.check("all three Scripted Group members played through cleanly", () => {
        expect(exitB1).toMatchObject({ code: 0 });
        expect(exitB2).toMatchObject({ code: 0 });
        expect(exitA).toMatchObject({ code: 0 });
      });
    },
  );

  test(
    "stream follows run_moved once and raises on second redirect",
    { tags: ["daemon", "story:11-133", "error:run_moved"] },
    async ({ testEnv, processes }) => {
      const b1 = await startScriptedDaemon(
        testEnv,
        processes,
        "daemon/group-stream-member-b1.json",
        "websocket",
      );
      const b2 = await startScriptedDaemon(
        testEnv,
        processes,
        "daemon/group-stream-member-b2.json",
        "websocket",
      );
      const scriptA = await patchCorpusScript(
        testEnv,
        "daemon/group-stream-member-a.json",
        "stream-a.json",
        [
          [PLACEHOLDER_B1, `ws://${b1.address}`],
          [PLACEHOLDER_B2, `ws://${b2.address}`],
        ],
      );
      const a = await startScriptedDaemon(testEnv, processes, scriptA, "websocket");

      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const collie = await Collie.connect({
        env: testEnv.env,
        engine: { url: `ws://${a.address}`, token: TOKEN },
      });
      try {
        const run = await collie.start();
        const keys: string[] = [];
        for await (const key of run.keyValueStore.keys()) {
          keys.push(key);
        }
        expect(keys).toEqual(["alpha", "beta"]);

        let secondMoved: unknown;
        try {
          for await (const key of run.keyValueStore.keys()) {
            expect(key).toBeUndefined();
          }
        } catch (error) {
          secondMoved = error;
        }
        expect(secondMoved).toBeInstanceOf(RunMovedError);
        expect(secondMoved).toBeInstanceOf(UnavailableError);
        expect(secondMoved).toMatchObject({ code: "run_moved", retryable: true });
      } finally {
        await collie.close();
      }

      const [exitB1, exitB2, exitA] = await Promise.all([b1.exit, b2.exit, a.exit]);
      expect(exitB1).toMatchObject({ code: 0 });
      expect(exitB2).toMatchObject({ code: 0 });
      expect(exitA).toMatchObject({ code: 0 });
    },
  );
});
