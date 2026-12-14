// Unit tests for `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies converted AI SDK tool snapshots per profile, zero kept-off
// operations, and `run_records` forwarding `through` and `wall` with failing
// `GoodfetchError` formatting.
import { ProgramError, type RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { asSchema, generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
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

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

describe("@goodfetch/foxhound-ai-sdk converted tools and bridge", () => {
  it(
    "snapshots converted AI SDK tools per profile with no kept-off operations",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async () => {
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );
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
        const tools = foxhoundTools(NOOP_CONNECTION, { profile });
        const entries = [];
        for (const [name, definition] of Object.entries(tools)) {
          expect(forbiddenToolNames.has(name), `${profile} must not expose ${name}`).toBe(false);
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

      // Default profile matches `crawl`, and Collie's `browser` tools are included.
      expect(Object.keys(foxhoundTools(NOOP_CONNECTION))).toEqual(
        Object.keys(foxhoundTools(NOOP_CONNECTION, { profile: "crawl" })),
      );
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-ai-sdk-converted-tools");
    },
  );

  it.for([
    { source: "explicit", through: 2, calls: ["run.report"] },
    { source: "dataset.page", through: undefined, calls: ["dataset.page", "run.report"] },
  ])(
    "bounds run_records by $source, preserves commit times and formats failing calls",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async ({ through, calls }) => {
      const operations: string[] = [];
      const observedOptions: {
        after?: number | undefined;
        through?: number | undefined;
        wall?: boolean | undefined;
      }[] = [];
      const connection = {
        call: async (operation: string, _params?: RawParams) => {
          operations.push(operation);
          if (operation === "run.report") {
            throw new ProgramError("Unknown run id", {
              code: "run_not_found",
              group: "program",
              retryable: false,
              operation,
              fix: "Start or open a valid run_id.",
            });
          }
          return { through: 2 };
        },
        openCrawlRun: async (_runId: string) => ({
          records: (
            _dataset: { readonly name: string },
            options?: {
              readonly after?: number | undefined;
              readonly through?: number | undefined;
              readonly wall?: boolean | undefined;
            },
          ) => {
            observedOptions.push({
              after: options?.after,
              through: options?.through,
              wall: options?.wall,
            });
            return (async function* () {
              yield {
                number: 1,
                committedAt: new Date("2026-03-04T05:06:07.123Z"),
                value: { id: "a" },
              };
              yield { number: 2, value: { id: "b" } };
            })();
          },
          close: async () => {},
        }),
      };

      const tools = foxhoundTools(connection, { profile: "crawl" });
      let step = 0;
      let observedRecords: unknown;
      let observedError: unknown;
      const model = new MockLanguageModelV4({
        doGenerate: async ({ prompt }) => {
          step += 1;
          const lastToolMsg = [...prompt].toReversed().find((m) => m.role === "tool");
          const lastPart =
            lastToolMsg && Array.isArray(lastToolMsg.content) ? lastToolMsg.content[0] : undefined;
          if (step === 1) {
            return {
              content: [
                {
                  type: "tool-call",
                  toolCallId: "t1",
                  toolName: "run_records",
                  input: JSON.stringify({
                    run_id: "r1",
                    dataset: "pages",
                    after: 0,
                    through,
                    wall: false,
                  }),
                },
              ],
              finishReason: { unified: "tool-calls", raw: "tool-calls" },
              usage: {
                inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                outputTokens: { total: 5, text: 0, reasoning: 0 },
              },
              warnings: [],
            };
          }
          if (step === 2) {
            observedRecords = isPlainObject(lastPart) ? lastPart["output"] : undefined;
            return {
              content: [
                {
                  type: "tool-call",
                  toolCallId: "t2",
                  toolName: "run_report",
                  input: JSON.stringify({ run_id: "missing" }),
                },
              ],
              finishReason: { unified: "tool-calls", raw: "tool-calls" },
              usage: {
                inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                outputTokens: { total: 5, text: 0, reasoning: 0 },
              },
              warnings: [],
            };
          }
          observedError = isPlainObject(lastPart) ? lastPart["output"] : undefined;
          return {
            content: [{ type: "text", text: "done" }],
            finishReason: { unified: "stop", raw: "stop" },
            usage: {
              inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
              outputTokens: { total: 5, text: 5, reasoning: 0 },
            },
            warnings: [],
          };
        },
      });

      const out = await generateText({
        model,
        tools,
        prompt: "Read bounded records and handle a failing report call.",
        stopWhen: stepCountIs(5),
      });
      expect(out.text).toBe("done");
      expect(operations).toEqual(calls);
      expect(observedRecords).toMatchObject({
        type: "json",
        value: {
          count: 2,
          records: [
            { number: 1, committedAt: "2026-03-04T05:06:07.123Z", value: { id: "a" } },
            { number: 2, value: { id: "b" } },
          ],
        },
      });
      expect(observedOptions).toEqual([{ after: 0, through: 2, wall: false }]);
      expect(observedError).toMatchObject({
        type: "error-json",
        value: {
          code: "run_not_found",
          group: "program",
          retryable: false,
          fix: "Start or open a valid run_id.",
        },
      });
    },
  );
});
