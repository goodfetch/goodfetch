// Shared scripted-model helpers for `@goodfetch/collie-mastra` tests.

const EMPTY_USAGE = {
  inputTokens: { total: 10, noCache: 10, cacheRead: undefined, cacheWrite: undefined },
  outputTokens: { total: 5, text: 5, reasoning: undefined },
} as const;

export interface ScriptedToolCallResult {
  readonly content: Array<{
    readonly type: "tool-call";
    readonly toolCallId: string;
    readonly toolName: string;
    readonly input: string;
  }>;
  readonly finishReason: { readonly unified: "tool-calls"; readonly raw: undefined };
  readonly usage: typeof EMPTY_USAGE;
  readonly warnings: never[];
}

export interface ScriptedTextResult {
  readonly content: Array<{ readonly type: "text"; readonly text: string }>;
  readonly finishReason: { readonly unified: "stop"; readonly raw: undefined };
  readonly usage: typeof EMPTY_USAGE;
  readonly warnings: never[];
}

export function toolCallResponse(
  toolCallId: string,
  toolName: string,
  input: Record<string, unknown>,
): ScriptedToolCallResult {
  return {
    content: [
      {
        type: "tool-call",
        toolCallId,
        toolName,
        input: JSON.stringify(input),
      },
    ],
    finishReason: { unified: "tool-calls", raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

export function textResponse(text: string): ScriptedTextResult {
  return {
    content: [{ type: "text", text }],
    finishReason: { unified: "stop", raw: undefined },
    usage: EMPTY_USAGE,
    warnings: [],
  };
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function extractLastToolPayload(
  prompt: readonly { role: string; content: unknown }[],
): Record<string, unknown> | undefined {
  for (let i = prompt.length - 1; i >= 0; i -= 1) {
    const message = prompt[i];
    if (message?.role === "tool" && Array.isArray(message.content)) {
      const part: unknown = message.content[message.content.length - 1];
      if (isRecord(part) && part["type"] === "tool-result" && isRecord(part["output"])) {
        const value = part["output"]["value"];
        if (isRecord(value)) {
          return value;
        }
        if (typeof value === "string") {
          const parsed: unknown = JSON.parse(value);
          if (isRecord(parsed)) {
            return parsed;
          }
        }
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
