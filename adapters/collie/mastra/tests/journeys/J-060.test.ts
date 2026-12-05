// J-060, "Give a framework's agent the browser tools and run a read, an Effect
// and a failing call", on the `adapter-mastra` surface (ADRs 0011, 0063, 0070;
// spec #609, issue 1458).
import { Collie } from "@goodfetch/collie";
import { journey, taskStartUrl, test } from "@goodfetch/test-support";
import { Agent } from "@mastra/core/agent";
import { MockLanguageModelV3 } from "ai/test";
import { expect } from "vitest";
import { collieTools } from "../../src/index.ts";
import {
  extractLastToolPayload,
  isRecord,
  requireResultString,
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
  "J-060@adapter-mastra",
  { tags: ["browser", "J-060", "adapter-mastra"] },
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
      let observedErrorPayload: Record<string, unknown> | undefined;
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
          let clickPayload: Record<string, unknown> | undefined;
          const model = new MockLanguageModelV3({
            doGenerate: async ({ prompt }) => {
              turn += 1;
              const payload = extractLastToolPayload(prompt);
              if (turn === 1) {
                return toolCallResponse("m1", "run_start", {});
              }
              if (turn === 2) {
                runId = requireResultString(payload, "run_id");
                return toolCallResponse("m2", "run_new_session", { run_id: runId });
              }
              if (turn === 3) {
                const sessionId = requireResultString(payload, "session_id");
                return toolCallResponse("m3", "session_new_page", { session_id: sessionId });
              }
              if (turn === 4) {
                pageId = requireResultString(payload, "page_id");
                return toolCallResponse("m4", "page_goto", { page_id: pageId, url: productUrl });
              }
              if (turn === 5) {
                return toolCallResponse("m5", "page_read", {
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
                const result = payload?.["result"];
                const values = isRecord(result) ? result["values"] : undefined;
                if (isRecord(values)) {
                  observedRecord = values;
                }
                return toolCallResponse("m6", "page_goto", {
                  page_id: pageId,
                  url: interactiveUrl,
                });
              }
              if (turn === 7) {
                return toolCallResponse("m7", "locator_click", {
                  locator: { page_id: pageId, selector: "#target" },
                });
              }
              clickPayload = payload;
              return textResponse("read-and-effect-ok");
            },
          });

          const agent = new Agent({
            id: "collie-j060-read-effect",
            name: "Collie J-060 Read & Effect Agent",
            instructions: "Use Collie browser tools to read pages and click #target once.",
            model,
            tools,
          });
          await agent.generate(
            "Read the product page fields and click #target once on the interactive page.",
            { maxSteps: 12 },
          );
          expect(clickPayload).toMatchObject({ ok: true });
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
          const model = new MockLanguageModelV3({
            doGenerate: async ({ prompt }) => {
              turn += 1;
              const payload = extractLastToolPayload(prompt);
              if (turn === 1) {
                return toolCallResponse("m9", "run_start", {
                  settings: { "mcp.oauth.issuer": "https://example.test" },
                });
              }
              if (turn === 2) {
                observedErrorPayload = payload;
                return toolCallResponse("m10", "run_finish", { run_id: runId });
              }
              return textResponse("recovered");
            },
          });

          const agent = new Agent({
            id: "collie-j060-recover",
            name: "Collie J-060 Recovery Agent",
            instructions: "Attempt a failing tool call, recover, and finish the run.",
            model,
            tools,
          });
          const result = await agent.generate(
            "Attempt an invalid call, read its fix, and finish.",
            {
              maxSteps: 5,
            },
          );
          recoveredText = result.text;
        });

        await run.expectTask(CHECK_READ, { records: [observedRecord] });
        await run.expectTask(CHECK_EFFECT, { records: [] });

        await run.check(CHECK_FAIL_RECOVER, () => {
          expect(recoveredText).toBe("recovered");
          expect(observedErrorPayload).toMatchObject({
            ok: false,
            error: {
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
