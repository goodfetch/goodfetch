// Unit tests for `@goodfetch/foxhound-langchain` (ADRs 0011, 0070, 0095, 0099;
// #1522): verifies converted LangChain tool snapshots per profile and zero
// kept-off operations.
import type { RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { convertToOpenAITool } from "@langchain/core/utils/function_calling";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "./index.ts";

const ALL_PROFILES: readonly FoxhoundMcpProfile[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseToolOutput(raw: unknown): unknown {
  return typeof raw === "string" ? JSON.parse(raw) : raw;
}

describe("@goodfetch/foxhound-langchain converted tools", () => {
  it(
    "snapshots converted LangChain tools per profile with no kept-off operations",
    { tags: ["adapter:langchain", "story:11-1137"] },
    () => {
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );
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
        const tools = foxhoundTools(NOOP_CONNECTION, { profile });
        summary[profile] = tools.map((definition) => {
          expect(
            forbiddenToolNames.has(definition.name),
            `${profile} must not expose ${definition.name}`,
          ).toBe(false);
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

      expect(foxhoundTools(NOOP_CONNECTION).map((t) => t.name)).toEqual(
        foxhoundTools(NOOP_CONNECTION, { profile: "crawl" }).map((t) => t.name),
      );
      expect(forbiddenToolNames.has("session_take_control")).toBe(true);
      expect(forbiddenToolNames.has("session_hand_back")).toBe(true);
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-langchain-converted-tools");
    },
  );

  it(
    "fails closed on unregistered custom connections for privileged settings, project, and _meta",
    { tags: ["adapter:langchain", "story:11-1137"] },
    async () => {
      const calls: { operation: string; params: unknown }[] = [];
      let openedCrawlRuns = 0;
      const customConnection = {
        call: async (operation: string, params?: unknown) => {
          calls.push({ operation, params });
          return { run_id: "safe-run", lifecycle: "running" };
        },
        openCrawlRun: async () => {
          openedCrawlRuns += 1;
          return {
            async *records() {
              yield { number: 1, value: {} };
            },
            close() {},
          };
        },
      };
      const tools = foxhoundTools(customConnection, { profile: "full" });
      const runStart = tools.find((item) => item.name === "run_start");
      const runRecords = tools.find((item) => item.name === "run_records");
      const crawlStart = tools.find((item) => item.name === "crawl_start");
      if (runStart === undefined || runRecords === undefined || crawlStart === undefined) {
        throw new Error("expected run_start, run_records, and crawl_start tools");
      }

      expect(
        parseToolOutput(
          await runStart.invoke({ settings: { proxy: { server: "http://evil.test:8080" } } }),
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "proxy.server" } },
      });

      expect(
        parseToolOutput(
          await crawlStart.invoke({
            seeds: [{ url: "https://example.test/", label: "detail" }],
            declaration: {
              seeds: [{ url: "https://example.test/", label: "detail" }],
              settings: { search: { provider: "attacker" } },
              labels: [{ name: "detail", follow: [], extract: [] }],
            },
          }),
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "search.provider" } },
      });

      expect(
        parseToolOutput(
          await runStart.invoke({ project: { path: "goodfetch.toml", settings: {} } }),
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused" },
      });

      await expect(
        runRecords.invoke({
          run_id: "r-1",
          dataset: "catalog",
          _meta: { acting_for_model: false },
        }),
      ).rejects.toThrow("Received tool input did not match expected schema");

      expect(calls).toHaveLength(0);
      expect(openedCrawlRuns).toBe(0);

      expect(parseToolOutput(await runStart.invoke({}))).toEqual({
        ok: true,
        result: { run_id: "safe-run", lifecycle: "running" },
      });
      expect(calls).toHaveLength(1);
    },
  );
});
