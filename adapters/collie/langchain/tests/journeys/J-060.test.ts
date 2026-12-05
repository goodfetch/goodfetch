// J-060, "Give a framework's agent the browser tools and run a read, an Effect
// and a failing call", on the `adapter-langchain` surface (ADRs 0011, 0063,
// 0070; spec #609, issue 1458).
import { Collie } from "@goodfetch/collie";
import { journey, taskStartUrl, test } from "@goodfetch/test-support";
import { AIMessage, HumanMessage } from "@langchain/core/messages";
import { createAgent } from "langchain";
import { expect } from "vitest";
import { collieTools } from "../../src/index.ts";
import {
  isRecord,
  parseLastToolPayload,
  requireResultString,
  ScriptedToolChatModel,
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
  "J-060@adapter-langchain",
  { tags: ["browser", "J-060", "adapter-langchain"] },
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
          const model = new ScriptedToolChatModel((messages) => {
            turn += 1;
            const payload = parseLastToolPayload(messages);
            if (turn === 1) {
              return new AIMessage({
                content: "",
                tool_calls: [{ id: "lc1", name: "run_start", args: {}, type: "tool_call" }],
              });
            }
            if (turn === 2) {
              runId = requireResultString(payload, "run_id");
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc2",
                    name: "run_new_session",
                    args: { run_id: runId },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 3) {
              const sessionId = requireResultString(payload, "session_id");
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc3",
                    name: "session_new_page",
                    args: { session_id: sessionId },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 4) {
              pageId = requireResultString(payload, "page_id");
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc4",
                    name: "page_goto",
                    args: { page_id: pageId, url: productUrl },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 5) {
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc5",
                    name: "page_read",
                    args: {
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
                    },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 6) {
              const result = payload?.["result"];
              const values = isRecord(result) ? result["values"] : undefined;
              if (isRecord(values)) {
                observedRecord = values;
              }
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc6",
                    name: "page_goto",
                    args: { page_id: pageId, url: interactiveUrl },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 7) {
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc7",
                    name: "locator_click",
                    args: { locator: { page_id: pageId, selector: "#target" } },
                    type: "tool_call",
                  },
                ],
              });
            }
            clickPayload = payload;
            return new AIMessage({ content: "read-and-effect-ok" });
          });

          const agent = createAgent({ model, tools });
          await agent.invoke({
            messages: [
              new HumanMessage(
                "Read the product page fields and click #target once on the interactive page.",
              ),
            ],
          });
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
          const model = new ScriptedToolChatModel((messages) => {
            turn += 1;
            const payload = parseLastToolPayload(messages);
            if (turn === 1) {
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc9",
                    name: "run_start",
                    args: { settings: { "mcp.oauth.issuer": "https://example.test" } },
                    type: "tool_call",
                  },
                ],
              });
            }
            if (turn === 2) {
              observedErrorPayload = payload;
              return new AIMessage({
                content: "",
                tool_calls: [
                  {
                    id: "lc10",
                    name: "run_finish",
                    args: { run_id: runId },
                    type: "tool_call",
                  },
                ],
              });
            }
            return new AIMessage({ content: "recovered" });
          });

          const agent = createAgent({ model, tools });
          const state = await agent.invoke({
            messages: [new HumanMessage("Attempt an invalid call, read its fix, and finish.")],
          });
          const last = state.messages[state.messages.length - 1];
          recoveredText = typeof last?.content === "string" ? last.content : "";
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
