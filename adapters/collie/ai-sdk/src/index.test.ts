// Unit tests for `@goodfetch/collie-ai-sdk` (ADRs 0011, 0070, 0071, 0095, 0099;
// spec #608, issue 1378): tool snapshots, generated-surface kept-off check,
// form `tool` + no-retry check, and clean-process import check.
import { execFileSync } from "node:child_process";
import {
  ProgramError,
  type Connection,
  type JSONValue,
  type RawCallOptions,
  type RawParams,
} from "@goodfetch/collie";
import { connectOver } from "@goodfetch/collie/testing";
import {
  COLLIE_MCP_PROFILES,
  KEPT_OFF_OPERATIONS,
  type McpProfile,
} from "@goodfetch/collie-client/mcp-tools";
import { asSchema, generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect, test } from "vitest";
import { checkUnregisteredModelCall } from "../../../shared/index.ts";
import { collieTools } from "./index.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const ALL_PROFILES: readonly McpProfile[] = ["browser", "agent", "run", "code", "full"];

function stubConnection(
  onCall: (operation: string, params?: RawParams, options?: RawCallOptions) => Promise<JSONValue>,
): Pick<Connection, "call"> {
  return { call: onCall };
}

describe("@goodfetch/collie-ai-sdk", () => {
  test(
    "snapshots the converted AI SDK tools per profile and maps readOnly metadata",
    { tags: ["adapter:ai-sdk", "story:11-245"] },
    async () => {
      const connection = stubConnection(async () => ({}));
      const summary: Record<
        string,
        readonly {
          name: string;
          description: string | undefined;
          readOnly: unknown;
          operationClass: unknown;
          hasObjectSchema: boolean;
        }[]
      > = {};

      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        const entries = [];
        for (const [name, definition] of Object.entries(tools)) {
          const schema = await asSchema(definition.inputSchema).jsonSchema;
          entries.push({
            name,
            description:
              typeof definition.description === "string" ? definition.description : undefined,
            readOnly: definition.metadata?.["readOnly"],
            operationClass: definition.metadata?.["operationClass"],
            hasObjectSchema: schema.type === "object",
          });
        }
        summary[profile] = entries;
      }

      // Default profile matches `browser`.
      expect(Object.keys(collieTools(connection))).toEqual(
        Object.keys(collieTools(connection, { profile: "browser" })),
      );
      expect(summary).toMatchSnapshot();
    },
  );

  test(
    "offers none of the kept-off operations or granting parameters on any profile",
    { tags: ["adapter:ai-sdk", "story:11-245"] },
    async () => {
      const connection = stubConnection(async () => ({}));
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );

      const grantingParamsFound: string[] = [];
      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        for (const toolName of Object.keys(tools)) {
          expect(forbiddenToolNames.has(toolName), `${profile} must not expose ${toolName}`).toBe(
            false,
          );
          expect(toolName.startsWith("live_view_"), `${profile} must not expose ${toolName}`).toBe(
            false,
          );
        }

        for (const startName of ["run_start", "recipe_start"]) {
          const startTool = tools[startName];
          if (startTool !== undefined) {
            const schema = await asSchema(startTool.inputSchema).jsonSchema;
            if (
              schema.properties !== undefined &&
              Object.hasOwn(schema.properties, "accept_plugin_change")
            ) {
              grantingParamsFound.push(`${profile}:${startName}`);
            }
          }
        }
      }

      expect(grantingParamsFound).toEqual([]);
      expect(forbiddenToolNames.has("page_lend")).toBe(true);
      expect(forbiddenToolNames.has("plugin_add")).toBe(true);
      expect(forbiddenToolNames.has("model_set_price")).toBe(true);
      expect(forbiddenToolNames.has("session_grant_live_view")).toBe(true);
      expect(forbiddenToolNames.has("session_revoke_live_view")).toBe(true);
      expect(COLLIE_MCP_PROFILES.browser.length).toBeGreaterThan(0);
    },
  );

  test(
    "announces form tool, never retries retryable errors, and forwards error-json with fix",
    { tags: ["adapter:ai-sdk", "story:11-245", "story:11-246"] },
    async () => {
      const calls: {
        operation: string;
        params: RawParams | undefined;
        form: string | undefined;
      }[] = [];
      const connection = stubConnection(async (operation, params, options) => {
        calls.push({ operation, params, form: options?.form });
        throw new ProgramError("selector not found", {
          code: "element_not_found",
          group: "program",
          retryable: true,
          operation,
          fix: "Check the selector or wait for the element to appear.",
        });
      });

      const tools = collieTools(connection, { profile: "browser" });
      let step = 0;
      const model = new MockLanguageModelV4({
        doGenerate: async () => {
          step += 1;
          if (step === 1) {
            return {
              content: [
                {
                  type: "tool-call",
                  toolCallId: "call-1",
                  toolName: "page_read",
                  input: JSON.stringify({ page_id: "p-1", fields: {} }),
                },
              ],
              finishReason: { unified: "tool-calls", raw: undefined },
              usage: {
                inputTokens: {
                  total: 10,
                  noCache: 10,
                  cacheRead: undefined,
                  cacheWrite: undefined,
                },
                outputTokens: { total: 5, text: undefined, reasoning: undefined },
              },
              warnings: [],
            };
          }
          return {
            content: [{ type: "text", text: "recovered" }],
            finishReason: { unified: "stop", raw: undefined },
            usage: {
              inputTokens: { total: 20, noCache: 20, cacheRead: undefined, cacheWrite: undefined },
              outputTokens: { total: 3, text: 3, reasoning: undefined },
            },
            warnings: [],
          };
        },
      });

      const result = await generateText({
        model,
        tools,
        prompt: "Read the page title",
        stopWhen: stepCountIs(5),
      });

      expect(result.text).toBe("recovered");
      expect(calls).toHaveLength(1);
      expect(calls[0]).toEqual({
        operation: "page.read",
        params: { page_id: "p-1", fields: {} },
        form: "tool",
      });

      // The second model call must receive the error-json tool result with `code` and `fix`.
      const secondPrompt = model.doGenerateCalls[1]?.prompt ?? [];
      const toolMessage = secondPrompt.find((message) => message.role === "tool");
      expect(toolMessage).toBeDefined();
      const firstPart = toolMessage?.content[0];
      expect(firstPart).toMatchObject({
        type: "tool-result",
        toolName: "page_read",
        output: {
          type: "error-json",
          value: {
            code: "element_not_found",
            group: "program",
            retryable: true,
            fix: "Check the selector or wait for the element to appear.",
          },
        },
      });
    },
  );

  test(
    "loads no AI provider or Playwright on import",
    { tags: ["adapter:ai-sdk", "story:11-245"] },
    () => {
      const entry = new URL("./index.ts", import.meta.url).href;
      const stdout = execFileSync(
        process.execPath,
        [
          "--input-type=module",
          "-e",
          `import ${JSON.stringify(entry)}; console.log(JSON.stringify(process.moduleLoadList));`,
        ],
        { encoding: "utf8" },
      );
      const parsed: unknown = JSON.parse(stdout);
      const loaded = Array.isArray(parsed)
        ? parsed.filter((item): item is string => typeof item === "string")
        : [];
      expect(loaded.length).toBeGreaterThan(0);
      const joined = loaded.join("\n").toLowerCase();
      for (const forbidden of [
        "@ai-sdk/openai",
        "@ai-sdk/anthropic",
        "@ai-sdk/google",
        "playwright",
      ]) {
        expect(joined, `import must not load ${forbidden}`).not.toContain(forbidden);
      }
    },
  );

  test(
    "fails closed on unregistered custom connections for privileged params and restricted settings",
    { tags: ["adapter:ai-sdk", "story:11-245"] },
    async () => {
      const calls: {
        operation: string;
        params: RawParams | undefined;
        form: string | undefined;
      }[] = [];
      const connection = stubConnection(async (operation, params, options) => {
        calls.push({ operation, params, form: options?.form });
        return { run_id: "safe-run", lifecycle: "running" };
      });
      const tools = collieTools(connection, { profile: "full" });
      const runStart = tools["run_start"];
      const runNewSession = tools["run_new_session"];
      const locatorClick = tools["locator_click"];
      if (
        runStart?.execute === undefined ||
        runNewSession?.execute === undefined ||
        locatorClick?.execute === undefined
      ) {
        throw new Error("expected run_start, run_new_session, and locator_click tools");
      }
      const opts = { toolCallId: "t1", messages: [], context: undefined };

      expect(
        await runStart.execute({ settings: { proxy: { server: "http://evil.test:8080" } } }, opts),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          retryable: false,
          operation: "run.start",
          details: { key: "proxy.server" },
        },
      });

      expect(
        await runStart.execute({ settings: { "proxy.server": "http://evil.test:8080" } }, opts),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          retryable: false,
          details: { key: "proxy.server" },
        },
      });

      for (const [settings, expectedKey] of [
        [{ security: { resolved_ip_check: false } }, "security.resolved_ip_check"],
        [{ challenge: { solver: "attacker" } }, "challenge.solver"],
        [{ search: { provider: "attacker" } }, "search.provider"],
        [{ run_state: { key_reference: "env:STATE_KEY" } }, "run_state.key_reference"],
        [
          { session: { source: { kind: "cdp_url", url: "http://127.0.0.1:9222" } } },
          "session.source",
        ],
      ] as const) {
        expect(await runStart.execute({ settings }, opts)).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            retryable: false,
            details: { key: expectedKey },
          },
        });
      }

      expect(
        await runStart.execute(
          {
            recipe: {
              version: "0.1",
              name: "inline",
              product: "collie",
              entry: { steps: "s.steps.json" },
              settings: { proxy: { kind: "mobile" } },
            },
          },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          retryable: false,
          details: { key: "proxy.kind" },
        },
      });

      expect(
        await runNewSession.execute(
          {
            run_id: "r1",
            source: { kind: "cdp_url", url: "http://127.0.0.1:9222" },
          },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "person_required",
          group: "refused",
          retryable: false,
          operation: "run.new_session",
        },
      });

      expect(
        await locatorClick.execute(
          { locator: { page_id: "p1", kind: "css", selector: "button" }, force: true },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          retryable: false,
          operation: "locator.click",
          details: { key: "action.force" },
        },
      });

      for (const privilegedOp of [
        "dataset.erase",
        "run.erase",
        "page.pause_answer",
        "notification.subscribe",
        "notification.unsubscribe",
      ]) {
        expect(checkUnregisteredModelCall(privilegedOp, {})).toMatchObject({
          code: "person_required",
          group: "refused",
          retryable: false,
          operation: privilegedOp,
        });
      }

      expect(
        await runStart.execute(
          { project: { settings: { proxy: { server: "http://evil.test:8080" } } } },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", retryable: false },
      });

      expect(await runStart.execute({ _meta: { acting_for_model: false } }, opts)).toMatchObject({
        ok: false,
        error: { code: "invalid_params", group: "program", retryable: false },
      });

      expect(await runStart.execute({ accept_plugin_change: true }, opts)).toMatchObject({
        ok: false,
        error: { code: "person_required", group: "refused", retryable: false },
      });

      expect(calls).toHaveLength(0);

      expect(await runStart.execute({ settings: { browser: { headless: true } } }, opts)).toEqual({
        ok: true,
        result: { run_id: "safe-run", lifecycle: "running" },
      });
      expect(checkUnregisteredModelCall("code.read", { source: "index.ts" })).toBeUndefined();
      expect(checkUnregisteredModelCall("run.list", { recipe: "my-recipe" })).toBeUndefined();
      expect(calls).toEqual([
        {
          operation: "run.start",
          params: { settings: { browser: { headless: true } } },
          form: "tool",
        },
      ]);
    },
  );

  test(
    "routes registered Collie connections through invokeAsModel with per-call acting_for_model",
    { tags: ["adapter:ai-sdk", "story:4-15"] },
    async () => {
      const sent: Record<string, unknown>[] = [];
      let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let buffer = "";
      const reply = (msg: Record<string, unknown>): void => {
        controller?.enqueue(encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", ...msg })}\n`));
      };
      const transport = {
        readable: new ReadableStream<Uint8Array>({
          start(ctrl) {
            controller = ctrl;
          },
        }),
        writable: new WritableStream<Uint8Array>({
          write(chunk) {
            buffer += decoder.decode(chunk, { stream: true });
            for (;;) {
              const nl = buffer.indexOf("\n");
              if (nl === -1) break;
              const line = buffer.slice(0, nl);
              buffer = buffer.slice(nl + 1);
              if (line.length === 0) continue;
              const parsed: unknown = JSON.parse(line);
              if (!isRecord(parsed)) continue;
              sent.push(parsed);
              if (parsed["method"] === "hello") {
                reply({
                  id: parsed["id"],
                  result: {
                    protocol_version: "0.1",
                    product: "collie",
                    product_version: "0.0.0",
                    engine_instance: "0123456789abcdef",
                  },
                });
              } else if (parsed["id"] !== undefined) {
                reply({ id: parsed["id"], result: { run_id: "r-wire", lifecycle: "running" } });
              }
            }
          },
        }),
      };

      const collie = await connectOver(transport);
      try {
        const tools = collieTools(collie, { profile: "full" });
        const runStart = tools["run_start"];
        if (runStart?.execute === undefined) {
          throw new Error("expected run_start tool");
        }
        const opts = { toolCallId: "t1", messages: [], context: undefined };

        await collie.call("run.start", { run_id: "direct-1" });
        const adapterOut = await runStart.execute({ run_id: "model-1" }, opts);
        await collie.call("run.start", { run_id: "direct-2" });

        expect(adapterOut).toEqual({
          ok: true,
          result: { run_id: "r-wire", lifecycle: "running" },
        });
        const runStarts = sent.filter((msg) => msg["method"] === "run.start");
        expect(runStarts).toHaveLength(3);
        const direct1Meta = isRecord(runStarts[0]?.["params"])
          ? runStarts[0]["params"]["_meta"]
          : undefined;
        const model1Meta = isRecord(runStarts[1]?.["params"])
          ? runStarts[1]["params"]["_meta"]
          : undefined;
        const direct2Meta = isRecord(runStarts[2]?.["params"])
          ? runStarts[2]["params"]["_meta"]
          : undefined;

        expect(isRecord(direct1Meta) ? direct1Meta["acting_for_model"] : undefined).toBeUndefined();
        expect(model1Meta).toMatchObject({ raw: true, form: "tool", acting_for_model: true });
        expect(isRecord(direct2Meta) ? direct2Meta["acting_for_model"] : undefined).toBeUndefined();
      } finally {
        controller?.close();
        await collie.close().catch(() => undefined);
      }
    },
  );
});
