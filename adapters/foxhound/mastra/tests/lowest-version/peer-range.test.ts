// Lowest-peer-version test for `@goodfetch/foxhound-mastra` (`@mastra/core@1.0.0`, #1522):
// compiles and runs an isolated consumer against the adapter's emitted
// `.d.ts`/`.js` resolving the pinned lowest peer `@mastra/core@1.0.0` with zero casts.
import { createRequire } from "node:module";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { describe, expect, it } from "vitest";
import {
  readPkgVersion,
  runIsolatedLowestPeerConsumer,
} from "../../../../collie/ai-sdk/tests/lowest-version/isolated-consumer.ts";

const localRequire = createRequire(import.meta.url);

const CONSUMER_SOURCE = `
import { writeFileSync } from "node:fs";
import { foxhoundTools } from "@goodfetch/foxhound-mastra";
import { GoodfetchError, type JSONValue, type RawParams } from "@goodfetch/foxhound";
import { Agent } from "@mastra/core/agent";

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

const resultPath = process.argv[2];
if (resultPath === undefined) {
  throw new Error("missing result path argument");
}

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

let step = 0;
let observedSuccess: Record<string, unknown> | undefined;
let observedError: Record<string, unknown> | undefined;

const model = {
  specificationVersion: "v3" as const,
  provider: "mock-provider",
  modelId: "mock-v3",
  supportedUrls: {},
  doGenerate: async ({
    prompt,
  }: {
    prompt: readonly { role: string; content: unknown }[];
  }) => {
    step += 1;
    const payload = extractLastToolPayload(prompt);
    if (step === 1) {
      return {
        content: [
          {
            type: "tool-call" as const,
            toolCallId: "m1",
            toolName: "crawl_start",
            input: JSON.stringify({
              seeds: [{ url: "https://shop.test/", label: "page" }],
            }),
          },
        ],
        finishReason: { unified: "tool-calls" as const, raw: undefined },
        usage: EMPTY_USAGE,
        warnings: [],
      };
    }
    if (step === 2) {
      observedSuccess = payload;
      return {
        content: [
          {
            type: "tool-call" as const,
            toolCallId: "m2",
            toolName: "run_report",
            input: JSON.stringify({ run_id: "missing" }),
          },
        ],
        finishReason: { unified: "tool-calls" as const, raw: undefined },
        usage: EMPTY_USAGE,
        warnings: [],
      };
    }
    observedError = payload;
    return {
      content: [{ type: "text" as const, text: "lowest-foxhound-mastra-done" }],
      finishReason: { unified: "stop" as const, raw: undefined },
      usage: EMPTY_USAGE,
      warnings: [],
    };
  },
  doStream: async () => {
    throw new Error("doStream not expected during Agent.generate()");
  },
};

const agent = new Agent({
  id: "foxhound-mastra-lowest",
  name: "Foxhound Mastra Lowest Peer Agent",
  instructions: "Use Foxhound tools.",
  model,
  tools,
});

const result = await agent.generate("Start a crawl and handle an error.", { maxSteps: 5 });

writeFileSync(
  resultPath,
  JSON.stringify({
    toolNames: Object.keys(tools),
    text: result.text,
    calls,
    observedSuccess,
    observedError,
  }),
  "utf8",
);
`;

describe(
  "@goodfetch/foxhound-mastra lowest peer (@mastra/core@1.0.0)",
  { tags: ["hermetic"] },
  () => {
    it(
      "drives a Mastra Agent tool loop on pinned lowest peer @mastra/core@1.0.0",
      { tags: ["adapter:mastra", "story:11-1137"] },
      () => {
        expect(readPkgVersion(localRequire.resolve("@mastra/core/package.json"))).toBe("1.0.0");

        const { output, adapterPeerVersion, consumerPeerVersion } = runIsolatedLowestPeerConsumer({
          product: "foxhound",
          adapter: "mastra",
          peerPackage: "@mastra/core",
          lowestVersionDir: import.meta.dirname,
          consumerSource: CONSUMER_SOURCE,
          // `@mastra/core@1.0.0`'s own `Tool` class is incompatible with its own
          // `ToolsInput` under `exactOptionalPropertyTypes: true` (upstream fixed later).
          exactOptionalPropertyTypes: false,
        });

        expect(adapterPeerVersion).toBe("1.0.0");
        expect(consumerPeerVersion).toBe("1.0.0");
        expect(output).toMatchObject({
          toolNames: foxhoundMcpTools("crawl").map((s) => s.name),
          text: "lowest-foxhound-mastra-done",
          calls: [
            { operation: "crawl.start", form: "tool" },
            { operation: "run.report", form: "tool" },
          ],
          observedSuccess: { ok: true, result: { run_id: "fh-lowest" } },
          observedError: {
            ok: false,
            error: { code: "run_not_found", group: "program", retryable: false },
          },
        });
      },
    );
  },
);
