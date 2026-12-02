// Lowest-peer-version test for `@goodfetch/foxhound-ai-sdk` (`ai@7.0.0`, #1522):
// drives a multi-step `generateText` agent loop (success + failing GoodfetchError)
// against the pinned lowest peer `ai@7.0.0`.
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { foxhoundTools } from "@goodfetch/foxhound-ai-sdk";
import { GoodfetchError, type JSONValue, type RawParams } from "@goodfetch/foxhound";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect, it } from "vitest";

const localRequire = createRequire(import.meta.url);

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

function readPkgVersion(pkgJsonPath: string): string {
  const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError(`expected package.json object at ${pkgJsonPath}`);
  }
  const version = Reflect.get(parsed, "version");
  if (typeof version !== "string") {
    throw new TypeError(`missing version in ${pkgJsonPath}`);
  }
  return version;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function extractLastToolOutput(
  prompt: readonly { role: string; content: unknown }[],
): { type: string; value: unknown } | undefined {
  for (let i = prompt.length - 1; i >= 0; i -= 1) {
    const message = prompt[i];
    if (message?.role === "tool" && Array.isArray(message.content)) {
      const part: unknown = message.content[message.content.length - 1];
      if (
        isRecord(part) &&
        part["type"] === "tool-result" &&
        isRecord(part["output"]) &&
        typeof part["output"]["type"] === "string"
      ) {
        return { type: part["output"]["type"], value: part["output"]["value"] };
      }
    }
  }
  return undefined;
}

describe("@goodfetch/foxhound-ai-sdk lowest peer (ai@7.0.0)", { tags: ["hermetic"] }, () => {
  it(
    "drives a multi-step generateText tool loop on pinned lowest peer ai@7.0.0",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async () => {
      expect(readPkgVersion(localRequire.resolve("ai/package.json"))).toBe("7.0.0");

      const calls: { operation: string; form: string | undefined }[] = [];
      const tools = foxhoundTools({
        call: async (
          operation: string,
          _params?: RawParams,
          options?: { readonly form?: string | undefined },
        ): Promise<JSONValue> => {
          calls.push({ operation, form: options?.form });
          if (operation === "run.report") {
            throw new GoodfetchError("Unknown run id", {
              code: "run_not_found",
              group: "program",
              retryable: false,
              operation,
              fix: "Start a crawl first.",
            });
          }
          return { run_id: "fh-lowest" };
        },
      });
      expect(Object.keys(tools)).toEqual(foxhoundMcpTools("crawl").map((s) => s.name));

      let step = 0;
      let observedSuccess: { type: string; value: unknown } | undefined;
      let observedError: { type: string; value: unknown } | undefined;

      const model = new MockLanguageModelV4({
        doGenerate: async ({ prompt }) => {
          step += 1;
          const last = extractLastToolOutput(prompt);
          if (step === 1) {
            return {
              content: [
                {
                  type: "tool-call",
                  toolCallId: "f1",
                  toolName: "crawl_start",
                  input: JSON.stringify({ seeds: [{ url: "https://shop.test/", label: "page" }] }),
                },
              ],
              finishReason: { unified: "tool-calls", raw: undefined },
              usage: EMPTY_USAGE,
              warnings: [],
            };
          }
          if (step === 2) {
            observedSuccess = last;
            return {
              content: [
                {
                  type: "tool-call",
                  toolCallId: "f2",
                  toolName: "run_report",
                  input: JSON.stringify({ run_id: "missing" }),
                },
              ],
              finishReason: { unified: "tool-calls", raw: undefined },
              usage: EMPTY_USAGE,
              warnings: [],
            };
          }
          observedError = last;
          return {
            content: [{ type: "text", text: "lowest-foxhound-ai-sdk-done" }],
            finishReason: { unified: "stop", raw: undefined },
            usage: EMPTY_USAGE,
            warnings: [],
          };
        },
      });

      const res = await generateText({
        model,
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `foxhoundTools` is typed against highest peer `ai@7.0.99`, while `generateText` comes from lowest peer `ai@7.0.0`.
        tools: tools as unknown as NonNullable<Parameters<typeof generateText>[0]["tools"]>,
        prompt: "Start a crawl and handle a missing report.",
        stopWhen: stepCountIs(5),
      });

      expect(res.text).toBe("lowest-foxhound-ai-sdk-done");
      expect(calls).toEqual([
        { operation: "crawl.start", form: "tool" },
        { operation: "run.report", form: "tool" },
      ]);
      expect(observedSuccess).toEqual({ type: "json", value: { run_id: "fh-lowest" } });
      expect(observedError).toMatchObject({
        type: "error-json",
        value: { code: "run_not_found", group: "program", retryable: false },
      });
    },
  );
});
