// Lowest-peer-version test for `@goodfetch/foxhound-langchain` (`@langchain/core@1.1.8`, #1522):
// compiles and runs an isolated consumer against the adapter's emitted
// `.d.ts`/`.js` resolving the pinned lowest peer `@langchain/core@1.1.8` with zero casts.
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
import { FoxhoundDatasetLoader, foxhoundTools } from "@goodfetch/foxhound-langchain";
import { GoodfetchError, type JSONValue, type RawParams } from "@goodfetch/foxhound";
import type { BaseDocumentLoader } from "@langchain/core/document_loaders/base";
import { AIMessage, HumanMessage, ToolMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";

class ScriptedLowestChatModel extends FakeStreamingChatModel {
  private readonly decide: (messages: BaseMessage[]) => AIMessage;

  constructor(decide: (messages: BaseMessage[]) => AIMessage) {
    super({ responses: [] });
    this.decide = decide;
  }

  override bindTools(tools: Parameters<FakeStreamingChatModel["bindTools"]>[0]) {
    super.bindTools(tools);
    return new ScriptedLowestChatModel(this.decide);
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

const resultPath = process.argv[2];
if (resultPath === undefined) {
  throw new Error("missing result path argument");
}

// Compile-time check that FoxhoundDatasetLoader satisfies BaseDocumentLoader on lowest peer.
export const verifyLoaderType = (loader: FoxhoundDatasetLoader): BaseDocumentLoader => loader;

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
const byName = new Map(tools.map((t) => [t.name, t]));

let step = 0;
const model = new ScriptedLowestChatModel(() => {
  step += 1;
  if (step === 1) {
    return new AIMessage({
      content: "",
      tool_calls: [
        {
          id: "lc1",
          name: "crawl_start",
          args: { seeds: [{ url: "https://shop.test/", label: "page" }] },
          type: "tool_call",
        },
      ],
    });
  }
  if (step === 2) {
    return new AIMessage({
      content: "",
      tool_calls: [
        { id: "lc2", name: "run_report", args: { run_id: "missing" }, type: "tool_call" },
      ],
    });
  }
  return new AIMessage({ content: "lowest-foxhound-langchain-done" });
});

const bound = model.bindTools(tools);
const history: BaseMessage[] = [new HumanMessage("Start a crawl and handle an error.")];
const toolOutputs: unknown[] = [];

let finalMessage: AIMessage | undefined;
for (let turn = 0; turn < 5; turn += 1) {
  const reply = await bound.invoke(history);
  history.push(reply);
  const requested = reply.tool_calls ?? [];
  if (requested.length === 0) {
    finalMessage = reply;
    break;
  }
  for (const call of requested) {
    const target = byName.get(call.name);
    if (target === undefined) {
      throw new Error(\`unknown tool \${call.name}\`);
    }
    const raw = await target.invoke(call.args);
    const content = typeof raw === "string" ? raw : JSON.stringify(raw);
    toolOutputs.push(JSON.parse(content));
    history.push(
      new ToolMessage({
        content,
        tool_call_id: call.id ?? call.name,
        name: call.name,
      }),
    );
  }
}

writeFileSync(
  resultPath,
  JSON.stringify({
    toolNames: tools.map((t) => t.name),
    finalContent: finalMessage?.content,
    calls,
    toolOutputs,
  }),
  "utf8",
);
`;

describe(
  "@goodfetch/foxhound-langchain lowest peer (@langchain/core@1.1.8)",
  { tags: ["hermetic"] },
  () => {
    it(
      "drives a bound-tools loop on pinned lowest peer @langchain/core@1.1.8",
      { tags: ["adapter:langchain", "story:11-1137"] },
      () => {
        expect(readPkgVersion(localRequire.resolve("@langchain/core/package.json"))).toBe("1.1.8");

        const { output, adapterPeerVersion, consumerPeerVersion } = runIsolatedLowestPeerConsumer({
          product: "foxhound",
          adapter: "langchain",
          peerPackage: "@langchain/core",
          lowestVersionDir: import.meta.dirname,
          consumerSource: CONSUMER_SOURCE,
        });

        expect(adapterPeerVersion).toBe("1.1.8");
        expect(consumerPeerVersion).toBe("1.1.8");
        expect(output).toMatchObject({
          toolNames: foxhoundMcpTools("crawl").map((s) => s.name),
          finalContent: "lowest-foxhound-langchain-done",
          calls: [
            { operation: "crawl.start", form: "tool" },
            { operation: "run.report", form: "tool" },
          ],
          toolOutputs: [
            { ok: true, result: { run_id: "fh-lowest" } },
            {
              ok: false,
              error: { code: "run_not_found", group: "program", retryable: false },
            },
          ],
        });
      },
    );
  },
);
