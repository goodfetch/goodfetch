// The errors a Connection raises (ADR 0079): an engine's JSON-RPC error
// turned into its code's generated class, or its group's class keeping the
// code when the SDK does not know it. No reply is refused for its shape
// (STYLE.md, SDK idioms): a field every error carries is read where the
// value has the field's shape, and stays the code's own detail otherwise.
// And the other way, the JSON-RPC error a request the engine sent is
// answered with.
import { isRecord } from "./framing.ts";
import { markEngineReply } from "./goodfetch-error.ts";
import {
  errorGroupClasses,
  errorGroupOfProtocolFailure,
  errorGroupOfWireClass,
  GoodfetchError,
  InternalError,
  type ErrorClass,
  type ErrorFields,
  type ErrorGroup,
  type ErrorLimit,
} from "./generated/errors.ts";
import type { ModelCounts, ModelUsage, UsageAmount } from "./generated/types.ts";
import { collieWire, type CollieWireType } from "./generated/wire.ts";
import { fromWire, toWire, type WirePath } from "./wire.ts";

/** The error classes a Connection raises by code: its Product's own. */
export type ErrorClasses = Readonly<Record<string, ErrorClass>>;

/**
 * The code a JSON-RPC error with no Error code takes: a bug in Goodfetch,
 * in its group's class.
 */
const NO_CODE = "internal";

