// Tests for `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies converted AI SDK tool snapshots per profile, zero kept-off
// operations, `run_records` forwarding `through` and `wall`, and an end-to-end
// Vercel AI SDK `generateText` agent loop scripting an Effect, a read, and a
// failing call against a real Attached Foxhound engine.
import { Foxhound, ProgramError, type RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { asSchema, generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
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

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

describe("@goodfetch/foxhound-ai-sdk converted tools and bridge", { tags: ["hermetic"] }, () => {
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

  it(
    "forwards through and wall in run_records and formats failing GoodfetchError calls",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async () => {
      const observedOptions: {
        after?: number | undefined;
        through?: number | undefined;
        wall?: boolean | undefined;
      }[] = [];
      const connection = {
        call: async (operation: string, _params?: RawParams) => {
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
              yield { number: 1, value: { id: "a" } };
              yield { number: 2, value: { id: "b" } };
            })();
          },
          close: async () => {},
        }),
      };

      const tools = foxhoundTools(connection, { profile: "crawl" });
      let step = 0;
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
                    through: 2,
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

describe(
  "@goodfetch/foxhound-ai-sdk against a real Attached Foxhound engine",
  { tags: ["hermetic"] },
  () => {
    test.override("provingGroundSeed", 1522);
    test.override("product", "foxhound");

    test(
      "agent scripts an Effect, a read, and a failing call through generateText",
      { tags: ["adapter:ai-sdk", "story:11-1137"] },
      async ({ env, provingGround }) => {
        const host = "shop.test";
        const seedUrl = provingGroundUrl(provingGround, host, "/1");
        const ip = provingGround.resolve[host];
        expect(ip).toBeDefined();

        // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
        await using foxhound = await Foxhound.connect({ env });
        const tools = foxhoundTools(foxhound, { profile: "crawl" });

        let runId = "";
        let step = 0;
        let observedRecordCount = 0;
        let observedErrorOutput: unknown;

        const model = new MockLanguageModelV4({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const lastToolMsg = [...prompt].toReversed().find((m) => m.role === "tool");
            const lastPart =
              lastToolMsg && Array.isArray(lastToolMsg.content)
                ? lastToolMsg.content[0]
                : undefined;
            const lastOutput = isPlainObject(lastPart) ? lastPart["output"] : undefined;
            const lastValue =
              isPlainObject(lastOutput) && isPlainObject(lastOutput["value"])
                ? lastOutput["value"]
                : undefined;

            if (step === 1) {
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "c1",
                    toolName: "crawl_start",
                    input: JSON.stringify({
                      run_id: "ai-sdk-crawl-1522",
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
                finishReason: { unified: "tool-calls", raw: "tool-calls" },
                usage: {
                  inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                  outputTokens: { total: 10, text: 0, reasoning: 0 },
                },
                warnings: [],
              };
            }
            if (step === 2) {
              const returnedRunId = lastValue?.["run_id"];
              runId = typeof returnedRunId === "string" ? returnedRunId : "ai-sdk-crawl-1522";
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "c2",
                    toolName: "run_finish",
                    input: JSON.stringify({ run_id: runId }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: "tool-calls" },
                usage: {
                  inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                  outputTokens: { total: 10, text: 0, reasoning: 0 },
                },
                warnings: [],
              };
            }
            if (step === 3) {
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "c3",
                    toolName: "run_records",
                    input: JSON.stringify({ run_id: runId, dataset: "pages" }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: "tool-calls" },
                usage: {
                  inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                  outputTokens: { total: 10, text: 0, reasoning: 0 },
                },
                warnings: [],
              };
            }
            if (step === 4) {
              const records = Array.isArray(lastValue?.["records"]) ? lastValue["records"] : [];
              observedRecordCount = records.length;
              // Scripted failing call: unknown dataset triggers `dataset_unknown`.
              return {
                content: [
                  {
                    type: "tool-call",
                    toolCallId: "c4",
                    toolName: "run_records",
                    input: JSON.stringify({ run_id: runId, dataset: "nonexistent_dataset" }),
                  },
                ],
                finishReason: { unified: "tool-calls", raw: "tool-calls" },
                usage: {
                  inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                  outputTokens: { total: 10, text: 0, reasoning: 0 },
                },
                warnings: [],
              };
            }
            observedErrorOutput = lastOutput;
            return {
              content: [{ type: "text", text: `read ${observedRecordCount} record(s)` }],
              finishReason: { unified: "stop", raw: "stop" },
              usage: {
                inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
                outputTokens: { total: 10, text: 10, reasoning: 0 },
              },
              warnings: [],
            };
          },
        });

        const result = await generateText({
          model,
          tools,
          prompt: "Crawl the page, read its Records, and handle a failing dataset read.",
          stopWhen: stepCountIs(8),
        });

        expect(result.text).toBe("read 1 record(s)");
        expect(observedErrorOutput).toMatchObject({
          type: "error-json",
          value: {
            code: "dataset_unknown",
            group: expect.any(String),
            message: expect.any(String),
          },
        });
      },
    );
  },
);
