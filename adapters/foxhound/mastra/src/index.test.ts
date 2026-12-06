// Unit tests for `@goodfetch/foxhound-mastra` (ADRs 0011, 0070, 0095, 0099;
// #1522): verifies converted Mastra tool snapshots per profile and zero
// kept-off operations.
import type { RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { standardSchemaToJSONSchema } from "@mastra/core/schema";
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

describe("@goodfetch/foxhound-mastra converted tools", () => {
  it(
    "snapshots converted Mastra tools per profile with no kept-off operations",
    { tags: ["adapter:mastra", "story:11-1137"] },
    () => {
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );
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
        const tools = foxhoundTools(NOOP_CONNECTION, { profile });
        summary[profile] = Object.entries(tools).map(([name, definition]) => {
          expect(forbiddenToolNames.has(name), `${profile} must not expose ${name}`).toBe(false);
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

      expect(Object.keys(foxhoundTools(NOOP_CONNECTION))).toEqual(
        Object.keys(foxhoundTools(NOOP_CONNECTION, { profile: "crawl" })),
      );
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-mastra-converted-tools");
    },
  );
});
