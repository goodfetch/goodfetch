// J-060, "Give a framework's agent the browser tools and run a read, an Effect
// and a failing call", on the `adapter-langchain` surface (ADRs 0011, 0063,
// 0070; spec #609, issue 1458).
import { Collie } from "@goodfetch/collie";
import { journey, judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { AIMessage, HumanMessage, ToolMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";
import { createAgent } from "langchain";
import { expect } from "vitest";
import { collieTools } from "../../src/index.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseLastToolPayload(
  messages: readonly BaseMessage[],
): Record<string, unknown> | undefined {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i];
    if (message instanceof ToolMessage && typeof message.content === "string") {
      const parsed: unknown = JSON.parse(message.content);
      if (isRecord(parsed)) {
        return parsed;
      }
    }
  }
  return undefined;
}

function requireResultString(payload: Record<string, unknown> | undefined, key: string): string {
  const result = payload?.["result"];
  if (!isRecord(result) || typeof result[key] !== "string") {
    throw new TypeError(`expected string field result.${key}`);
  }
  return result[key];
}

class ScriptedToolChatModel extends FakeStreamingChatModel {
  private readonly decide: (messages: BaseMessage[]) => AIMessage;

  constructor(decide: (messages: BaseMessage[]) => AIMessage) {
    super({ responses: [] });
    this.decide = decide;
  }

  override bindTools(tools: Parameters<FakeStreamingChatModel["bindTools"]>[0]) {
    super.bindTools(tools);
    return new ScriptedToolChatModel(this.decide);
  }

  override async _generate(messages: BaseMessage[]): Promise<ChatResult> {
    const message = this.decide(messages);
    return {
      generations: [
        {
          text: typeof message.content === "string" ? message.content : "",
          message,
        },
      ],
    };
  }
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
  "J-060@adapter-langchain",
  { tags: ["J-060", "adapter-langchain"] },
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
      let observedErrorPayload: Record<string, unknown> | undefined;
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
            const result = payload?.["result"];
            const values = isRecord(result) ? result["values"] : undefined;
            if (isRecord(values)) {
              observedRecord = values;
            }
            return new AIMessage({ content: "read-ok" });
          });

          const agent = createAgent({ model, tools });
          await agent.invoke({
            messages: [new HumanMessage("Navigate to the product page and read its fields.")],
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
                    id: "lc6",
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
                    id: "lc7",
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
          const finalState = await agent.invoke({
            messages: [new HumanMessage("Attempt an invalid call, read its fix, and finish.")],
          });
          const last = finalState.messages[finalState.messages.length - 1];
          recoveredText = typeof last?.content === "string" ? last.content : "";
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
