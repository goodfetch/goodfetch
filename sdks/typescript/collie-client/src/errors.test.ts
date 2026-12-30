// The error a reply raises: its code's generated class with the fields every
// error carries, or its group's class keeping the code when the SDK does not
// know it; and the reply an error is answered with. Python's
// `test_errors.py` is its twin.
import { readFileSync } from "node:fs";
import { describe, expect, test } from "vitest";
import { errorOfReply, replyOfError } from "./errors.ts";
import { isGoodfetchError } from "./goodfetch-error.ts";
import {
  ArtifactDownloadFailedError,
  BlockedError,
  CallCancelledError,
  ChallengeUnsolvedError,
  collieErrorClasses,
  errorGroupClasses,
  HookFailedError,
  InternalError,
  isCollieError,
  ModelUnavailableError,
  PageError,
  PageNavigatedDuringCallError,
  ProgramError,
  SettingInvalidError,
  type ArtifactDownloadFailedDetails,
  type CallCancelledDetails,
  type ErrorGroup,
  type HookFailedDetails,
  type ModelUsage,
  type PageNavigatedDuringCallDetails,
} from "./generated/index.ts";

interface CatalogCode {
  readonly name: string;
  readonly group: ErrorGroup;
  readonly retryable: boolean;
  readonly json_rpc_class: number;
}

/** The Error codes of the committed catalog file of `product`. */
function catalogOf(product: "collie" | "foxhound"): {
  readonly error_codes: readonly CatalogCode[];
} {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the committed catalog file lists each Error code with its group, wire class and retryable flag.
  return JSON.parse(
    readFileSync(
      new URL(`../../../../crates/goodfetch-protocol/generated/${product}.json`, import.meta.url),
      "utf8",
    ),
  ) as { readonly error_codes: readonly CatalogCode[] };
}

const catalog = catalogOf("collie");
const collieCodes = new Set(catalog.error_codes.map(({ name }) => name));
/** The Error codes only Foxhound carries (ADR 0095). */
const foxhoundOnlyCodes = catalogOf("foxhound").error_codes.filter(
  ({ name }) => !collieCodes.has(name),
);

/**
 * The usage of a call's model calls as the engine sends it (ADR 0101), in the
 * shape of `goodfetch-protocol`'s `ModelUsage`: no whole price, since one
 * model has none, and each Model reference's own counts and price.
 */
const usageSent = {
  calls: 3,
  tokens: 4500,
  input_tokens: 3600,
  cache_read_tokens: 3000,
  cache_write_tokens: 0,
  output_tokens: 900,
  reasoning_tokens: 300,
  price: null,
  by_model: {
    "anthropic/claude-sonnet-4-5": {
      calls: 1,
      tokens: 1500,
      input_tokens: 1200,
      cache_read_tokens: 1000,
      cache_write_tokens: 0,
      output_tokens: 300,
      reasoning_tokens: 100,
      price: { currency: "USD", amount: 4200 },
    },
    "local/qwen3_coder": {
      calls: 2,
      tokens: 3000,
      input_tokens: 2400,
      cache_read_tokens: 2000,
      cache_write_tokens: 0,
      output_tokens: 600,
      reasoning_tokens: 200,
      price: null,
    },
  },
};

/**
 * `usageSent` as a program reads and writes it (ADR 0099): each declared
 * field in camelCase, each Model reference spelled as sent, since it is data.
 */
const usageRead: ModelUsage = {
  calls: 3,
  tokens: 4500,
  inputTokens: 3600,
  cacheReadTokens: 3000,
  cacheWriteTokens: 0,
  outputTokens: 900,
  reasoningTokens: 300,
  price: null,
  byModel: {
    "anthropic/claude-sonnet-4-5": {
      calls: 1,
      tokens: 1500,
      inputTokens: 1200,
      cacheReadTokens: 1000,
      cacheWriteTokens: 0,
      outputTokens: 300,
      reasoningTokens: 100,
      price: { currency: "USD", amount: 4200 },
    },
    "local/qwen3_coder": {
      calls: 2,
      tokens: 3000,
      inputTokens: 2400,
      cacheReadTokens: 2000,
      cacheWriteTokens: 0,
      outputTokens: 600,
      reasoningTokens: 200,
      price: null,
    },
  },
};

