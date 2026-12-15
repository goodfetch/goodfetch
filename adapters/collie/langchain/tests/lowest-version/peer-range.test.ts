// Lowest- and highest-version peer range check for `@goodfetch/collie-langchain`
// (ADR 0070; spec #608, issue 1382): compiles and runs an isolated consumer
// against the adapter's emitted `.d.ts`/`.js` resolving the pinned lowest
// `@langchain/core@1.1.8` peer with zero type casts.
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import {
  readPkgVersion,
  runIsolatedLowestPeerConsumer,
} from "../../../ai-sdk/tests/lowest-version/isolated-consumer.ts";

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
import { collieTools } from "@goodfetch/collie-langchain";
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
const toolByName = new Map(tools.map((item) => [item.name, item]));
let step = 0;

const model = new ScriptedLowestChatModel(() => {
  step += 1;
  if (step === 1) {
    return new AIMessage({
      content: "",
      tool_calls: [{ id: "lc1", name: "run_start", args: {}, type: "tool_call" }],
    });
  }
  if (step === 2) {
    return new AIMessage({
      content: "",
      tool_calls: [
        {
          id: "lc2",
          name: "run_finish",
          args: { run_id: "missing-run" },
          type: "tool_call",
        },
      ],
    });
  }
  return new AIMessage({ content: "lowest-langchain-loop-complete" });
});

const bound = model.bindTools(tools);
const history: BaseMessage[] = [
  new HumanMessage("Start a run and handle a failing tool call."),
];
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
    const target = toolByName.get(call.name);
    if (target === undefined) {
      throw new Error(\`bound model requested unknown tool \${call.name}\`);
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
    finalContent: finalMessage?.content,
    calls: calls.map((c) => ({ operation: c.operation, form: c.options?.form })),
    toolOutputs,
  }),
  "utf8",
);
`;

describe("@goodfetch/collie-langchain peer range cells", { tags: ["hermetic"] }, () => {
  test(
    "drives a bound-tools agent loop against pinned lowest peer (@langchain/core@1.1.8)",
    { tags: ["adapter:langchain", "story:11-244"] },
    () => {
      const lowestVersion = readPkgVersion(localRequire.resolve("@langchain/core/package.json"));
      const highestVersion = readPkgVersion(adapterRequire.resolve("@langchain/core/package.json"));
      expect(lowestVersion).toBe("1.1.8");
      expect(highestVersion.startsWith("1.")).toBe(true);

      const { output, adapterPeerVersion, consumerPeerVersion } = runIsolatedLowestPeerConsumer({
        product: "collie",
        adapter: "langchain",
        peerPackage: "@langchain/core",
        lowestVersionDir: import.meta.dirname,
        consumerSource: CONSUMER_SOURCE,
      });

      expect(adapterPeerVersion).toBe("1.1.8");
      expect(consumerPeerVersion).toBe("1.1.8");
      expect(output).toMatchObject({
        finalContent: "lowest-langchain-loop-complete",
        calls: [
          { operation: "run.start", form: "tool" },
          { operation: "run.finish", form: "tool" },
        ],
        toolOutputs: [
          { ok: true, result: { run_id: "r-lowest" } },
          {
            ok: false,
            error: {
              code: "run_not_found",
              fix: "Pass a live run_id from run_start.",
            },
          },
        ],
      });

      const lowestManifest = readFileSync(join(import.meta.dirname, "package.json"), "utf8");
      expect(lowestManifest).toContain('"@langchain/core": "1.1.8"');
    },
  );
});
