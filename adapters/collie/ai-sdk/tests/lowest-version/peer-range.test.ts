// Lowest- and highest-version peer range check for `@goodfetch/collie-ai-sdk`
// (ADR 0070; spec #608, issues 1378 and 1382): compiles and runs an isolated
// consumer against the adapter's emitted `.d.ts`/`.js` resolving the pinned
// lowest `ai@7.0.0` peer with zero type casts.
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { readPkgVersion, runIsolatedLowestPeerConsumer } from "./isolated-consumer.ts";

const localRequire = createRequire(import.meta.url);
const adapterRequire = createRequire(new URL("../../package.json", import.meta.url));

const CONSUMER_SOURCE = `
import { writeFileSync } from "node:fs";
import {
  GoodfetchError,
  type Connection,
  type JSONValue,
  type RawCallOptions,
  type RawParams,
} from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-ai-sdk";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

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

const resultPath = process.argv[2];
if (resultPath === undefined) {
  throw new Error("missing result path argument");
}

const calls: {
  operation: string;
  params: RawParams | undefined;
  options: RawCallOptions | undefined;
}[] = [];
const connection: Pick<Connection, "call"> = {
  call: async (operation, params, options): Promise<JSONValue> => {
    calls.push({ operation, params, options });
    if (operation === "run.finish") {
      throw new GoodfetchError("Unknown run id", {
        code: "run_not_found",
        group: "program",
        retryable: false,
        operation: "run.finish",
        fix: "Pass a live run_id from run_start.",
      });
    }
    return { run_id: "r-lowest" };
  },
};

const tools = collieTools(connection, { profile: "browser" });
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
          { type: "tool-call", toolCallId: "l1", toolName: "run_start", input: "{}" },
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
            toolCallId: "l2",
            toolName: "run_finish",
            input: JSON.stringify({ run_id: "missing-run" }),
          },
        ],
        finishReason: { unified: "tool-calls", raw: undefined },
        usage: EMPTY_USAGE,
        warnings: [],
      };
    }
    observedError = last;
    return {
      content: [{ type: "text", text: "lowest-loop-complete" }],
      finishReason: { unified: "stop", raw: undefined },
      usage: EMPTY_USAGE,
      warnings: [],
    };
  },
});

const result = await generateText({
  model,
  tools,
  prompt: "Start a run and handle a failing tool call.",
  stopWhen: stepCountIs(5),
});

writeFileSync(
  resultPath,
  JSON.stringify({
    text: result.text,
    calls: calls.map((c) => ({ operation: c.operation, form: c.options?.form })),
    observedSuccess,
    observedError,
  }),
  "utf8",
);
`;

describe("@goodfetch/collie-ai-sdk peer range cells", { tags: ["hermetic"] }, () => {
  test(
    "drives a multi-step generateText tool loop against pinned lowest peer (ai@7.0.0)",
    { tags: ["adapter:ai-sdk", "story:11-244"] },
    () => {
      const lowestVersion = readPkgVersion(localRequire.resolve("ai/package.json"));
      const highestVersion = readPkgVersion(adapterRequire.resolve("ai/package.json"));
      expect(lowestVersion).toBe("7.0.0");
      expect(highestVersion.startsWith("7.")).toBe(true);

      const { output, adapterPeerVersion, consumerPeerVersion } = runIsolatedLowestPeerConsumer({
        product: "collie",
        adapter: "ai-sdk",
        peerPackage: "ai",
        lowestVersionDir: import.meta.dirname,
        consumerSource: CONSUMER_SOURCE,
      });

      expect(adapterPeerVersion).toBe("7.0.0");
      expect(consumerPeerVersion).toBe("7.0.0");
      expect(output).toMatchObject({
        text: "lowest-loop-complete",
        calls: [
          { operation: "run.start", form: "tool" },
          { operation: "run.finish", form: "tool" },
        ],
        observedSuccess: { type: "json", value: { run_id: "r-lowest" } },
        observedError: {
          type: "error-json",
          value: {
            code: "run_not_found",
            fix: "Pass a live run_id from run_start.",
          },
        },
      });

      const lowestManifest = readFileSync(join(import.meta.dirname, "package.json"), "utf8");
      expect(lowestManifest).toContain('"ai": "7.0.0"');
    },
  );
});