/** The JSON-RPC error of a `setting_invalid` refusal carrying every common field. */
const refusal = {
  code: -32001,
  message: "page.goto's timeout of 0 ms is below the least, 1 ms",
  data: {
    code: "setting_invalid",
    retryable: false,
    fix: "Pass a timeout of 1 ms or more.",
    operation: "page.goto",
    call_id: "call-7",
    run_id: "run-3",
    target: "page.getByRole('button', { name: 'Buy' })",
    url: "https://shop.example/cart",
    observed: "a button that is disabled",
    limit: { key: "timeout", value: 0, layer: "run", origin: "argument" },
    call_log: ["waiting for getByRole('button')", "  locator resolved to <button>"],
    usage: usageSent,
    agent_task: { steps: [] },
    reason: "below_least",
  },
};

describe("errorOfReply", () => {
  test("keeps a new code that is also an inherited property of the class table", () => {
    const error = errorOfReply(
      { code: -32003, message: "failed", data: { code: "constructor", retryable: false } },
      collieErrorClasses,
    );

    expect(error).toBeInstanceOf(PageError);
    expect(error.code).toBe("constructor");
    expect(isCollieError(error)).toBe(false);
  });

  // ADR 0079: the codes JSON-RPC 2.0 predefines map to groups, invalid
  // params and method not found to `program`, the others to `internal`.
  test.for([
    { wireCode: -32602, code: "invalid_params", groupClass: ProgramError, group: "program" },
    { wireCode: -32601, code: "method_not_found", groupClass: ProgramError, group: "program" },
    { wireCode: -32700, code: "parse_error", groupClass: InternalError, group: "internal" },
    { wireCode: -32600, code: "invalid_request", groupClass: InternalError, group: "internal" },
    { wireCode: -32603, code: "internal_error", groupClass: InternalError, group: "internal" },
  ])(
    "raises the protocol failure $code in its group's class, keeping its code",
    ({ wireCode, code, groupClass, group }) => {
      const error = errorOfReply(
        { code: wireCode, message: "refused", data: { code, retryable: false } },
        {},
      );

      expect({
        isGroupClass: error instanceof groupClass,
        code: error.code,
        group: error.group,
      }).toEqual({
        isGroupClass: true,
        code,
        group,
      });
    },
  );

  // ADR 0079: a code a newer engine adds raises the class of the group its
  // JSON-RPC error code names, keeping the code as received.
  test("raises a code it does not know in its group's class, keeping the code", () => {
    const error = errorOfReply(
      {
        code: -32003,
        message: "the page went away",
        data: { code: "a_code_from_a_newer_engine", retryable: true },
      },
      collieErrorClasses,
    );

    expect({
      isGroupClass: error instanceof PageError,
      code: error.code,
      group: error.group,
      retryable: error.retryable,
    }).toEqual({
      isGroupClass: true,
      code: "a_code_from_a_newer_engine",
      group: "page",
      retryable: true,
    });
  });

  // ADRs 0079 and 0095: a program written for Collie that meets a Foxhound
  // engine raises each code only Foxhound carries in its group's class, with
  // the code and retryable flag the engine sent.
  test(
    "raises each code only Foxhound carries in its group's class, keeping its code and flag",
    { tags: ["story:11-1143"] },
    () => {
      const raised = foxhoundOnlyCodes.map(({ name, group, retryable, json_rpc_class }) => {
        const error = errorOfReply(
          { code: json_rpc_class, message: `failed with ${name}`, data: { code: name, retryable } },
          collieErrorClasses,
        );
        return {
          isGroupClass: error instanceof errorGroupClasses[group],
          code: error.code,
          group: error.group,
          retryable: error.retryable,
        };
      });

      expect(foxhoundOnlyCodes).not.toEqual([]);
      expect(raised).toEqual(
        foxhoundOnlyCodes.map(({ name, group, retryable }) => ({
          isGroupClass: true,
          code: name,
          group,
          retryable,
        })),
      );
    },
  );

  test(
    "raises the code's class with the fields every error carries, leaving the code's own details",
    { tags: ["story:11-30"] },
    () => {
      const error = errorOfReply(refusal, collieErrorClasses);

      expect(error).toBeInstanceOf(SettingInvalidError);
      expect({
        name: error.name,
        message: error.message,
        code: error.code,
        group: error.group,
        retryable: error.retryable,
        fix: error.fix,
        operation: error.operation,
        callId: error.callId,
        runId: error.runId,
        target: error.target,
        url: error.url,
        observed: error.observed,
        limit: error.limit,
        callLog: error.callLog,
        usage: error.usage,
        agentTask: error.agentTask,
        details: error.details,
      }).toEqual({
        name: "SettingInvalidError",
        message: refusal.message,
        code: "setting_invalid",
        group: "program",
        retryable: false,
        fix: refusal.data.fix,
        operation: "page.goto",
        callId: "call-7",
        runId: "run-3",
        target: refusal.data.target,
        url: refusal.data.url,
        observed: refusal.data.observed,
        limit: refusal.data.limit,
        callLog: refusal.data.call_log,
        usage: usageRead,
        agentTask: refusal.data.agent_task,
        details: { reason: "below_least" },
      });
    },
  );

  // ADRs 0099 and 0101: a program reads the usage as it reads every
  // `ModelUsage`, by the names its type declares.
  test("reads the usage's counts in camelCase, under each Model reference as sent", () => {
    const { usage } = errorOfReply(refusal, collieErrorClasses);

    expect({
      inputTokens: usage?.inputTokens,
      outputTokens: usage?.outputTokens,
      models: Object.keys(usage?.byModel ?? {}),
      cacheReadTokens: usage?.byModel?.["local/qwen3_coder"]?.cacheReadTokens,
    }).toEqual({
      inputTokens: 3600,
      outputTokens: 900,
      models: ["anthropic/claude-sonnet-4-5", "local/qwen3_coder"],
      cacheReadTokens: 2000,
    });
  });

  const counts = usageSent.by_model["local/qwen3_coder"];
  test.for([
    {
      order: "before",
      total: { inputTokens: 99, ...usageSent },
      model: { outputTokens: 99, ...counts },
    },
    {
      order: "after",
      total: { ...usageSent, inputTokens: 99 },
      model: { ...counts, outputTokens: 99 },
    },
  ])("reads the wire counts when extensions come $order them", ({ total, model }) => {
    const usage = {
      ...total,
      by_model: { ...usageSent.by_model, "local/qwen3_coder": model },
      provider_data: { inputTokens: 42 },
    };

    const error = errorOfReply(
      { ...refusal, data: { ...refusal.data, usage } },
      collieErrorClasses,
    );

    expect(error.usage).toEqual({ ...usageRead, provider_data: { inputTokens: 42 } });
  });

  // A code's own details may use a common field's name for something else,
  // such as `response_limit_exceeded`'s byte count or a redirect cap's
  // `{kind, name, count}`: a value without the field's shape stays there.
  test.for([
    { key: "limit", value: 10_485_760 },
    { key: "limit", value: { kind: "option", name: "max_redirects", count: 3 } },
    { key: "url", value: 404 },
    { key: "call_log", value: "one line" },
    { key: "usage", value: 7 },
  ])("leaves a $key of another shape in the code's details", ({ key, value }) => {
    const error = errorOfReply(
      {
        code: -32003,
        message: "too big",
        data: { code: "blocked", retryable: false, [key]: value },
      },
      collieErrorClasses,
    );

    expect({
      limit: error.limit,
      url: error.url,
      usage: error.usage,
      details: error.details,
    }).toEqual({
      limit: undefined,
      url: undefined,
      usage: undefined,
      details: { [key]: value },
    });
  });

  // ADRs 0092 and 0118: `blocked`'s `retry_after` is the time the site's
  // `Retry-After` asks for, sent in any offset and read as a `Date`; `null`
  // when it asks for none. The details keep it as sent.
  test.for([
    { sent: "2026-11-21T10:00:00+02:00", retryAfter: new Date("2026-11-21T08:00:00Z") },
    { sent: null, retryAfter: null },
    { sent: undefined, retryAfter: null },
  ])("reads blocked's retry_after $sent as a point in time", ({ sent, retryAfter }) => {
    const error = errorOfReply(
      {
        code: -32003,
        message: "blocked",
        data: { code: "blocked", retryable: false, cause: "rate_limit", retry_after: sent },
      },
      collieErrorClasses,
    );

    expect(error).toBeInstanceOf(BlockedError);
    expect({
      retryAfter: error instanceof BlockedError ? error.retryAfter : "not blocked",
      sent: error.details["retry_after"],
    }).toEqual({ retryAfter, sent });
  });

  // ADRs 0035, 0079 and 0092: `challenge_unsolved` is a `PageError` whose
  // typed details carry its Block cause (kept as received when unknown),
  // status and ladder `steps`.
  test.for([
    { blockCause: "challenge", status: 403 },
    { blockCause: "captcha", status: 200 },
    { blockCause: "vendor_puzzle", status: 403 },
  ])(
    "reads challenge_unsolved's typed details for $blockCause",
    { tags: ["story:11-102", "error:challenge_unsolved"] },
    ({ blockCause, status }) => {
      const steps = [
        { step: "filter_retry", outcome: "skipped", reason: "no_filter_hit" },
        { step: "timed_wait", outcome: "timed_out", reason: "timeout.challenge_wait" },
      ] as const;
      const error = errorOfReply(
        {
          code: -32003,
          message: "the Challenge ladder did not pass the challenge",
          data: {
            code: "challenge_unsolved",
            retryable: false,
            block_cause: blockCause,
            url: "https://shop.test/interstitial",
            status,
            steps,
          },
        },
        collieErrorClasses,
      );

      expect(error).toBeInstanceOf(ChallengeUnsolvedError);
      expect(error).toBeInstanceOf(PageError);
      expect(error).toMatchObject({
        code: "challenge_unsolved",
        group: "page",
        retryable: false,
        url: "https://shop.test/interstitial",
        typedDetails: {
          blockCause,
          status,
          steps,
        },
      });
    },
  );

  // ADRs 0080 and 0101: `model_unavailable`'s `retry_after` is how long the
  // Model provider asks to wait, a duration in milliseconds, never a point
  // in time; `null` when it asks for no wait.
  test.for([
    { sent: 1500, retryAfter: 1500 },
    { sent: null, retryAfter: null },
    { sent: undefined, retryAfter: null },
  ])("reads model_unavailable's retry_after $sent as a duration", ({ sent, retryAfter }) => {
    const error = errorOfReply(
      {
        code: -32006,
        message: "model_unavailable",
        data: {
          code: "model_unavailable",
          retryable: true,
          reason: "rate_limited",
          retry_after: sent,
        },
      },
      collieErrorClasses,
    );

    expect(error).toBeInstanceOf(ModelUnavailableError);
    expect({
      retryAfter: error instanceof ModelUnavailableError ? error.retryAfter : "not unavailable",
      sent: error.details["retry_after"],
    }).toEqual({ retryAfter, sent });
  });

  // ADRs 0079 and 0113: a call another task stopped reads who stopped it,
  // what closed under it and whom the stopping Client acts for, typed; a
  // value a newer engine names reaches the program unchanged.
  test.for([
    {
      sent: { by: "person", closed: "run", person: "ada" },
      read: { by: "person", closed: "run", person: "ada" },
    },
    { sent: { by: "client" }, read: { by: "client" } },
    {
      sent: { by: "a_stopper_from_a_newer_engine", closed: "a_value_from_a_newer_engine" },
      read: { by: "a_stopper_from_a_newer_engine", closed: "a_value_from_a_newer_engine" },
    },
  ])(
    "reads call_cancelled's details $sent typed",
    { tags: ["story:11-48", "error:call_cancelled"] },
    ({ sent, read }) => {
      const error = errorOfReply(
        {
          code: -32006,
          message: "the call was stopped under it",
          data: { code: "call_cancelled", retryable: false, ...sent },
        },
        collieErrorClasses,
      );

      const details: Readonly<CallCancelledDetails> | undefined =
        error instanceof CallCancelledError ? error.typedDetails : undefined;
      expect(details).toEqual(read);
    },
  );

  // ADRs 0079 and 0104: a Hook that raised reads its stage, its Hook
  // and the exception typed from the client package, since a Collie Run's
  // Script Hooks raise it too; a stage a newer engine names reaches the
  // program unchanged.
  test.for(["after_response", "a_stage_from_a_newer_engine"])(
    "reads hook_failed's details at the stage %s typed",
    { tags: ["error:hook_failed"] },
    (stage) => {
      const error = errorOfReply(
        {
          code: -32001,
          message: "the Hook checkPrice raised TypeError: price is undefined",
          data: {
            code: "hook_failed",
            retryable: true,
            stage,
            hook: "checkPrice",
            label: null,
            exception_type: "TypeError",
            exception_message: "price is undefined",
            exception_stack: "at checkPrice (crawl.ts:12:5)",
            wrapped_code: "header_forbidden",
          },
        },
        collieErrorClasses,
      );

      const details: Readonly<HookFailedDetails> | undefined =
        error instanceof HookFailedError ? error.typedDetails : undefined;
      expect(details).toEqual({
        stage,
        hook: "checkPrice",
        label: null,
        exceptionType: "TypeError",
        exceptionMessage: "price is undefined",
        exceptionStack: "at checkPrice (crawl.ts:12:5)",
        wrappedCode: "header_forbidden",
      });
    },
  );

  test("reads no typed details from a call_cancelled that names no one who stopped it", () => {
    const error = new CallCancelledError("stopped by its program");

    expect(error.typedDetails).toBeUndefined();
  });

  // ADR 0079: a failed download's details read typed, the artifact's pinners
  // as a list beside the failure its union flattens; its `fix` is the
  // error's, which every error carries.
  test("reads artifact_download_failed's pinners typed beside its failure", () => {
    const error = errorOfReply(
      {
        code: -32006,
        message: "the download of chromium failed",
        data: {
          code: "artifact_download_failed",
          retryable: true,
          artifact: { kind: "browser", name: "chromium", build: "141.0.7390.54-linux64" },
          pinned_by: [
            { kind: "product", name: "collie", version: "0.1.0" },
            { kind: "plugin", name: "stealth", version: "2.0.0" },
          ],
          host: "storage.googleapis.com",
          fix: "Retry, or install beforehand with `collie browser install`.",
          failure: "http_status",
          status: 503,
        },
      },
      collieErrorClasses,
    );

    const details: Readonly<ArtifactDownloadFailedDetails> | undefined =
      error instanceof ArtifactDownloadFailedError ? error.typedDetails : undefined;
    expect(details).toEqual({
      artifact: { kind: "browser", name: "chromium", build: "141.0.7390.54-linux64" },
      pinnedBy: [
        { kind: "product", name: "collie", version: "0.1.0" },
        { kind: "plugin", name: "stealth", version: "2.0.0" },
      ],
      host: "storage.googleapis.com",
      failure: "http_status",
      status: 503,
    });
    expect(error.fix).toBe("Retry, or install beforehand with `collie browser install`.");
  });

  // ADR 0079: a page that navigated during a call reads only where it went
  // as its details; the page it left is the error's `url`.
  test("reads page_navigated_during_call's details as where the page went", () => {
    const error = errorOfReply(
      {
        code: -32003,
        message: "the page navigated during the call",
        data: {
          code: "page_navigated_during_call",
          retryable: true,
          url: "https://example.com/cart",
          navigated_to: "https://example.com/login",
        },
      },
      collieErrorClasses,
    );

    const details: Readonly<PageNavigatedDuringCallDetails> | undefined =
      error instanceof PageNavigatedDuringCallError ? error.typedDetails : undefined;
    expect(details).toEqual({ navigatedTo: "https://example.com/login" });
    expect(error.url).toBe("https://example.com/cart");
  });

  // A `usage` that is no `ModelUsage` is not the error's: like a `limit` of
  // another shape, it stays in the code's details, as sent.
  test.for([
    { flaw: "that holds no counts", value: { kind: "proxy_bytes", amount: 12 } },
    { flaw: "with only camelCase counts", value: usageRead },
    {
      flaw: "with only camelCase counts for a model",
      value: { ...usageSent, by_model: usageRead.byModel },
    },
    {
      flaw: "lacking a count",
      value: Object.fromEntries(
        Object.entries(usageSent).filter(([name]) => name !== "reasoning_tokens"),
      ),
    },
    { flaw: "whose count is no number", value: { ...usageSent, input_tokens: "3600" } },
    { flaw: "with a negative count", value: { ...usageSent, input_tokens: -1 } },
    {
      flaw: "with a fractional count for a model",
      value: { ...usageSent, by_model: { "local/qwen3_coder": { ...counts, calls: 1.5 } } },
    },
    { flaw: "whose price is no amount", value: { ...usageSent, price: "free" } },
    {
      flaw: "whose price is a fraction of a millionth",
      value: { ...usageSent, price: { currency: "USD", amount: 0.5 } },
    },
    { flaw: "whose price lacks its amount", value: { ...usageSent, price: { currency: "USD" } } },
    {
      flaw: "whose price's currency is no text",
      value: { ...usageSent, price: { currency: 978, amount: 4200 } },
    },
    { flaw: "whose models are no map", value: { ...usageSent, by_model: ["local/qwen3_coder"] } },
    {
      flaw: "whose model holds no counts",
      value: { ...usageSent, by_model: { "local/qwen3_coder": 7 } },
    },
  ])("leaves a usage $flaw in the code's details", ({ value }) => {
    const error = errorOfReply(
      {
        code: -32006,
        message: "model_unavailable",
        data: { code: "model_unavailable", retryable: true, reason: "rate_limited", usage: value },
      },
      collieErrorClasses,
    );

    expect({ usage: error.usage, sent: error.details["usage"] }).toEqual({
      usage: undefined,
      sent: value,
    });
  });

  test("gives an error with no call log an empty one", () => {
    const error = errorOfReply(
      { code: -32003, message: "blocked", data: { code: "blocked", retryable: false } },
      collieErrorClasses,
    );

    expect(error.callLog).toEqual([]);
  });
});

