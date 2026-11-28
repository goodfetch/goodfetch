// J-060, "Give a framework's agent the browser tools and run a read, an Effect
// and a failing call", on the `adapter-ai-sdk` surface (ADRs 0011, 0063, 0070;
// spec #609, issue 1458).
import { Collie } from "@goodfetch/collie";
import { journey, judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { expect } from "vitest";
import { collieTools } from "../../src/index.ts";

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

function toolCallResponse(toolCallId: string, toolName: string, input: Record<string, unknown>) {
  return {
    content: [
      {
        type: "tool-call" as const,
        toolCallId,
        toolName,
        input: JSON.stringify(input),
      },
    ],
    finishReason: { unified: "tool-calls" as const, raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

function textResponse(text: string) {
  return {
    content: [{ type: "text" as const, text }],
    finishReason: { unified: "stop" as const, raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function requireString(record: unknown, key: string): string {
  if (!isRecord(record) || typeof record[key] !== "string") {
    throw new TypeError(`expected string field ${key}`);
  }
  return record[key];
}

function extractLastToolResult(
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

const STEP_SETUP =
  "Configure the Proving ground's Fake model and host resolution and give the framework agent Collie's browser tools";
const STEP_READ_EFFECT =
  "Run the agent to perform an Effect once and read structured fields from the Proving ground page";
const STEP_FAIL_RECOVER =
  "Have the agent issue a failing tool call, receive its Error code and fix, recover, and finish the Run";
const CHECK_READ_EFFECT = "The agent reads the page's fields and performs the Effect once";
const CHECK_FAIL_RECOVER =
  "The failing call returns a typed Error code with a non-empty fix, and the agent recovers to finish the Run";

test(
  "J-060@adapter-ai-sdk",
  { tags: ["J-060", "adapter-ai-sdk"] },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new TypeError("J-060 has a Proving ground");
      }
      const productUrl = await taskStartUrl(provingGround, "catalog/2");
      let collie: Collie | undefined;
      let tools: ReturnType<typeof collieTools> | undefined;
      let runId = "";
      let observedRecord: Record<string, unknown> = {};
      let observedErrorOutput: { type: string; value: unknown } | undefined;
      let recoveredText = "";

      try {
        await run.step(STEP_SETUP, async () => {
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
          collie = await Collie.connect({ env: run.env });
          tools = collieTools(collie, { profile: "browser" });
        });

        await run.step(STEP_READ_EFFECT, async () => {
          if (tools === undefined) {
            throw new TypeError("tools not initialized");
          }
          let pageId = "";
          let turn = 0;
          const model = new MockLanguageModelV4({
            doGenerate: async ({ prompt }) => {
              turn += 1;
              const lastResult = extractLastToolResult(prompt);
              if (turn === 1) {
                return toolCallResponse("j1", "run_start", {});
              }
              if (turn === 2) {
                runId = requireString(lastResult?.value, "run_id");
                return toolCallResponse("j2", "run_new_session", { run_id: runId });
              }
              if (turn === 3) {
                const sessionId = requireString(lastResult?.value, "session_id");
                return toolCallResponse("j3", "session_new_page", { session_id: sessionId });
              }
              if (turn === 4) {
                pageId = requireString(lastResult?.value, "page_id");
                return toolCallResponse("j4", "page_goto", { page_id: pageId, url: productUrl });
              }
              if (turn === 5) {
                return toolCallResponse("j5", "page_read", {
                  page_id: pageId,
                  fields: {
                    id: { locator: { kind: "css", selector: "span.id" } },
                    name: { locator: { kind: "css", selector: "h1.name" } },
                    price: {
                      locator: { kind: "css", selector: "span.price" },
                      attribute: "data-price",
                      transform: { kind: "number", locale: "en" },
                    },
                  },
                });
              }
              const values = isRecord(lastResult?.value) ? lastResult.value["values"] : undefined;
              if (isRecord(values)) {
                observedRecord = values;
              }
              return textResponse("read-ok");
            },
          });
          await generateText({
            model,
            tools,
            prompt: "Navigate to the product page and read its fields.",
            stopWhen: stepCountIs(8),
          });
        });

        await run.step(STEP_FAIL_RECOVER, async () => {
          if (tools === undefined) {
            throw new TypeError("tools not initialized");
          }
          let turn = 0;
          const model = new MockLanguageModelV4({
            doGenerate: async ({ prompt }) => {
              turn += 1;
              const lastResult = extractLastToolResult(prompt);
              if (turn === 1) {
                return toolCallResponse("j6", "run_start", {
                  settings: { "mcp.oauth.issuer": "https://example.test" },
                });
              }
              if (turn === 2) {
                observedErrorOutput = lastResult;
                return toolCallResponse("j7", "run_finish", { run_id: runId });
              }
              return textResponse("recovered");
            },
          });
          const result = await generateText({
            model,
            tools,
            prompt: "Attempt an invalid call, read its fix, and finish the run.",
            stopWhen: stepCountIs(5),
          });
          recoveredText = result.text;
        });

        await run.check(CHECK_READ_EFFECT, async () => {
          const answer = await judgeTask(provingGround, {
            task: "catalog/2",
            records: [observedRecord],
          });
          expect(answer.outcome).toBe("verified");
        });

        await run.check(CHECK_FAIL_RECOVER, () => {
          expect(recoveredText).toBe("recovered");
          expect(observedErrorOutput).toMatchObject({
            type: "error-json",
            value: {
              code: "setting_not_applicable",
              group: expect.any(String),
              fix: expect.stringMatching(/\S/),
            },
          });
        });
      } finally {
        await collie?.close();
      }
    },
    { browser: true },
  ),
);
