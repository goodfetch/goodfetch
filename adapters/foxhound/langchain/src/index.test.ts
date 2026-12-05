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
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-langchain-converted-tools");
    },
  );
});