function text(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function lines(value: unknown): readonly string[] | undefined {
  return Array.isArray(value) && value.every((line) => typeof line === "string")
    ? value
    : undefined;
}

function settingLimit(value: unknown): ErrorLimit | undefined {
  return isRecord(value) && typeof value["key"] === "string" && typeof value["layer"] === "string"
    ? // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine messages are not validated beyond `hello`'s protocol version (STYLE.md): an object with a setting's key and layer is its limit.
      (value as ErrorLimit)
    : undefined;
}

/** Where the wire table holds a `ModelUsage`'s fields (ADR 0099). */
const MODEL_USAGE: WirePath = { type: "ModelUsage" satisfies CollieWireType };

/** The fields of a `ModelCounts` that are counts. */
type CountField = {
  [Field in keyof ModelCounts]-?: ModelCounts[Field] extends number ? Field : never;
}[keyof ModelCounts];

/** Every count of a `ModelCounts`, which the compiler keeps whole as the catalog adds one. */
const COUNT_FIELDS: Readonly<Record<CountField, true>> = {
  calls: true,
  tokens: true,
  inputTokens: true,
  cacheReadTokens: true,
  cacheWriteTokens: true,
  outputTokens: true,
  reasoningTokens: true,
};

/** Model calls, tokens and millionths of a currency are all whole counts. */
function isCount(value: unknown): boolean {
  return typeof value === "number" && Number.isInteger(value) && value >= 0;
}

function isUsageAmount(value: unknown): value is UsageAmount {
  if (!isRecord(value)) {
    return false;
  }
  const { amount, currency } = value;
  return (
    isCount(amount) && (currency === undefined || currency === null || typeof currency === "string")
  );
}

function isModelCounts(value: unknown): value is ModelCounts {
  if (!isRecord(value)) {
    return false;
  }
  const { price } = value;
  return (
    Object.keys(COUNT_FIELDS).every((count) => isCount(value[count])) &&
    (price === undefined || price === null || isUsageAmount(price))
  );
}

function isModelUsage(value: unknown): value is ModelUsage {
  if (!isRecord(value)) {
    return false;
  }
  const { byModel } = value;
  return (
    isModelCounts(value) &&
    (byModel === undefined ||
      (isRecord(byModel) && Object.values(byModel).every((counts) => isModelCounts(counts))))
  );
}

/**
 * An error's `usage`, read through the wire table as every `ModelUsage` is
 * (ADRs 0099 and 0101): its fields in camelCase, each Model reference as
 * sent. A value that is no `ModelUsage` is not the field, as with `limit`.
 */
function modelUsage(value: unknown): ModelUsage | undefined {
  const read = fromWire(value, MODEL_USAGE, collieWire.types);
  return isModelUsage(read) ? read : undefined;
}

/**
 * The fields every error carries, read from a reply's `data` in wire names,
 * and the code's own details, which are the rest. A code's details may use
 * a field's name for something else, such as `response_limit_exceeded`'s
 * byte count as `limit`: a value without the field's shape stays in them.
 */
function fieldsOfData(data: Readonly<Record<string, unknown>>): ErrorFields {
  const taken = new Set(["code", "retryable"]);
  function take<Field>(
    key: string,
    read: (value: unknown) => Field | undefined,
  ): Field | undefined {
    const field = read(data[key]);
    if (field !== undefined) {
      taken.add(key);
    }
    return field;
  }
  const fields = {
    fix: take("fix", text),
    operation: take("operation", text),
    callId: take("call_id", text),
    runId: take("run_id", text),
    target: take("target", text),
    url: take("url", text),
    observed: take("observed", text),
    limit: take("limit", settingLimit),
    callLog: take("call_log", lines) ?? [],
    usage: take("usage", modelUsage),
    agentTask: take("agent_task", (value) => (isRecord(value) ? value : undefined)),
  };
  return {
    ...fields,
    details: Object.fromEntries(Object.entries(data).filter(([key]) => !taken.has(key))),
  };
}

/** The wire names of the fields an error carries, `fieldsOfData` read the other way. */
function dataOfFields(error: GoodfetchError): Readonly<Record<string, unknown>> {
  const fields: Readonly<Record<string, unknown>> = {
    fix: error.fix,
    operation: error.operation,
    call_id: error.callId,
    run_id: error.runId,
    target: error.target,
    url: error.url,
    observed: error.observed,
    limit: error.limit,
    call_log: error.callLog.length === 0 ? undefined : error.callLog,
    usage: toWire(error.usage, MODEL_USAGE, collieWire.types),
    agent_task: error.agentTask,
  };
  return Object.fromEntries(Object.entries(fields).filter(([, value]) => value !== undefined));
}

/** The error a reply's JSON-RPC `error` raises. */
export function errorOfReply(error: unknown, classes: ErrorClasses): GoodfetchError {
  const reply = isRecord(error) ? error : {};
  const message =
    typeof reply["message"] === "string" ? reply["message"] : "the engine failed the call";
  const data = isRecord(reply["data"]) ? reply["data"] : {};
  const { code, retryable } = data;
  const fields = fieldsOfData(data);
  const known =
    typeof code === "string" && Object.hasOwn(classes, code) ? classes[code] : undefined;
  if (known !== undefined) {
    const failure = new known(message, fields);
    // The engine can clear the catalog flag after input may have reached the site.
    if (retryable === false && failure.retryable) {
      Object.defineProperty(failure, "retryable", { value: false });
    }
    return markEngineReply(failure);
  }
  // A group's wire class, or a code JSON-RPC predefines, which a failure of
  // the protocol itself takes, such as `-32602` for invalid params (ADR 0079).
  const wireClass = typeof reply["code"] === "number" ? reply["code"] : undefined;
  const group =
    (wireClass === undefined
      ? undefined
      : (errorGroupOfWireClass[wireClass] ?? errorGroupOfProtocolFailure[wireClass])) ?? "internal";
  return markEngineReply(
    new errorGroupClasses[group](message, {
      ...fields,
      code: typeof code === "string" ? code : NO_CODE,
      group,
      retryable: retryable === true,
    }),
  );
}

/** The wire class of each group (ADR 0038): `errorGroupOfWireClass` read the other way. */
const wireClassOfGroup: ReadonlyMap<ErrorGroup, number> = new Map(
  Object.entries(errorGroupOfWireClass).map(([wireClass, group]) => [group, Number(wireClass)]),
);

/** A JSON-RPC `error`, as the engine reads one (ADR 0038). */
export interface ErrorReply {
  /** The group's wire class. */
  readonly code: number;
  readonly message: string;
  /** The Error code, whether it is retryable, the fields the error carries and its details. */
  readonly data: Readonly<Record<string, unknown>>;
}

/**
 * The JSON-RPC `error` a request the engine sent is answered with when
 * serving it failed with `error`. An error that is no Goodfetch error is a
 * bug in what served it: it is answered `internal`.
 */
export function replyOfError(error: unknown): ErrorReply {
  const failure =
    error instanceof GoodfetchError
      ? error
      : new InternalError(error instanceof Error ? error.message : String(error), {
          code: NO_CODE,
          group: "internal",
          retryable: false,
          cause: error,
        });
  const wireClass = wireClassOfGroup.get(failure.group);
  if (wireClass === undefined) {
    throw new TypeError(`invariant: the catalog gives the group ${failure.group} a wire class`);
  }
  return {
    code: wireClass,
    message: failure.message,
    data: {
      ...failure.details,
      code: failure.code,
      retryable: failure.retryable,
      ...dataOfFields(failure),
    },
  };
}
