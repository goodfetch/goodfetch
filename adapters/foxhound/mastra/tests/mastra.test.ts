// Tests for `@goodfetch/foxhound-mastra` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies converted Mastra tool snapshots per profile, zero kept-off
// operations, and an end-to-end Mastra `Agent` + `MockLanguageModelV3` loop
// scripting an Effect, a read, and a failing call against a real Attached
// Foxhound engine.
import { Foxhound, type RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { Agent } from "@mastra/core/agent";
import { standardSchemaToJSONSchema } from "@mastra/core/schema";
import { MockLanguageModelV3 } from "ai/test";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "../src/index.ts";

const ALL_PROFILES: readonly FoxhoundMcpProfile[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function extractLastToolPayload(
  prompt: readonly { role: string; content: unknown }[],
): Record<string, unknown> | undefined {
  for (let i = prompt.length - 1; i >= 0; i -= 1) {
    const message = prompt[i];
    if (message?.role === "tool" && Array.isArray(message.content)) {
      const part: unknown = message.content[message.content.length - 1];
      if (isRecord(part) && part["type"] === "tool-result" && isRecord(part["output"])) {
        const value = part["output"]["value"];
        if (isRecord(value)) {
          return value;
        }
        if (typeof value === "string") {
          const parsed: unknown = JSON.parse(value);
          if (isRecord(parsed)) {
            return parsed;
          }
        }
      }
    }
  }
  return undefined;
}

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

describe("@goodfetch/foxhound-mastra converted tools", { tags: ["hermetic"] }, () => {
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

describe(
  "@goodfetch/foxhound-mastra against a real Attached Foxhound engine",
  { tags: ["hermetic"] },
  () => {
    test.override("provingGroundSeed", 1522);
    test.override("product", "foxhound");

    test(
      "agent scripts an Effect, a read, and a failing call through Mastra Agent",
      { tags: ["adapter:mastra", "story:11-1137"] },
      async ({ env, provingGround }) => {
        const host = "shop.test";
        const seedUrl = provingGroundUrl(provingGround, host, "/1");
        const ip = provingGround.resolve[host];
        expect(ip).toBeDefined();
        if (ip === undefined) {
          throw new Error(`missing resolve entry for ${host}`);
        }

        // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
        await using foxhound = await Foxhound.connect({ env });
        const tools = foxhoundTools(foxhound, { profile: "crawl" });

        let runId = "";
        let step = 0;
        let observedRecordCount = 0;
        let observedErrorPayload: Record<string, unknown> | undefined;

        const model = new MockLanguageModelV3({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const payload = extractLastToolPayload(prompt);
            if (step === 1) {
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "m1",
                    toolName: "crawl_start",
                    input: JSON.stringify({
                      run_id: "mastra-crawl-1522",
                      seeds: [{ url: seedUrl, label: "page" }],
                      extraction: {
                        formats: { markdown: true },
                        follow: "none",
                      },
                      settings: {
                        fetch: { tier: "http" },
                        network: { resolve: { [host]: [ip] } },
                        egress: { private_ranges: [host] },
                        site_preferences: { respect_robots_txt: false },
                      },
                    }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: undefined },
                usage: EMPTY_USAGE,
                warnings: [],
              };
            }
            if (step === 2) {
              const res = payload?.["result"];
              runId =
                isRecord(res) && typeof res["run_id"] === "string"
                  ? res["run_id"]
                  : "mastra-crawl-1522";
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "m2",
                    toolName: "run_finish",
                    input: JSON.stringify({ run_id: runId }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: undefined },
                usage: EMPTY_USAGE,
                warnings: [],
              };
            }
            if (step === 3) {
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "m3",
                    toolName: "run_records",
                    input: JSON.stringify({ run_id: runId, dataset: "pages" }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: undefined },
                usage: EMPTY_USAGE,
                warnings: [],
              };
            }
            if (step === 4) {
              const res = payload?.["result"];
              observedRecordCount =
                isRecord(res) && Array.isArray(res["records"]) ? res["records"].length : 0;
              // Scripted failing call: unknown dataset triggers `dataset_unknown`.
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "m4",
                    toolName: "run_records",
                    input: JSON.stringify({ run_id: runId, dataset: "nonexistent_dataset" }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: undefined },
                usage: EMPTY_USAGE,
                warnings: [],
              };
            }
            observedErrorPayload = payload;
            return {
              content: [{ type: "text", text: `mastra-read-${observedRecordCount}` }],
              finishReason: { unified: "stop", raw: undefined },
              usage: EMPTY_USAGE,
              warnings: [],
            };
          },
        });

        const agent = new Agent({
          id: "foxhound-mastra-test",
          name: "Foxhound Mastra Test Agent",
          instructions: "Use Foxhound tools to crawl, read Records, and handle errors.",
          model,
          tools,
        });

        const result = await agent.generate("Crawl, read Records, and handle an error.", {
          maxSteps: 8,
        });

        expect(result.text).toBe("mastra-read-1");
        expect(observedRecordCount).toBe(1);
        expect(observedErrorPayload).toMatchObject({
          ok: false,
          error: {
            code: "dataset_unknown",
            group: expect.any(String),
            message: expect.any(String),
          },
        });
      },
    );
  },
);
