// Daemon groups from the client (ADR 0055; issue 1358): the
// `daemon-group-client` client conformance case played against the Scripted
// engine in WebSocket mode.
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { describe, expect } from "vitest";
import {
  Collie,
  LeadUnreachableError,
  RunMovedError,
  UnavailableError,
  type RunProgress,
} from "@goodfetch/collie";
import {
  PRODUCT_VERSION,
  PROTOCOL_VERSION,
  WEBSOCKET_SUBPROTOCOL,
} from "@goodfetch/collie-client/generated";
import {
  test,
  toolPath,
  type Exit,
  type ProcessRecord,
  type TestEnvDescription,
} from "@goodfetch/test-support";

const RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const TOKEN = "test-group-token";
const COVERS = ["story:11-133", "error:run_moved", "error:lead_unreachable"] as const;

function helloExpected(): Record<string, unknown> {
  return {
    protocol_version: PROTOCOL_VERSION,
    surface: "sdk_typescript",
    form: "typescript",
    needs: "collie",
    product_version: PRODUCT_VERSION,
    log_level: "off",
    token: TOKEN,
  };
}

function helloReply(instance: string): Record<string, unknown> {
  return {
    protocol_version: PROTOCOL_VERSION,
    product: "collie",
    product_version: PRODUCT_VERSION,
    engine_instance: instance,
  };
}

function runMovedError(owner: string, advertiseUrl: string): Record<string, unknown> {
  return {
    code: -32006,
    message: `Run \`${RUN_ID}\` moved to Group member \`${owner}\`.`,
    data: {
      code: "run_moved",
      group: "unavailable",
      retryable: true,
      run_id: RUN_ID,
      owner,
      advertise_url: advertiseUrl,
    },
  };
}

function leadUnreachableError(): Record<string, unknown> {
  return {
    code: -32006,
    message: "The Daemon group's Lead Daemon cannot be reached.",
    data: {
      code: "lead_unreachable",
      group: "unavailable",
      retryable: true,
    },
  };
}

async function startWsScripted(
  testEnv: TestEnvDescription,
  processes: ProcessRecord,
  name: string,
  script: Record<string, unknown>,
): Promise<{ url: string; exit: Promise<Exit> }> {
  const path = join(testEnv.folder, name);
  await writeFile(path, JSON.stringify(script));
  const engine = toolPath(testEnv.tools, "scripted_engine");
  const started = processes.spawn(
    engine,
    ["--script", path, "--mode", "websocket", "--subprotocol", WEBSOCKET_SUBPROTOCOL],
    { env: testEnv.env },
  );
  const { stdout } = started.child;
  stdout.setEncoding("utf8");
  const address = await new Promise<string>((resolve, reject) => {
    let line = "";
    const read = (text: string): void => {
      line += text;
      const end = line.indexOf("\n");
      if (end !== -1) {
        stdout.off("data", read);
        stdout.resume();
        const parsed: unknown = JSON.parse(line.slice(0, end));
        if (
          typeof parsed === "object" &&
          parsed !== null &&
          "address" in parsed &&
          typeof parsed.address === "string"
        ) {
          resolve(parsed.address);
        } else {
          reject(new Error(`unexpected scripted daemon line: ${line.slice(0, end)}`));
        }
      }
    };
    stdout.on("data", read);
    void started.exit.then(() => reject(new Error(`scripted daemon ${name} exited early`)));
  });
  return { url: `ws://${address}`, exit: started.exit };
}

describe("Daemon groups from the client (ADR 0055)", () => {
  test(
    "follows run_moved once, pins groupMember, and surfaces lead_unreachable",
    { tags: ["client_case/daemon-group-client", "daemon", ...COVERS] },
    async ({ testEnv, processes, clientCase }) => {
      const b1 = await startWsScripted(testEnv, processes, "member-b1.json", {
        description:
          "Group member B1 serves redirected run.progress with lead_unreachable warning.",
        steps: [
          { expect: { method: "hello", params: helloExpected() } },
          { reply: { result: helloReply("member-b1") } },
          { expect: { method: "run.progress", params: { run_id: RUN_ID } } },
          {
            reply: {
              result: {
                run_id: RUN_ID,
                position: 1,
                at: "2026-11-29T12:00:00Z",
                lifecycle: "running",
                writer: "live",
                epoch: 1,
                pauses: [],
                warning: {
                  code: "lead_unreachable",
                  message: "The Daemon group's Lead Daemon cannot be reached.",
                },
                last: true,
              },
            },
          },
        ],
      });

      const b2 = await startWsScripted(testEnv, processes, "member-b2.json", {
        description: "Group member B2 answers a second run_moved redirect.",
        steps: [
          { expect: { method: "hello", params: helloExpected() } },
          { reply: { result: helloReply("member-b2") } },
          { expect: { method: "run.progress", params: { run_id: RUN_ID } } },
          { reply: { error: runMovedError("member-c", "ws://127.0.0.1:1") } },
        ],
      });

      const a = await startWsScripted(testEnv, processes, "member-a.json", {
        description:
          "Group member A pins group_member, redirects run_moved, and raises lead_unreachable.",
        steps: [
          { expect: { method: "hello", params: helloExpected() } },
          { reply: { result: helloReply("member-a") } },
          { expect: { method: "run.start", params: { group_member: "member-a" } } },
          {
            reply: {
              result: {
                run_id: RUN_ID,
                started_as: "new",
                lifecycle: "running",
                needs: "collie",
              },
            },
          },
          { expect: { method: "run.progress", params: { run_id: RUN_ID } } },
          { reply: { error: runMovedError("member-b", b1.url) } },
          { expect: { method: "run.progress", params: { run_id: RUN_ID } } },
          { reply: { error: runMovedError("member-b", b2.url) } },
          { expect: { method: "run.start", params: { group_member: "member-a" } } },
          { reply: { error: leadUnreachableError() } },
          { expect: { method: "run.abort", params: { run_id: RUN_ID } } },
          {
            reply: {
              result: {
                run_id: RUN_ID,
                lifecycle: "stopped",
                verdict: "verified",
                completeness: "complete",
                started_at: "2026-11-29T12:00:00Z",
                ended_at: "2026-11-29T12:00:01Z",
                usage: {
                  model: {
                    calls: 0,
                    tokens: 0,
                    input_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    price: null,
                  },
                  browser_time: 0,
                  proxy_bytes: 0,
                  requests: 0,
                },
              },
            },
          },
        ],
      });

      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const collie = await Collie.connect({
        env: testEnv.env,
        engine: { url: a.url, token: TOKEN },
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
});
