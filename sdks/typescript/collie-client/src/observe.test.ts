// Unit tests for `page.observe` and `locator.observe` (ADR 0091; issue #829):
// candidate list, scoped locator observation, empty list as a normal outcome,
// `StepReport`, `ModelUsage`, and `model_not_configured` error decoding.
import { describe, expect, test } from "vitest";
import { errorOfReply } from "./errors.ts";
import { Page, Session } from "./generated/handles.ts";
import { collieErrorClasses, ModelNotConfiguredError, ProgramError } from "./generated/index.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type * as types from "./generated/types.ts";
import type { HandleHost, RunCopyConnection } from "./handle.ts";

interface RecordedCall {
  readonly operation: string;
  readonly params: unknown;
}

type ObserveResponder = (
  operation: keyof CollieOperationTypes,
  params: unknown,
) => Promise<unknown>;

function fakeHost<Id>(
  id: Id,
  calls: RecordedCall[],
  respond: ObserveResponder,
): HandleHost<Id, CollieOperationTypes> {
  const connection: RunCopyConnection = {
    engine: () => ({ kind: "attached" }),
    stream: () => {
      throw new Error("unexpected stream");
    },
  };
  return {
    id,
    connection,
    child: <ChildId>(childId: ChildId) => fakeHost(childId, calls, respond),
    call: async (operation, params) => {
      calls.push({ operation, params });
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- fake host returns scripted results matching the called operation.
      return (await respond(operation, params)) as CollieOperationTypes[typeof operation]["result"];
    },
    raw: async () => {
      throw new Error("unexpected raw");
    },
    close: async () => {},
    listen: () => {
      throw new Error("unexpected listen");
    },
    listenPublished: () => {
      throw new Error("unexpected listenPublished");
    },
  };
}

function makePage(calls: RecordedCall[], respond: ObserveResponder): Page {
  const session = new Session(fakeHost("sess-1", calls, respond));
  return new Page(fakeHost("page-1", calls, respond), session);
}

const SAMPLE_USAGE: types.ModelUsage = {
  calls: 1,
  tokens: 120,
  inputTokens: 100,
  cacheReadTokens: 20,
  cacheWriteTokens: 0,
  outputTokens: 20,
  reasoningTokens: 5,
  price: null,
  byModel: {
    "lab/qwen3": {
      calls: 1,
      tokens: 120,
      inputTokens: 100,
      cacheReadTokens: 20,
      cacheWriteTokens: 0,
      outputTokens: 20,
      reasoningTokens: 5,
      price: null,
    },
  },
};

const ZERO_USAGE: types.ModelUsage = {
  calls: 0,
  tokens: 0,
  inputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  outputTokens: 0,
  reasoningTokens: 0,
  price: null,
};

describe("observe", () => {
  test("page.observe sends params and returns candidates, StepReport, and ModelUsage", async () => {
    const calls: RecordedCall[] = [];
    const expected: types.ObserveResult = {
      output: [
        {
          locator: { pageId: "page-1", selector: "button.sign-in" },
          description: "Primary sign-in button",
          code: "page.locator('button.sign-in')",
        },
      ],
      step: { source: "model", model: "lab/qwen3" },
      usage: SAMPLE_USAGE,
    };
    const page = makePage(calls, async () => expected);

    const result = await page.observe("find the sign-in button", {
      model: "lab/qwen3",
      timeout: 30_000,
    });

    expect(calls).toEqual([
      {
        operation: "page.observe",
        params: {
          pageId: "page-1",
          instruction: "find the sign-in button",
          model: "lab/qwen3",
          timeout: 30_000,
        },
      },
    ]);
    expect(result).toEqual(expected);
    expect(result.step.source).toBe("model");
    expect(result.step.model).toBe("lab/qwen3");
    expect(result.usage.calls).toBe(1);
    expect(result.usage.tokens).toBe(120);
    expect(result.usage.byModel?.["lab/qwen3"]?.inputTokens).toBe(100);
  });

  test("locator.observe scopes the request to the locator and decodes journal replay", async () => {
    const calls: RecordedCall[] = [];
    const expected: types.ObserveResult = {
      output: [
        {
          locator: { pageId: "page-1", selector: "form.login button[type='submit']" },
          description: "Form submit button",
          code: "page.locator(\"form.login button[type='submit']\")",
        },
      ],
      step: { source: "journal" },
      usage: ZERO_USAGE,
    };
    const page = makePage(calls, async () => expected);

    const result = await page.locator("form.login").observe("find submit actions");

    expect(calls).toEqual([
      {
        operation: "locator.observe",
        params: {
          locator: { pageId: "page-1", selector: "form.login" },
          instruction: "find submit actions",
        },
      },
    ]);
    expect(result).toEqual(expected);
    expect(result.step.source).toBe("journal");
    expect(result.step.model).toBeUndefined();
    expect(result.usage.calls).toBe(0);
  });

  test("page.observe returns an empty output list as a normal outcome", async () => {
    const calls: RecordedCall[] = [];
    const expected: types.ObserveResult = {
      output: [],
      step: { source: "model", model: "lab/qwen3" },
      usage: {
        calls: 1,
        tokens: 45,
        inputTokens: 40,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        outputTokens: 5,
        reasoningTokens: 0,
        price: null,
      },
    };
    const page = makePage(calls, async () => expected);

    const result = await page.observe("find nonexistent banner");

    expect(result.output).toEqual([]);
    expect(result.step).toEqual({ source: "model", model: "lab/qwen3" });
    expect(result.usage.tokens).toBe(45);
  });

  test("model_not_configured decodes to ModelNotConfiguredError and surfaces from observe", async () => {
    const replyError = errorOfReply(
      {
        code: -32001,
        message: "page.observe needed a model and none is configured",
        data: {
          code: "model_not_configured",
          retryable: false,
          operation: "page.observe",
          fix: "Pass `model` on the call or set `ai.model`.",
        },
      },
      collieErrorClasses,
    );

    expect(replyError).toBeInstanceOf(ModelNotConfiguredError);
    expect(replyError).toBeInstanceOf(ProgramError);
    expect(replyError.code).toBe("model_not_configured");
    expect(replyError.group).toBe("program");
    expect(replyError.retryable).toBe(false);
    expect(replyError.operation).toBe("page.observe");
    expect(replyError.fix).toBe("Pass `model` on the call or set `ai.model`.");

    const calls: RecordedCall[] = [];
    const page = makePage(calls, async () => {
      throw replyError;
    });

    await expect(page.observe("find checkout")).rejects.toBeInstanceOf(ModelNotConfiguredError);
  });
});
