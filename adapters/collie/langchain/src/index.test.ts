// Unit tests for `@goodfetch/collie-langchain` (ADRs 0011, 0070, 0071, 0095,
// 0099; spec #608, issue 1380): converted tool snapshots, kept-off surface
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
import { convertToOpenAITool } from "@langchain/core/utils/function_calling";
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

function parseOut(raw: unknown): unknown {
  return typeof raw === "string" ? JSON.parse(raw) : raw;
}

describe("@goodfetch/collie-langchain", () => {
  test(
    "snapshots the converted LangChain tools per profile and preserves metadata",
    { tags: ["adapter:langchain", "story:11-242"] },
    () => {
      const connection = stubConnection(async () => ({}));
      const summary: Record<
        string,
        readonly {
          name: string;
          description: string;
          readOnly: unknown;
          operationClass: unknown;
          hasObjectSchema: boolean;
        }[]
      > = {};

      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        summary[profile] = tools.map((definition) => {
          const openaiTool = convertToOpenAITool(definition);
          const params: unknown = openaiTool.function.parameters;
          return {
            name: openaiTool.function.name,
            description: openaiTool.function.description ?? "",
            readOnly: definition.metadata?.["readOnly"],
            operationClass: definition.metadata?.["operationClass"],
            hasObjectSchema: isRecord(params) && params["type"] === "object",
          };
        });
      }

      expect(collieTools(connection).map((item) => item.name)).toEqual(
        collieTools(connection, { profile: "browser" }).map((item) => item.name),
      );
      expect(summary).toMatchSnapshot();
    },
  );

  test(
    "offers none of the kept-off operations or granting parameters on any profile",
    { tags: ["adapter:langchain", "story:11-242"] },
    () => {
      const connection = stubConnection(async () => ({}));
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );

      const grantingParamsFound: string[] = [];
      for (const profile of ALL_PROFILES) {
        const tools = collieTools(connection, { profile });
        for (const item of tools) {
          expect(forbiddenToolNames.has(item.name), `${profile} must not expose ${item.name}`).toBe(
            false,
          );
          expect(
            item.name.startsWith("live_view_"),
            `${profile} must not expose ${item.name}`,
          ).toBe(false);
          if (item.name === "run_start" || item.name === "recipe_start") {
            const converted = convertToOpenAITool(item);
            const params: unknown = converted.function.parameters;
            if (
              isRecord(params) &&
              isRecord(params["properties"]) &&
              Object.hasOwn(params["properties"], "accept_plugin_change")
            ) {
              grantingParamsFound.push(`${profile}:${item.name}`);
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
    "announces form tool, never retries retryable errors, and returns structured error JSON",
    { tags: ["adapter:langchain", "story:11-242"] },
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
      const runStart = tools.find((item) => item.name === "run_start");
      const pageGoto = tools.find((item) => item.name === "page_goto");
      expect(runStart).toBeDefined();
      expect(pageGoto).toBeDefined();

      const okRaw = await runStart?.invoke({});
      const okParsed: unknown = typeof okRaw === "string" ? JSON.parse(okRaw) : okRaw;
      expect(okParsed).toEqual({ ok: true, result: { run_id: "r1" } });

      const errRaw = await pageGoto?.invoke({ page_id: "p1", url: "https://example.test" });
      const errParsed: unknown = typeof errRaw === "string" ? JSON.parse(errRaw) : errRaw;
      expect(errParsed).toMatchObject({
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
    { tags: ["adapter:langchain", "story:11-242"] },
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
          /playwright|@langchain\/openai|@langchain\/anthropic|@langchain\/google|openai|anthropic/i.test(
            entry,
          ),
      );
      expect(forbidden).toEqual([]);
    },
  );

  test(
    "fails closed on unregistered custom connections and routes registered Collie through invokeAsModel",
    { tags: ["adapter:langchain", "story:4-15"] },
    async () => {
      const calls: { operation: string; params: RawParams | undefined }[] = [];
      const custom = stubConnection(async (operation, params) => {
        calls.push({ operation, params });
        return { run_id: "safe-run", lifecycle: "running" };
      });
      const customTools = collieTools(custom, { profile: "full" });
      const customRunStart = customTools.find((item) => item.name === "run_start");
      const customNewSession = customTools.find((item) => item.name === "run_new_session");
      const customClick = customTools.find((item) => item.name === "locator_click");
      if (
        customRunStart === undefined ||
        customNewSession === undefined ||
        customClick === undefined
      ) {
        throw new Error("expected run_start, run_new_session, and locator_click tools");
      }

      expect(
        parseOut(
          await customRunStart.invoke({
            settings: {
              proxy: { server: "http://evil.test:8080" },
            },
          }),
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "proxy.server" } },
      });
      expect(
        parseOut(
          await customRunStart.invoke({
            settings: { security: { resolved_ip_check: false } },
          }),
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          details: { key: "security.resolved_ip_check" },
        },
      });
      expect(
        parseOut(
          await customNewSession.invoke({
            run_id: "r1",
            source: { kind: "cdp_url", url: "http://127.0.0.1:9222" },
          }),
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "person_required", group: "refused" },
      });
      expect(
        parseOut(
          await customClick.invoke({
            locator: { page_id: "p1", selector: "button" },
            force: true,
          }),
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
                reply({ id: parsed["id"], result: { run_id: "r-lc", lifecycle: "running" } });
              }
            }
          },
        }),
      };

      const collie = await connectOver(transport);
      try {
        const regTools = collieTools(collie, { profile: "full" });
        const regRunStart = regTools.find((item) => item.name === "run_start");
        if (regRunStart === undefined) {
          throw new Error("expected run_start tool");
        }
        await collie.call("run.start", { run_id: "direct-1" });
        const toolOut = parseOut(await regRunStart.invoke({ run_id: "model-1" }));
        await collie.call("run.start", { run_id: "direct-2" });

        expect(toolOut).toEqual({ ok: true, result: { run_id: "r-lc", lifecycle: "running" } });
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
