// Tests for `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies MCP projection parity (names, descriptions, schemas) with snapshot,
// zero kept-off operations, and an end-to-end Vercel AI SDK `generateText`
// agent starting a code-free crawl and reading its Records against a real
// Attached Foxhound engine.
import { Foxhound, type RawParams } from "@goodfetch/foxhound";
import { foxhoundMcpTools, KEPT_OFF_OPERATIONS } from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "../src/index.ts";

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

describe("@goodfetch/foxhound-ai-sdk MCP projection parity", () => {
  it(
    "exposes the crawl profile matching the MCP projection with no kept-off operations",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    () => {
      const expected = foxhoundMcpTools("crawl");
      const tools = foxhoundTools(NOOP_CONNECTION);

      expect(Object.keys(tools)).toEqual(expected.map((s) => s.name));
      for (const spec of expected) {
        const entry = tools[spec.name];
        expect(entry).toBeDefined();
        expect(entry?.description).toBe(spec.description);
        expect(KEPT_OFF_OPERATIONS).not.toContain(spec.operation);
      }

      // Snapshot of the `crawl` profile tool catalog (names + descriptions + schemas).
      expect(
        expected.map((s) => ({
          name: s.name,
          operation: s.operation,
          description: s.description,
          inputSchema: s.inputSchema,
        })),
      ).toMatchSnapshot("foxhound-ai-sdk-crawl-tools");

      // Collie's tools are also offered when selecting Collie profiles.
      const browserTools = foxhoundTools(NOOP_CONNECTION, { profile: "browser" });
      expect(Object.keys(browserTools)).toContain("page_goto");
    },
  );
});

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

describe("@goodfetch/foxhound-ai-sdk against a real Attached Foxhound engine", () => {
  test.override("provingGroundSeed", 1522);
  test.override("product", "foxhound");

  test(
    "agent starts a code-free crawl and reads its Records through generateText",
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

      const model = new MockLanguageModelV4({
        doGenerate: async ({ prompt }) => {
          step += 1;
          const lastToolMsg = [...prompt].toReversed().find((m) => m.role === "tool");
          const lastPart =
            lastToolMsg && Array.isArray(lastToolMsg.content) ? lastToolMsg.content[0] : undefined;
          const lastValue =
            isPlainObject(lastPart) &&
            isPlainObject(lastPart["output"]) &&
            isPlainObject(lastPart["output"]["value"])
              ? lastPart["output"]["value"]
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
          const records = Array.isArray(lastValue?.["records"]) ? lastValue["records"] : [];
          return {
            content: [{ type: "text", text: `read ${records.length} record(s)` }],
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
        prompt: "Crawl the page and read its Records.",
        stopWhen: stepCountIs(6),
      });

      expect(result.text).toBe("read 1 record(s)");
    },
  );
});
