// Integration tests for `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095,
// 0099; #1522): verifies an end-to-end Vercel AI SDK `generateText` agent loop
// scripting an Effect, a read, and a failing call against a real Attached
// Foxhound engine.
import { Foxhound } from "@goodfetch/foxhound";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect } from "vitest";
import { foxhoundTools } from "../src/index.ts";

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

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
        if (ip === undefined) {
          throw new Error(`missing resolve entry for ${host}`);
        }

        await using foxhound = await Foxhound.connect({
          env,
          settings: {
            network: { resolve: { [host]: [ip] } },
            egress: { privateRanges: [host] },
            sitePreferences: { respectRobotsTxt: false },
          },
        });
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
