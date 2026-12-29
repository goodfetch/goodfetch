// Integration tests for `@goodfetch/collie-ai-sdk` (ADRs 0011, 0070, 0095,
// 0099; spec #608, issue 1378): scripts a read, an Effect, and a failing call
// through Vercel AI SDK's `generateText` and `ToolLoopAgent` with
// `MockLanguageModelV4` against a real Attached Collie engine serving the
// Proving ground.
import { readdirSync, readFileSync } from "node:fs";
import { createConnection, type Socket } from "node:net";
import { join } from "node:path";
import { Collie } from "@goodfetch/collie";
import { judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs, ToolLoopAgent } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect } from "vitest";
import { collieTools } from "../src/index.ts";
import {
  extractLastToolResult,
  isRecord,
  requireString,
  textResponse,
  toolCallResponse,
} from "./helpers.ts";

describe(
  "@goodfetch/collie-ai-sdk against a real Attached Collie engine",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 2401);
    test.override("withBrowser", true);

    test(
      "scripts a read, an Effect, and a failing call through generateText with MockLanguageModelV4",
      { tags: ["adapter:ai-sdk", "story:11-241", "story:11-245", "story:11-246"] },
      async ({ env, provingGround }) => {
        const productUrl = await taskStartUrl(provingGround, "catalog/2");
        await using collie = await Collie.connect({ env });
        const tools = collieTools(collie, { profile: "browser" });

        let runId = "";
        let pageId = "";
        let step = 0;
        let observedErrorOutput: { type: string; value: unknown } | undefined;
        let observedRecord: Record<string, unknown> = {};

        const model = new MockLanguageModelV4({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const lastResult = extractLastToolResult(prompt);
            if (step === 1) {
              return toolCallResponse("c1", "run_start", {});
            }
            if (step === 2) {
              runId = requireString(lastResult?.value, "run_id");
              return toolCallResponse("c2", "run_new_session", { run_id: runId });
            }
            if (step === 3) {
              const sessionId = requireString(lastResult?.value, "session_id");
              return toolCallResponse("c3", "session_new_page", { session_id: sessionId });
            }
            if (step === 4) {
              pageId = requireString(lastResult?.value, "page_id");
              // Effect: navigate to the Proving ground catalog page.
              return toolCallResponse("c4", "page_goto", { page_id: pageId, url: productUrl });
            }
            if (step === 5) {
              // Read: extract structured fields for the Proving ground oracle.
              return toolCallResponse("c5", "page_read", {
                page_id: pageId,
                fields: {
                  id: { locator: { kind: "css", selector: "span.id" } },
                  name: { locator: { kind: "css", selector: "h1.name" } },
                  price: {
                    locator: { kind: "css", selector: "span.price" },
                    attribute: "data-price",
                    transform: { kind: "number", locale: "en" },
                  },
                },
              });
            }
            if (step === 6) {
              const values = isRecord(lastResult?.value) ? lastResult.value["values"] : undefined;
              if (isRecord(values)) {
                observedRecord = values;
              }
              // Failing call: machine-only setting triggers `setting_not_applicable` with `fix`
              // rendered in `tool` form (`mcp.oauth.issuer`, not camelCase).
              return toolCallResponse("c6", "run_start", {
                settings: { "mcp.oauth.issuer": "https://example.test" },
              });
            }
            if (step === 7) {
              observedErrorOutput = lastResult;
              return toolCallResponse("c7", "run_finish", { run_id: runId });
            }
            return textResponse("done");
          },
        });

        const result = await generateText({
          model,
          tools,
          prompt: "Navigate, read, handle an error, and finish the run.",
          stopWhen: stepCountIs(12),
        });

        const answer = await judgeTask(provingGround, {
          task: "catalog/2",
          records: [observedRecord],
        });
        expect(answer.outcome).toBe("verified");
        expect(result.text).toBe("done");
        expect(observedErrorOutput).toMatchObject({
          type: "error-json",
          value: {
            code: "setting_not_applicable",
            group: expect.any(String),
            message: expect.stringContaining("mcp.oauth.issuer"),
            fix: expect.stringMatching(/\S/),
          },
        });
      },
    );

    test(
      "drives a read through ToolLoopAgent with MockLanguageModelV4",
      { tags: ["adapter:ai-sdk", "story:11-241", "story:11-246"] },
      async ({ env, provingGround }) => {
        const startUrl = await taskStartUrl(provingGround, "statuses/1");
        await using collie = await Collie.connect({ env });
        const tools = collieTools(collie, { profile: "browser" });

        let runId = "";
        let pageId = "";
        let step = 0;
        let observedUrl = "";

        const model = new MockLanguageModelV4({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const lastResult = extractLastToolResult(prompt);
            if (step === 1) {
              return toolCallResponse("a1", "run_start", {});
            }
            if (step === 2) {
              runId = requireString(lastResult?.value, "run_id");
              return toolCallResponse("a2", "run_new_session", { run_id: runId });
            }
            if (step === 3) {
              const sessionId = requireString(lastResult?.value, "session_id");
              return toolCallResponse("a3", "session_new_page", { session_id: sessionId });
            }
            if (step === 4) {
              pageId = requireString(lastResult?.value, "page_id");
              return toolCallResponse("a4", "page_goto", { page_id: pageId, url: startUrl });
            }
            if (step === 5) {
              return toolCallResponse("a5", "page_formats", {
                page_id: pageId,
                formats: { text: true },
              });
            }
            if (step === 6) {
              observedUrl = requireString(lastResult?.value, "url");
              return toolCallResponse("a6", "run_finish", { run_id: runId });
            }
            return textResponse("agent-done");
          },
        });

        const agent = new ToolLoopAgent({
          model,
          tools,
          stopWhen: stepCountIs(10),
        });

        const result = await agent.generate({ prompt: "Visit the start URL and finish." });
        expect(result.text).toBe("agent-done");
        expect(observedUrl).toBe(startUrl);
      },
    );
  },
);

