// J-060, "Give a framework's agent the browser tools and run a read, an Effect
// and a failing call", on the `adapter-ai-sdk` surface (ADRs 0011, 0063, 0070;
// spec #609, issue 1458).
import { Collie } from "@goodfetch/collie";
import { journey, taskStartUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { expect } from "vitest";
import { collieTools } from "../../src/index.ts";
import {
  extractLastToolResult,
  isRecord,
  requireString,
  textResponse,
  toolCallResponse,
} from "../helpers.ts";

const STEP_SETUP =
  "Wire Collie's browser tools to the framework's scripted model with the Proving ground's Fake model host isolated locally and no external model credentials";
const STEP_READ_EFFECT =
  "Run the agent to read structured fields from the Proving ground catalog page and perform the interactive click Effect once";
const STEP_FAIL_RECOVER =
  "Have the agent issue a failing tool call, receive its Error code and fix, recover, and finish the Run";
const CHECK_READ = "The agent reads the Proving ground product page's structured fields accurately";
const CHECK_EFFECT = "The agent performs the interactive button click Effect exactly once";
const CHECK_FAIL_RECOVER =
  "The failing call returns a typed Error code with a non-empty fix, and the agent recovers to finish the Run";

test(
  "J-060@adapter-ai-sdk",
  { tags: ["browser", "J-060", "adapter-ai-sdk"] },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new TypeError("J-060 has a Proving ground");
      }
      const productUrl = await taskStartUrl(provingGround, "catalog/2");
      const interactiveUrl = await taskStartUrl(provingGround, "actionability/1");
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
          if (collie === undefined || tools === undefined) {
            throw new TypeError("tools not initialized");
          }
          let pageId = "";
          let turn = 0;
          let clickResult: { type: string; value: unknown } | undefined;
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
              if (turn === 6) {
                const values = isRecord(lastResult?.value) ? lastResult.value["values"] : undefined;
                if (isRecord(values)) {
                  observedRecord = values;
                }
                return toolCallResponse("j6", "page_goto", {
                  page_id: pageId,
                  url: interactiveUrl,
                });
              }
              if (turn === 7) {
                return toolCallResponse("j7", "locator_click", {
                  locator: { page_id: pageId, selector: "#target" },
                });
              }
              clickResult = lastResult;
              return textResponse("read-and-effect-ok");
            },
          });
          await generateText({
            model,
            tools,
            prompt: "Read the product page fields and click #target once on the interactive page.",
            stopWhen: stepCountIs(12),
          });
          expect(clickResult).toMatchObject({ type: "json" });
          // `actionability/1` posts its click Effect asynchronously via `fetch('/effects')`
          // and writes `#done` only after the Proving ground records the Effect and answers.
          // Wait for `#done` before `STEP_FAIL_RECOVER` runs `run_finish` and closes the browser.
          await collie.call("locator.wait_for", {
            locator: { page_id: pageId, selector: "#done:not(:empty)" },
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
                return toolCallResponse("j9", "run_start", {
                  settings: { "mcp.oauth.issuer": "https://example.test" },
                });
              }
              if (turn === 2) {
                observedErrorOutput = lastResult;
                return toolCallResponse("j10", "run_finish", { run_id: runId });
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

        await run.expectTask(CHECK_READ, { records: [observedRecord] });
        await run.expectTask(CHECK_EFFECT, { records: [] });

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
