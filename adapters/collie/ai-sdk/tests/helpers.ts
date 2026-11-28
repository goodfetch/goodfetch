// Shared scripted-model helpers for `@goodfetch/collie-ai-sdk` tests.

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

export function toolCallResponse(
  toolCallId: string,
  toolName: string,
  input: Record<string, unknown>,
) {
  return {
    content: [
      {
        type: "tool-call" as const,
        toolCallId,
        toolName,
        input: JSON.stringify(input),
      },
    ],
    finishReason: { unified: "tool-calls" as const, raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

export function textResponse(text: string) {
  return {
    content: [{ type: "text" as const, text }],
    finishReason: { unified: "stop" as const, raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function requireString(record: unknown, key: string): string {
  if (!isRecord(record) || typeof record[key] !== "string") {
    throw new TypeError(`expected string field ${key}`);
  }
  return record[key];
}

export function extractLastToolResult(
  prompt: readonly { role: string; content: unknown }[],
): { type: string; value: unknown } | undefined {
  for (let i = prompt.length - 1; i >= 0; i -= 1) {
    const message = prompt[i];
    if (message?.role === "tool" && Array.isArray(message.content)) {
      const part: unknown = message.content[message.content.length - 1];
      if (
        isRecord(part) &&
        part["type"] === "tool-result" &&
        isRecord(part["output"]) &&
        typeof part["output"]["type"] === "string"
      ) {
        return { type: part["output"]["type"], value: part["output"]["value"] };
      }
    }
  }
  return undefined;
}
