// Lowest-peer-version test for `@goodfetch/foxhound-langchain` (`@langchain/core@1.1.8`, #1522):
// drives a bound-tools agent loop (success + failing GoodfetchError) against the
// pinned lowest peer `@langchain/core@1.1.8`.
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { foxhoundTools } from "@goodfetch/foxhound-langchain";
import { GoodfetchError, type JSONValue, type RawParams } from "@goodfetch/foxhound";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { AIMessage, HumanMessage, ToolMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";
import { describe, expect, it } from "vitest";

const localRequire = createRequire(import.meta.url);

function readPkgVersion(pkgJsonPath: string): string {
  const parsed: unknown = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError(`expected package.json object at ${pkgJsonPath}`);
  }
  const version = Reflect.get(parsed, "version");
  if (typeof version !== "string") {
    throw new TypeError(`missing version in ${pkgJsonPath}`);
  }
  return version;
}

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

describe(
  "@goodfetch/foxhound-langchain lowest peer (@langchain/core@1.1.8)",
  { tags: ["hermetic"] },
  () => {
    it(
      "drives a bound-tools loop on pinned lowest peer @langchain/core@1.1.8",
      { tags: ["adapter:langchain", "story:11-1137"] },
      async () => {
        expect(readPkgVersion(localRequire.resolve("@langchain/core/package.json"))).toBe("1.1.8");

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
        expect(tools.map((t) => t.name)).toEqual(foxhoundMcpTools("crawl").map((s) => s.name));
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

        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `foxhoundTools` is typed against highest peer `@langchain/core@1.5.1`, while `model` comes from lowest peer `@langchain/core@1.1.8`.
        const bound = model.bindTools(tools as unknown as Parameters<typeof model.bindTools>[0]);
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
              throw new Error(`unknown tool ${call.name}`);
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

        expect(finalMessage?.content).toBe("lowest-foxhound-langchain-done");
        expect(calls).toEqual([
          { operation: "crawl.start", form: "tool" },
          { operation: "run.report", form: "tool" },
        ]);
        expect(toolOutputs[0]).toEqual({ ok: true, result: { run_id: "fh-lowest" } });
        expect(toolOutputs[1]).toMatchObject({
          ok: false,
          error: { code: "run_not_found", group: "program", retryable: false },
        });
      },
    );
  },
);
