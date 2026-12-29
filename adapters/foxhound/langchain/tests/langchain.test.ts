// Integration tests for `@goodfetch/foxhound-langchain` (ADRs 0011, 0070, 0095,
// 0099; #1522): verifies an end-to-end LangChain.js `createAgent` +
// `FakeStreamingChatModel` loop scripting an Effect, a read, and a failing call
// against a real Attached Foxhound engine.
import { Foxhound } from "@goodfetch/foxhound";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { AIMessage, HumanMessage, ToolMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";
import { createAgent } from "langchain";
import { describe, expect } from "vitest";
import { foxhoundTools } from "../src/index.ts";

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

class ScriptedToolChatModel extends FakeStreamingChatModel {
  private readonly decide: (messages: BaseMessage[]) => AIMessage;

  constructor(decide: (messages: BaseMessage[]) => AIMessage) {
    super({ responses: [] });
    this.decide = decide;
  }

  override bindTools(
    tools: Parameters<FakeStreamingChatModel["bindTools"]>[0],
  ): ScriptedToolChatModel {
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

describe(
  "@goodfetch/foxhound-langchain against a real Attached Foxhound engine",
  { tags: ["hermetic"] },
  () => {
    test.override("provingGroundSeed", 1522);
    test.override("product", "foxhound");

    test(
      "agent scripts an Effect, a read, and a failing call through LangChain.js createAgent",
      { tags: ["adapter:langchain", "story:11-1137"] },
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
        let observedErrorPayload: Record<string, unknown> | undefined;

        const model = new ScriptedToolChatModel((messages) => {
          step += 1;
          const payload = parseLastToolPayload(messages);
          if (step === 1) {
            return new AIMessage({
              content: "",
              tool_calls: [
                {
                  id: "lc1",
                  name: "crawl_start",
                  args: {
                    run_id: "langchain-ts-crawl-1522",
                    seeds: [{ url: seedUrl, label: "page" }],
                    extraction: {
                      formats: { markdown: true },
                      follow: "none",
                    },
                    settings: {
                      fetch: { tier: "http" },
                    },
                  },
                  type: "tool_call",
                },
              ],
            });
          }
          if (step === 2) {
            const res = payload?.["result"];
            runId = isRecord(res) && typeof res["run_id"] === "string" ? res["run_id"] : "";
            return new AIMessage({
              content: "",
              tool_calls: [
                { id: "lc2", name: "run_finish", args: { run_id: runId }, type: "tool_call" },
              ],
            });
          }
          if (step === 3) {
            return new AIMessage({
              content: "",
              tool_calls: [
                {
                  id: "lc3",
                  name: "run_records",
                  args: { run_id: runId, dataset: "pages" },
                  type: "tool_call",
                },
              ],
            });
          }
          if (step === 4) {
            const res = payload?.["result"];
            observedRecordCount =
              isRecord(res) && Array.isArray(res["records"]) ? res["records"].length : 0;
            // Scripted failing call: unknown dataset triggers `dataset_unknown`.
            return new AIMessage({
              content: "",
              tool_calls: [
                {
                  id: "lc4",
                  name: "run_records",
                  args: { run_id: runId, dataset: "nonexistent_dataset" },
                  type: "tool_call",
                },
              ],
            });
          }
          observedErrorPayload = payload;
          return new AIMessage({ content: `langchain-read-${observedRecordCount}` });
        });

        const agent = createAgent({ model, tools });
        const outcome = await agent.invoke({
          messages: [new HumanMessage("Crawl the page, read Records, and handle an error.")],
        });

        const lastMessage = outcome.messages[outcome.messages.length - 1];
        expect(lastMessage?.content).toBe("langchain-read-1");
        expect(observedRecordCount).toBe(1);
        expect(observedErrorPayload).toMatchObject({
          ok: false,
          error: {
            code: "dataset_unknown",
            group: expect.any(String),
            message: expect.any(String),
          },
        });
      },
    );
  },
);