describe("replyOfError", () => {
  test("answers with every field the error carries, which the reply raises back", () => {
    const error = errorOfReply(refusal, collieErrorClasses);

    expect(replyOfError(error)).toEqual(refusal);
  });

  // ADRs 0099 and 0101: the usage an error a program raised carries, such as
  // a handler's own, is sent as the engine names every `ModelUsage`.
  test("answers with a program's own usage in the engine's names", () => {
    const error = new ModelUnavailableError("the provider is rate limited", { usage: usageRead });

    expect(replyOfError(error).data["usage"]).toEqual(usageSent);
  });
});

describe("the generated error classes", () => {
  // ADR 0099: every Error code of the catalog has its class under its
  // group; a code named like its group is raised as its group's class.
  test.for(catalog.error_codes)(
    "raise $name under its group, with its code, group and retryable flag",
    { tags: ["story:11-28", "story:11-37"] },
    ({ name, group, retryable }) => {
      const known = collieErrorClasses[name];
      const error =
        known === undefined
          ? new errorGroupClasses[group]("failed", { code: name, group, retryable })
          : new known("failed");

      expect({
        isGroupClass: error instanceof errorGroupClasses[group],
        hasOwnClass: known !== undefined || name === group,
        name: error.name === (known ?? errorGroupClasses[group]).name,
        code: error.code,
        group: error.group,
        retryable: error.retryable,
        isGoodfetchError: isGoodfetchError(error),
        isCollieError: isCollieError(error),
      }).toEqual({
        isGroupClass: true,
        hasOwnClass: true,
        name: true,
        code: name,
        group,
        retryable,
        isGoodfetchError: true,
        isCollieError: true,
      });
    },
  );

  // The codes areas 5, 7 and 8 add, and the CLI's `person_required`, each
  // with its own class under the group its ADRs fix (ADRs 0033, 0035, 0039,
  // 0079 and 0092). Windows' refusal to start a file is
  // `executable_blocked_by_smart_app_control` (ADR 0039's note of 2026-10-20).
  test.for([
    ["browser_host_unreachable", "BrowserHostUnreachableError", "unavailable", true],
    ["browser_host_outdated", "BrowserHostOutdatedError", "unavailable", false],
    [
      "executable_blocked_by_smart_app_control",
      "ExecutableBlockedBySmartAppControlError",
      "refused",
      false,
    ],
    ["confinement_unavailable", "ConfinementUnavailableError", "refused", false],
    ["challenge_unsolved", "ChallengeUnsolvedError", "page", false],
    ["plugin_crashed", "PluginCrashedError", "unavailable", true],
    ["person_required", "PersonRequiredError", "refused", false],
  ] as const)(
    "raise %s as %s under its group",
    { tags: ["story:11-190"] },
    ([code, className, group, retryable]) => {
      const known = collieErrorClasses[code];
      const error = known === undefined ? undefined : new known("failed");

      expect({
        name: error?.name,
        isGroupClass: error instanceof errorGroupClasses[group],
        group: error?.group,
        retryable: error?.retryable,
      }).toEqual({ name: className, isGroupClass: true, group, retryable });
    },
  );

  test("tell a code Collie does not know from Collie's own, whatever the class", () => {
    const error = new ProgramError("failed", {
      code: "some_future_code",
      group: "program",
      retryable: false,
    });

    expect({
      isGoodfetchError: isGoodfetchError(error),
      isCollieError: isCollieError(error),
      isPlainError: isGoodfetchError(new Error("failed")),
    }).toEqual({ isGoodfetchError: true, isCollieError: false, isPlainError: false });
  });

  test("projects session_persistence_failed as non-retryable with typed delivery evidence distinct from pre-input refusals", () => {
    const error = errorOfReply(
      {
        code: -32006,
        message: "Session state persistence failed after `page.mouse.click`.",
        data: {
          code: "session_persistence_failed",
          retryable: false,
          session_id: "run-1/session-1",
          operation: "page.mouse.click",
          stage: "storage",
          input_dispatched: true,
          recovery_confirmed: false,
          saved_identity_retained: "acct-main",
          fix: "Do not repeat `page.mouse.click`; verify the outcome at the site.",
        },
      },
      collieErrorClasses,
    );

    expect(error.name).toBe("SessionPersistenceFailedError");
    expect(error instanceof errorGroupClasses.unavailable).toBe(true);
    expect(error.code).toBe("session_persistence_failed");
    expect(error.group).toBe("unavailable");
    expect(error.retryable).toBe(false);
    expect(error.details).toMatchObject({
      session_id: "run-1/session-1",
      stage: "storage",
      input_dispatched: true,
      recovery_confirmed: false,
      saved_identity_retained: "acct-main",
    });

    const notSavableError = errorOfReply(
      {
        code: -32001,
        message: "Borrowed browser cannot be saved directly.",
        data: {
          code: "session_not_savable",
          retryable: false,
          source: "cdp_url",
          alternative: "state_file",
        },
      },
      collieErrorClasses,
    );
    expect(notSavableError.name).toBe("SessionNotSavableError");
    expect(notSavableError instanceof ProgramError).toBe(true);
    expect(notSavableError.retryable).toBe(false);
  });
});
