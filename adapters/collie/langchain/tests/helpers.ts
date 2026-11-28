// Shared scripted-model helpers for `@goodfetch/collie-langchain` tests.
import { ToolMessage, type AIMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeStreamingChatModel } from "@langchain/core/utils/testing";

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseLastToolPayload(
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

export function requireResultString(
  payload: Record<string, unknown> | undefined,
  key: string,
): string {
  const result = payload?.["result"];
  if (!isRecord(result) || typeof result[key] !== "string") {
    throw new TypeError(`expected string field result.${key}`);
  }
  return result[key];
}

export class ScriptedToolChatModel extends FakeStreamingChatModel {
  private readonly decide: (messages: BaseMessage[]) => AIMessage;

  constructor(decide: (messages: BaseMessage[]) => AIMessage) {
    super({ responses: [] });
    this.decide = decide;
  }

  override bindTools(
    tools: Parameters<FakeStreamingChatModel["bindTools"]>[0],
  ): ScriptedToolChatModel {
    // Run `FakeStreamingChatModel.bindTools` to validate tool schema conversion,
    // then return a `ScriptedToolChatModel` copy so `decide` stays active
    // inside `createAgent` / `StateGraph`.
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