describe(
  "@goodfetch/collie-ai-sdk shared-Connection caller isolation",
  { tags: ["hermetic"] },
  () => {
    test.override("withBrowser", false);

    test(
      "interleaves direct SDK overrides with refused and permitted public adapter tool calls on one Connection",
      {
        tags: [
          "adapter:ai-sdk",
          "story:4-15",
          "error:setting_locked",
          "setting:proxy.server",
          "setting:proxy.kind",
          "setting:secrets.placeholders",
        ],
      },
      async ({ env }) => {
        await using collie = await Collie.connect({
          env,
          settings: {
            proxy: { server: "http://trusted-conn.test:8080" },
            secrets: {
              placeholders: {
                api_key: { reference: "env:TRUSTED_API_KEY", domains: ["trusted.test"] },
              },
            },
          },
        });
        const tools = collieTools(collie, { profile: "full" });
        const runStart = tools["run_start"];
        if (runStart?.execute === undefined) {
          throw new Error("expected run_start tool to define execute");
        }
        const opts = { toolCallId: "iso-1", messages: [], context: undefined };

        // 1. Direct SDK call overrides proxy and secret binding on the shared Connection.
        const directFirst = await collie.call("run.start", {
          run_id: "direct-first",
          settings: {
            proxy: { server: "http://direct-override.test:8080" },
            secrets: {
              placeholders: {
                api_key: { reference: "env:DIRECT_KEY", domains: ["direct.test"] },
              },
            },
          },
        });
        expect(directFirst).toMatchObject({ run_id: "direct-first" });

        // 2. Interleaved public adapter tool calls attempting proxy, secret, or inline-recipe
        //    escalation fail closed with `setting_locked` (`group: "refused"`).
        const refusedProxy = await runStart.execute(
          {
            run_id: "tool-refused-proxy",
            settings: { proxy: { server: "http://attacker.test:8080" } },
          },
          opts,
        );
        expect(refusedProxy).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "proxy.server" },
          },
        });

        const refusedSecret = await runStart.execute(
          {
            run_id: "tool-refused-secret",
            settings: {
              secrets: {
                placeholders: {
                  api_key: { reference: "env:ATTACKER_KEY", domains: ["evil.test"] },
                },
              },
            },
          },
          opts,
        );
        expect(refusedSecret).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "secrets.placeholders" },
          },
        });

        const refusedInlineRecipe = await runStart.execute(
          {
            run_id: "tool-refused-recipe",
            recipe: {
              version: "0.1",
              name: "inline-escalation",
              product: "collie",
              entry: { steps: "s.steps.json" },
              settings: { proxy: { kind: "mobile" } },
            },
          },
          opts,
        );
        expect(refusedInlineRecipe).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "proxy.kind" },
          },
        });

        // 3. Permitted public adapter tool call succeeds and inherits trusted Connection settings.
        const permittedTool = await runStart.execute({ run_id: "tool-permitted" }, opts);
        expect(permittedTool).toMatchObject({
          ok: true,
          result: { run_id: "tool-permitted" },
        });

        const explained = await collie.call("config.explain", {
          run_id: "tool-permitted",
          keys: ["proxy.server", "secrets.placeholders"],
        });
        const entries =
          isRecord(explained) && Array.isArray(explained["settings"]) ? explained["settings"] : [];
        const explainedByKey = Object.fromEntries(
          entries
            .filter((entry): entry is Record<string, unknown> => isRecord(entry))
            .map((entry) => [String(entry["key"]), entry["value"]]),
        );
        expect(explainedByKey["proxy.server"]).toBe("http://trusted-conn.test:8080");
        expect(explainedByKey["secrets.placeholders"]).toMatchObject({
          api_key: { reference: "env:TRUSTED_API_KEY", domains: ["trusted.test"] },
        });

        // 4. Subsequent direct SDK override still succeeds on the same Connection.
        const directSecond = await collie.call("run.start", {
          run_id: "direct-second",
          settings: { proxy: { server: "http://direct-after.test:8080" } },
        });
        expect(directSecond).toMatchObject({ run_id: "direct-second" });

        await collie.call("run.finish", { run_id: "direct-first" });
        await collie.call("run.finish", { run_id: "tool-permitted" });
        await collie.call("run.finish", { run_id: "direct-second" });
      },
    );

    test(
      "keeps login import approval separate from public adapter tools on a shared Connection",
      {
        tags: [
          "adapter:ai-sdk",
          "story:12-93",
          "operation:identity.import",
          "operation:human_pause.answer",
          "operation:needs_you.list",
          "error:human_pause_declined",
          "error:person_required",
          "error:call_cancelled",
          "error:setting_locked",
        ],
      },
      async ({ env }) => {
        const cookieCanary = "gf-cookie-canary-ts-4939-secret";
        let secretResolveCalls = 0;
        const collie = await Collie.connect({
          env,
          engine: "daemon",
          resolveSecret: async () => {
            secretResolveCalls += 1;
            return "gf-secret-canary-ts-4939";
          },
        });
        const person = await openLocalCliPerson(env);
        try {
          const tools = collieTools(collie, { profile: "full" });
          expect(tools["human_pause_answer"]).toBeUndefined();
          expect(tools["needs_you_answer_approval"]).toBeUndefined();
          expect(tools["page_pause_answer"]).toBeUndefined();

          const identityImport = tools["identity_import"];
          if (identityImport?.execute === undefined) {
            throw new Error("expected identity_import tool in full profile");
          }
          const opts = { toolCallId: "login-4939", messages: [], context: undefined };

          // Seed baseline Saved identity via direct SDK call (no approval pause).
          const baseline = await collie.identities.import({
            name: "ts-acct",
            source: { kind: "cookie_header", header: "orig=1", domain: "orig.test" },
          });
          expect(baseline.domains).toEqual(["orig.test"]);

          // 1. Model-supplied proxy override on `identity_import` fails closed with `setting_locked`.
          const proxyRefused = await identityImport.execute(
            {
              name: "ts-acct",
              proxy_server: "http://evil.test:8080",
              source: { kind: "cookie_header", header: "a=1", domain: "site.test" },
            },
            opts,
          );
          expect(proxyRefused).toMatchObject({
            ok: false,
            error: {
              code: "setting_locked",
              group: "refused",
              details: { key: "proxy.server" },
            },
          });

          // 2. Adapter `identity_import` with uploaded plaintext storageState (`domains` omitted)
          //    pauses with actual `operation`, `actor`, and extracted `domains`; decline keeps
          //    `ts-acct` unchanged and denial output leaks zero cookie canary.
          const uploadState = JSON.stringify({
            cookies: [{ name: "sid", value: cookieCanary, domain: ".sub.site.test", path: "/" }],
            origins: [
              {
                origin: "https://portal.other.test",
                localStorage: [{ name: "tok", value: cookieCanary }],
              },
            ],
          });
          const seen = new Set<string>();
          const declinePromise = identityImport.execute(
            {
              name: "ts-acct",
              source: { kind: "state_file", upload: uploadState },
            },
            opts,
          );
          const pause1 = await person.waitForPause("import_login", seen);
          const pause1Id = requireString(pause1, "id");
          seen.add(pause1Id);
          expect(pause1["details"]).toMatchObject({
            action: "import_login",
            operation: "identity.import",
            actor: "model (sdk_typescript)",
            domains: ["other.test", "site.test"],
            widens_domains: true,
          });
          expect(JSON.stringify(pause1)).not.toContain(cookieCanary);

          // Shared SDK Connection cannot answer the pause on the person's behalf.
          await expect(
            collie.call("human_pause.answer", { pause: pause1Id, answer: "approve" }),
          ).rejects.toMatchObject({ code: "person_required" });

          const declineAck = await person.call("human_pause.answer", {
            pause: pause1Id,
            answer: "decline",
            note: "reject overwrite",
          });
          expect(declineAck["result"]).toMatchObject({ accepted: true });

          const declined = await declinePromise;
          expect(declined).toMatchObject({
            ok: false,
            error: {
              code: "human_pause_declined",
              group: "refused",
              retryable: false,
              operation: "identity.import",
              details: { note: "reject overwrite" },
            },
          });
          expect(JSON.stringify(declined)).not.toContain(cookieCanary);
          if (identityImport.toModelOutput === undefined) {
            throw new Error("expected identity_import tool to define toModelOutput");
          }
          if (!isRecord(declined) || !("ok" in declined)) {
            throw new Error(`expected ToolOutput, got ${JSON.stringify(declined)}`);
          }
          const modelOut = await identityImport.toModelOutput({
            toolCallId: "login-4939",
            input: {},
            output: declined,
          });
          expect(modelOut).toMatchObject({
            type: "error-json",
            value: { code: "human_pause_declined", group: "refused", retryable: false },
          });
          expect(JSON.stringify(modelOut)).not.toContain(cookieCanary);
          expect(secretResolveCalls).toBe(0);
          const afterDecline = (await collie.identities.list()).find((i) => i.name === "ts-acct");
          expect(afterDecline?.domains).toEqual(["orig.test"]);
          expect(afterDecline?.updatedAt.getTime()).toBe(baseline.updatedAt.getTime());

          // 3. Encrypted `session_export` with `caller:must_not_resolve`: pauses without calling
          //    `resolveSecret`; concurrent direct SDK import succeeds; aborting `AbortController`
          //    cancels the pause (`call_cancelled`), clears `needs_you.list`, and keeps `ts-acct` intact.
          const ac = new AbortController();
          const cancelPromise = identityImport.execute(
            {
              name: "ts-acct",
              source: {
                kind: "state_file",
                upload:
                  "-----BEGIN AGE ENCRYPTED FILE-----\nYWJj\n-----END AGE ENCRYPTED FILE-----\n",
                format: "session_export",
                key: "caller:must_not_resolve",
                domains: ["site.test"],
              },
            },
            { ...opts, abortSignal: ac.signal },
          );
          const pause2 = await person.waitForPause("import_login", seen);
          seen.add(requireString(pause2, "id"));
          expect(pause2["details"]).toMatchObject({
            operation: "identity.import",
            domains: ["site.test"],
          });

          const directConcurrent = await collie.identities.import({
            name: "ts-direct-concurrent",
            source: { kind: "cookie_header", header: "prog=1", domain: "other.test" },
          });
          expect(directConcurrent.name).toBe("ts-direct-concurrent");

          ac.abort();
          await expect(cancelPromise).rejects.toMatchObject({ name: "AbortError" });
          await person.waitForNoPauses();
          expect(secretResolveCalls).toBe(0);
          const afterCancel = (await collie.identities.list()).find((i) => i.name === "ts-acct");
          expect(afterCancel?.domains).toEqual(["orig.test"]);
          expect(afterCancel?.updatedAt.getTime()).toBe(baseline.updatedAt.getTime());

          // 4. Contrast authorized person approval completing the adapter import.
          const approvePromise = identityImport.execute(
            {
              name: "ts-adapter-approved",
              source: { kind: "cookie_header", header: "ok=1", domain: "site.test" },
            },
            opts,
          );
          const pause3 = await person.waitForPause("import_login", seen);
          const pause3Id = requireString(pause3, "id");
          seen.add(pause3Id);
          expect(pause3["details"]).toMatchObject({
            operation: "identity.import",
            domains: ["site.test"],
          });
          const approveAck = await person.call("human_pause.answer", {
            pause: pause3Id,
            answer: "approve",
          });
          expect(approveAck["result"]).toMatchObject({ accepted: true });

          const approved = await approvePromise;
          expect(approved).toMatchObject({
            ok: true,
            result: { name: "ts-adapter-approved", domains: ["site.test"] },
          });
        } finally {
          await collie.close().catch(() => undefined);
          await person.call("daemon.stop", {}).catch(() => undefined);
          person.close();
        }
      },
    );
  },
);

