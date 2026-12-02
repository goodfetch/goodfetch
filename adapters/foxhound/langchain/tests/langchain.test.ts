// Tests for `@goodfetch/foxhound-langchain` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies converted LangChain tool snapshots per profile, zero kept-off
// operations, and an end-to-end LangChain.js `createAgent` + `FakeStreamingChatModel`
// loop scripting an Effect, a read, and a failing call against a real Attached
// Foxhound engine.
import { Foxhound, type RawParams } from "@goodfetch/foxhound";
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { AIMessage, HumanMessage, ToolMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { convertToOpenAITool } from "@langchain/core/utils/function_calling";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";
import { createAgent } from "langchain";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "../src/index.ts";

const ALL_PROFILES: readonly FoxhoundMcpProfile[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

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

describe("@goodfetch/foxhound-langchain converted tools", { tags: ["hermetic"] }, () => {
  it(
    "snapshots converted LangChain tools per profile with no kept-off operations",
    { tags: ["adapter:langchain", "story:11-1137"] },
    () => {
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );
      const summary: Record<
        string,
        readonly {
          name: string;
          description: string;
          readOnly: unknown;
          operationClass: unknown;
          hasObjectSchema: boolean;
        }[]
      > = {};

      for (const profile of ALL_PROFILES) {
        const tools = foxhoundTools(NOOP_CONNECTION, { profile });
        summary[profile] = tools.map((definition) => {
          expect(
            forbiddenToolNames.has(definition.name),
            `${profile} must not expose ${definition.name}`,
          ).toBe(false);
          const openaiTool = convertToOpenAITool(definition);
          const params: unknown = openaiTool.function.parameters;
          return {
            name: openaiTool.function.name,
            description: openaiTool.function.description ?? "",
            readOnly: definition.metadata?.["readOnly"],
            operationClass: definition.metadata?.["operationClass"],
            hasObjectSchema: isRecord(params) && params["type"] === "object",
          };
        });
      }

      expect(foxhoundTools(NOOP_CONNECTION).map((t) => t.name)).toEqual(
        foxhoundTools(NOOP_CONNECTION, { profile: "crawl" }).map((t) => t.name),
      );
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-langchain-converted-tools");
    },
  );
});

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

        // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
        await using foxhound = await Foxhound.connect({ env });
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
                      network: { resolve: { [host]: [ip] } },
                      egress: { private_ranges: [host] },
                      site_preferences: { respect_robots_txt: false },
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
