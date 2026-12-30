// Unit tests for `@goodfetch/collie-mastra` (ADRs 0011, 0070, 0071, 0095,
// 0099; spec #608, issue 1381): converted tool snapshots, kept-off surface
// check, form `tool` + no-retry check, and clean-process import check.
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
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
import { standardSchemaToJSONSchema } from "@mastra/core/schema";
import { describe, expect, test } from "vitest";
import { collieTools } from "./index.ts";

const ALL_PROFILES: readonly McpProfile[] = ["browser", "agent", "run", "code", "full"];

function stubConnection(
  onCall: (operation: string, params?: RawParams, options?: RawCallOptions) => Promise<JSONValue>,
): Pick<Connection, "call"> {
  return { call: onCall };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

describe("@goodfetch/collie-mastra", () => {
  test(
    "snapshots the converted Mastra tools per profile and maps MCP annotations",
    { tags: ["adapter:mastra", "story:11-243"] },
    () => {
      const connection = stubConnection(async () => ({}));
      const summary: Record<
        string,
        readonly {
          id: string;
          description: string;
          readOnlyHint: boolean | undefined;
          destructiveHint: boolean | undefined;
          idempotentHint: boolean | undefined;
          openWorldHint: boolean | undefined;
          hasObjectSchema: boolean;
        }[]
      > = {};

      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        summary[profile] = Object.entries(tools).map(([name, definition]) => {
          const schema: unknown =
            definition.inputSchema === undefined
              ? undefined
              : standardSchemaToJSONSchema(definition.inputSchema);
          return {
            id: name,
            description: definition.description,
            readOnlyHint: definition.mcp?.annotations?.readOnlyHint,
            destructiveHint: definition.mcp?.annotations?.destructiveHint,
            idempotentHint: definition.mcp?.annotations?.idempotentHint,
            openWorldHint: definition.mcp?.annotations?.openWorldHint,
            hasObjectSchema: isRecord(schema) && schema["type"] === "object",
          };
        });
      }

      expect(Object.keys(collieTools(connection))).toEqual(
        Object.keys(collieTools(connection, { profile: "browser" })),
      );
      expect(summary).toMatchSnapshot();
    },
  );

  test(
    "offers none of the kept-off operations or granting parameters on any profile",
    { tags: ["adapter:mastra", "story:11-243"] },
    () => {
      const connection = stubConnection(async () => ({}));
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );

      const grantingParamsFound: string[] = [];
      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        for (const [toolName, definition] of Object.entries(tools)) {
          expect(forbiddenToolNames.has(toolName), `${profile} must not expose ${toolName}`).toBe(
            false,
          );
          expect(toolName.startsWith("live_view_"), `${profile} must not expose ${toolName}`).toBe(
            false,
          );
          if (
            (toolName === "run_start" || toolName === "recipe_start") &&
            definition.inputSchema !== undefined
          ) {
            const schema: unknown = standardSchemaToJSONSchema(definition.inputSchema);
            if (
              isRecord(schema) &&
              isRecord(schema["properties"]) &&
              Object.hasOwn(schema["properties"], "accept_plugin_change")
            ) {
              grantingParamsFound.push(`${profile}:${toolName}`);
            }
          }
        }
      }

      expect(grantingParamsFound).toEqual([]);
      expect(forbiddenToolNames.has("page_lend")).toBe(true);
      expect(forbiddenToolNames.has("session_take_control")).toBe(true);
      expect(forbiddenToolNames.has("session_hand_back")).toBe(true);
      expect(COLLIE_MCP_PROFILES.browser.length).toBeGreaterThan(0);
    },
  );

  test(
    "announces form tool, never retries retryable errors, and returns structured error with fix",
    { tags: ["adapter:mastra", "story:11-243"] },
    async () => {
      const calls: {
        operation: string;
        params: RawParams | undefined;
        form: string | undefined;
      }[] = [];

      const connection = stubConnection(async (operation, params, options) => {
        calls.push({ operation, params, form: options?.form });
        if (operation === "page.goto") {
          throw new ProgramError("invalid setting", {
            code: "setting_not_applicable",
            group: "program",
            retryable: true,
            operation,
            fix: "Remove `mcp.oauth.issuer` from the run settings.",
          });
        }
        return { run_id: "r1" };
      });

      const tools = collieTools(connection, { profile: "browser" });
      const runStart = tools["run_start"];
      const pageGoto = tools["page_goto"];
      expect(runStart?.execute).toBeDefined();
      expect(pageGoto?.execute).toBeDefined();

      const okOut = await runStart?.execute?.({}, {});
      expect(okOut).toEqual({ ok: true, result: { run_id: "r1" } });

      const errOut = await pageGoto?.execute?.({ page_id: "p1", url: "https://example.test" }, {});
      expect(errOut).toMatchObject({
        ok: false,
        error: {
          code: "setting_not_applicable",
          group: "program",
          retryable: true,
          fix: "Remove `mcp.oauth.issuer` from the run settings.",
        },
      });
      expect(calls).toEqual([
        { operation: "run.start", params: {}, form: "tool" },
        {
          operation: "page.goto",
          params: { page_id: "p1", url: "https://example.test" },
          form: "tool",
        },
      ]);
    },
  );

  test(
    "loads no AI provider or Playwright on import in a clean Node process",
    { tags: ["adapter:mastra", "story:11-243"] },
    () => {
      const entryUrl = new URL("./index.ts", import.meta.url).href;
      const script = [
        `const mod = await import(${JSON.stringify(entryUrl)});`,
        "const loaded = [...process.moduleLoadList];",
        "console.log(JSON.stringify({ exports: Object.keys(mod).sort(), loaded }));",
      ].join("\n");
      const stdout = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
        cwd: fileURLToPath(new URL("..", import.meta.url)),
        encoding: "utf8",
      });
      const parsed: unknown = JSON.parse(stdout);
      expect(isRecord(parsed)).toBe(true);
      const loaded = isRecord(parsed) && Array.isArray(parsed["loaded"]) ? parsed["loaded"] : [];
      const forbidden = loaded.filter(
        (entry) =>
          typeof entry === "string" &&
          /playwright|@ai-sdk\/openai|@ai-sdk\/anthropic|@ai-sdk\/google|openai|anthropic/i.test(
            entry,
          ),
      );
      expect(forbidden).toEqual([]);
    },
  );

  test(
    "fails closed on unregistered custom connections and routes registered Collie through invokeAsModel",
    { tags: ["adapter:mastra", "story:4-15"] },
    async () => {
      const calls: { operation: string; params: RawParams | undefined }[] = [];
      const custom = stubConnection(async (operation, params) => {
        calls.push({ operation, params });
        return { run_id: "safe-run", lifecycle: "running" };
      });
      const customTools = collieTools(custom, { profile: "full" });
      const customRunStart = customTools["run_start"];
      const customNewSession = customTools["run_new_session"];
      const customClick = customTools["locator_click"];
      if (
        customRunStart?.execute === undefined ||
        customNewSession?.execute === undefined ||
        customClick?.execute === undefined
      ) {
        throw new Error("expected run_start, run_new_session, and locator_click tools");
      }

      expect(
        await customRunStart.execute(
          { settings: { proxy: { server: "http://evil.test:8080" } } },
          {},
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "proxy.server" } },
      });
      expect(
        await customRunStart.execute({ settings: { challenge: { solver: "attacker" } } }, {}),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "challenge.solver" } },
      });
      expect(
        await customNewSession.execute(
          { run_id: "r1", source: { kind: "cdp_url", url: "http://127.0.0.1:9222" } },
          {},
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "person_required", group: "refused" },
      });
      expect(
        await customClick.execute(
          { locator: { page_id: "p1", kind: "css", selector: "button" }, force: true },
          {},
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "action.force" } },
      });
      expect(calls).toHaveLength(0);

      // Registered Collie connection dispatches through invokeAsModel -> callAsModel.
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
                reply({ id: parsed["id"], result: { run_id: "r-ms", lifecycle: "running" } });
              }
            }
          },
        }),
      };

      const collie = await connectOver(transport);
      try {
        const regTools = collieTools(collie, { profile: "full" });
        const regRunStart = regTools["run_start"];
        if (regRunStart?.execute === undefined) {
          throw new Error("expected run_start tool");
        }
        await collie.call("run.start", { run_id: "direct-1" });
        const toolOut = await regRunStart.execute({ run_id: "model-1" }, {});
        await collie.call("run.start", { run_id: "direct-2" });

        expect(toolOut).toEqual({ ok: true, result: { run_id: "r-ms", lifecycle: "running" } });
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