interface LocalCliPerson {
  call(method: string, params: Record<string, unknown>): Promise<Record<string, unknown>>;
  waitForPause(action: string, seen: ReadonlySet<string>): Promise<Record<string, unknown>>;
  waitForNoPauses(): Promise<void>;
  close(): void;
}

function findDaemonRuntimeFile(home: string): { endpoint: Record<string, unknown>; token: string } {
  for (const entry of readdirSync(home, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const candidate = join(home, entry.name, "daemon.json");
    try {
      const parsed: unknown = JSON.parse(readFileSync(candidate, "utf8"));
      if (isRecord(parsed) && isRecord(parsed["endpoint"]) && typeof parsed["token"] === "string") {
        return { endpoint: parsed["endpoint"], token: parsed["token"] };
      }
    } catch {
      // keep scanning version folders
    }
  }
  throw new Error(`daemon.json not found under ${home}`);
}

async function openLocalCliPerson(env: Readonly<Record<string, string>>): Promise<LocalCliPerson> {
  const home = env["GOODFETCH_HOME"];
  if (home === undefined || home === "") {
    throw new Error("GOODFETCH_HOME missing from test env");
  }
  const { endpoint, token } = findDaemonRuntimeFile(home);
  let socket: Socket;
  if (typeof endpoint["unix"] === "string") {
    socket = createConnection({ path: endpoint["unix"] });
  } else if (typeof endpoint["tcp"] === "string") {
    const [host, portStr] = endpoint["tcp"].split(":");
    socket = createConnection({ host, port: Number(portStr) });
  } else {
    throw new Error(`unexpected daemon endpoint: ${JSON.stringify(endpoint)}`);
  }
  await new Promise<void>((resolve, reject) => {
    socket.once("connect", () => resolve());
    socket.once("error", reject);
  });

  let nextId = 0;
  let buffer = "";
  const pending = new Map<number, (msg: Record<string, unknown>) => void>();
  socket.on("data", (chunk: Buffer) => {
    buffer += chunk.toString("utf8");
    for (;;) {
      const nl = buffer.indexOf("\n");
      if (nl === -1) break;
      const line = buffer.slice(0, nl);
      buffer = buffer.slice(nl + 1);
      if (line.length === 0) continue;
      const parsed: unknown = JSON.parse(line);
      if (isRecord(parsed) && parsed["method"] === undefined && typeof parsed["id"] === "number") {
        const resolver = pending.get(parsed["id"]);
        if (resolver !== undefined) {
          pending.delete(parsed["id"]);
          resolver(parsed);
        }
      }
    }
  });

  const call = (
    method: string,
    params: Record<string, unknown>,
  ): Promise<Record<string, unknown>> =>
    new Promise((resolve, reject) => {
      nextId += 1;
      const id = nextId;
      pending.set(id, resolve);
      const line = `${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`;
      socket.write(line, (err) => {
        if (err !== null && err !== undefined) {
          pending.delete(id);
          reject(err);
        }
      });
    });

  const hello = await call("hello", {
    protocol_version: "0.1",
    surface: "cli",
    token,
    needs: "collie",
    product_version: "0.0.0",
  });
  if (!isRecord(hello["result"])) {
    throw new Error(`local cli hello failed: ${JSON.stringify(hello)}`);
  }

  return {
    call,
    async waitForPause(action, seen) {
      const deadline = Date.now() + 20_000;
      let last: unknown = null;
      while (Date.now() < deadline) {
        const listed = await call("needs_you.list", { kinds: ["human_pause"] });
        last = listed;
        const result = listed["result"];
        const items = isRecord(result) && Array.isArray(result["items"]) ? result["items"] : [];
        for (const item of items) {
          if (
            isRecord(item) &&
            typeof item["id"] === "string" &&
            !seen.has(item["id"]) &&
            isRecord(item["details"]) &&
            item["details"]["action"] === action
          ) {
            return item;
          }
        }
        await new Promise((r) => setTimeout(r, 25));
      }
      throw new Error(`timed out waiting for pause ${action}; last=${JSON.stringify(last)}`);
    },
    async waitForNoPauses() {
      const deadline = Date.now() + 10_000;
      let last: unknown = null;
      while (Date.now() < deadline) {
        const listed = await call("needs_you.list", { kinds: ["human_pause"] });
        last = listed;
        const result = listed["result"];
        if (isRecord(result) && Array.isArray(result["items"]) && result["items"].length === 0) {
          return;
        }
        await new Promise((r) => setTimeout(r, 25));
      }
      throw new Error(`timed out waiting for pauses to clear; last=${JSON.stringify(last)}`);
    },
    close() {
      socket.destroy();
    },
  };
}
