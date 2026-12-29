// Shared internal helpers for both Products' TypeScript framework adapters
// (ADRs 0011, 0070, 0095 and 0099; specs #608 and #611): canonical JSON value
// conversion, parameter normalization, and structured Goodfetch Error mapping.
import {
  UNREGISTERED_PRIVILEGED_OP_PREFIXES,
  UNREGISTERED_PRIVILEGED_OPS,
  UNREGISTERED_RESTRICTED_NAMESPACES,
  UNREGISTERED_RESTRICTED_SETTING_KEYS,
} from "./generated/model-guard.ts";

/** Readonly JSON value structurally identical to `@goodfetch/collie-client`'s `JSONValue`. */
export type ReadonlyJsonValue =
  | null
  | string
  | number
  | boolean
  | readonly ReadonlyJsonValue[]
  | { readonly [key: string]: ReadonlyJsonValue };

/** Mutable JSON value compatible with Vercel AI SDK `JSONValue` and readonly `JSONValue`. */
export type MutableJsonValue =
  | null
  | string
  | number
  | boolean
  | MutableJsonObject
  | MutableJsonArray;

/** Mutable plain JSON object with {@link MutableJsonValue} entries. */
export type MutableJsonObject = { [key: string]: MutableJsonValue };

/** Mutable JSON array with {@link MutableJsonValue} elements. */
export type MutableJsonArray = MutableJsonValue[];

/** Plain JSON object with {@link MutableJsonValue} entries. */
export type JsonObject = MutableJsonObject;

/** Structural shape of a `@goodfetch/collie-client` `GoodfetchError` instance. */
export interface GoodfetchErrorLike {
  readonly code: string;
  readonly group: string;
  readonly retryable: boolean;
  readonly message: string;
  readonly operation?: string | undefined;
  readonly fix?: string | undefined;
  readonly target?: string | undefined;
  readonly url?: string | undefined;
  readonly observed?: string | undefined;
  readonly limit?: unknown;
  readonly details: Readonly<Record<string, unknown>>;
}

/** Structured Goodfetch Error returned as a tool error to the model. */
export interface ToolError {
  readonly code: string;
  readonly group: string;
  readonly retryable: boolean;
  readonly message: string;
  readonly operation?: string | undefined;
  readonly fix?: string | undefined;
  readonly target?: string | undefined;
  readonly url?: string | undefined;
  readonly observed?: string | undefined;
  readonly limit?: MutableJsonValue | undefined;
  readonly details?: Readonly<Record<string, MutableJsonValue>> | undefined;
}

/** Discriminated tool execution outcome shared across framework adapters. */
export type ToolOutput =
  | { readonly ok: true; readonly result: ReadonlyJsonValue }
  | { readonly ok: false; readonly error: ToolError };

/** Structural subset of an MCP tool specification shared across adapters. */
export interface McpToolSpecLike {
  readonly readOnly: boolean;
  readonly class: string;
  readonly destructive: boolean;
  readonly idempotent: boolean;
  readonly openWorld: boolean;
}

/** Standard tool metadata projected onto AI SDK and LangChain tools. */
export type ToolMetadata = {
  readonly readOnly: boolean;
  readonly operationClass: string;
  readonly destructive: boolean;
  readonly idempotent: boolean;
  readonly openWorld: boolean;
};

/** MCP tool annotations projected onto Mastra tools. */
export type McpAnnotations = {
  readonly readOnlyHint: boolean;
  readonly destructiveHint: boolean;
  readonly idempotentHint: boolean;
  readonly openWorldHint: boolean;
};

/** Standard Schema v1 + Standard JSON Schema wrapper for raw JSON Schema inputs. */
export interface StandardJsonSchema<Value = Readonly<Record<string, ReadonlyJsonValue>>> {
  readonly "~standard": {
    readonly version: 1;
    readonly vendor: "goodfetch";
    readonly validate: (value: unknown) => { readonly value: Value };
    readonly jsonSchema: {
      readonly input: () => Record<string, unknown>;
      readonly output: () => Record<string, unknown>;
    };
  };
}

/** Raw operation invoker called by {@link executeToolCall}. */
export type ToolCallInvoker = (
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  options: {
    readonly signal?: AbortSignal | undefined;
    readonly form?: "tool" | undefined;
  },
) => Promise<ReadonlyJsonValue>;

/** Optional SDK runtime hook that dispatches a call marked `acting_for_model: true`. */
export type ModelCallHook = (
  connection: object,
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  options: {
    readonly signal?: AbortSignal | undefined;
    readonly form?: "tool" | undefined;
  },
) => Promise<ReadonlyJsonValue> | undefined;

function matchedRestrictedSettingKey(key: string): string | undefined {
  if (UNREGISTERED_RESTRICTED_SETTING_KEYS.has(key)) {
    return key;
  }
  let dot = key.indexOf(".");
  while (dot !== -1) {
    const prefix = key.slice(0, dot);
    if (UNREGISTERED_RESTRICTED_SETTING_KEYS.has(prefix)) {
      return prefix;
    }
    dot = key.indexOf(".", dot + 1);
  }
  return undefined;
}

function findRestrictedSetting(value: unknown, prefix = ""): string | undefined {
  if (!isRecord(value)) {
    return undefined;
  }
  for (const key of Object.keys(value)) {
    const full = prefix === "" ? key : `${prefix}.${key}`;
    const matched = matchedRestrictedSettingKey(full);
    if (matched !== undefined) {
      return matched;
    }
    const nested = value[key];
    if (isRecord(nested)) {
      const found = findRestrictedSetting(nested, full);
      if (found !== undefined) {
        return found;
      }
    } else if (UNREGISTERED_RESTRICTED_NAMESPACES.has(full)) {
      return full;
    }
  }
  return undefined;
}

function findRestrictedSettingInLabels(labels: unknown): string | undefined {
  if (Array.isArray(labels)) {
    for (const entry of labels) {
      if (isRecord(entry)) {
        const found = findRestrictedSetting(entry["settings"]);
        if (found !== undefined) {
          return found;
        }
      }
    }
    return undefined;
  }
  if (isRecord(labels)) {
    for (const entry of Object.values(labels)) {
      if (isRecord(entry)) {
        const found = findRestrictedSetting(entry["settings"]);
        if (found !== undefined) {
          return found;
        }
      }
    }
  }
  return undefined;
}

function findRestrictedSettingInParams(
  params: Readonly<Record<string, unknown>>,
): string | undefined {
  const direct = findRestrictedSetting(params["settings"]);
  if (direct !== undefined) {
    return direct;
  }
  const recipe = params["recipe"];
  if (isRecord(recipe)) {
    const fromRecipe = findRestrictedSetting(recipe["settings"]);
    if (fromRecipe !== undefined) {
      return fromRecipe;
    }
  }
  const declaration = params["declaration"];
  if (isRecord(declaration)) {
    const fromDecl = findRestrictedSetting(declaration["settings"]);
    if (fromDecl !== undefined) {
      return fromDecl;
    }
    const fromDeclLabels = findRestrictedSettingInLabels(declaration["labels"]);
    if (fromDeclLabels !== undefined) {
      return fromDeclLabels;
    }
  }
  const fromLabels = findRestrictedSettingInLabels(params["labels"]);
  if (fromLabels !== undefined) {
    return fromLabels;
  }
  const definition = params["definition"];
  if (isRecord(definition)) {
    const fromDef = findRestrictedSetting(definition["settings"]);
    if (fromDef !== undefined) {
      return fromDef;
    }
    const target = definition["target"];
    if (isRecord(target)) {
      const fromTarget = findRestrictedSetting(target["settings"]);
      if (fromTarget !== undefined) {
        return fromTarget;
      }
      const runParams = target["run"];
      if (isRecord(runParams)) {
        return findRestrictedSettingInParams(runParams);
      }
    }
  }
  return undefined;
}

function nestedScheduledRunParams(
  params: Readonly<Record<string, unknown>>,
): Readonly<Record<string, unknown>> | undefined {
  const definition = params["definition"];
  if (!isRecord(definition)) {
    return undefined;
  }
  const target = definition["target"];
  if (!isRecord(target)) {
    return undefined;
  }
  const runParams = target["run"];
  return isRecord(runParams) ? runParams : undefined;
}

/**
 * Local fail-closed refusal raised when a model tool call targets a custom
 * connection that cannot guarantee per-call `acting_for_model` separation
 * (ADR 0092).
 */
export class UnregisteredModelCallError extends Error {
  readonly toolError: ToolError;

  constructor(toolError: ToolError) {
    super(toolError.message);
    this.name = "UnregisteredModelCallError";
    this.toolError = toolError;
  }
}

/**
 * Returns a structured {@link ToolError} when `operation` / `params` cannot be
 * safely dispatched over an unregistered custom connection lacking per-call
 * `acting_for_model` enforcement; returns `undefined` for safe non-privileged calls.
 */
export function checkUnregisteredModelCall(
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
): ToolError | undefined {
  if (Object.hasOwn(params, "_meta")) {
    return {
      code: "invalid_params",
      group: "program",
      retryable: false,
      operation,
      message: `${operation}: \`_meta\` is the call's envelope, which the SDK writes`,
      fix: "Leave `_meta` out of its params.",
    };
  }
  if (
    UNREGISTERED_PRIVILEGED_OPS.has(operation) ||
    UNREGISTERED_PRIVILEGED_OP_PREFIXES.some((prefix) => operation.startsWith(prefix))
  ) {
    return {
      code: "person_required",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: requires a person and cannot run through a model adapter on an unverified custom Connection`,
      fix: "Use a Goodfetch SDK Connection or run this operation directly as a person.",
    };
  }
  const scheduledRun = nestedScheduledRunParams(params);
  if (
    (params["project"] !== undefined && params["project"] !== null) ||
    (scheduledRun !== undefined &&
      scheduledRun["project"] !== undefined &&
      scheduledRun["project"] !== null)
  ) {
    return {
      code: "setting_locked",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: a model call on a custom Connection without per-call caller separation cannot pass \`project\` configuration`,
      fix: "Pass a Goodfetch SDK Connection (`Collie` or `Foxhound`) or configure project settings outside model tool arguments.",
    };
  }
  if (
    (params["accept_plugin_change"] !== undefined && params["accept_plugin_change"] !== null) ||
    (scheduledRun !== undefined &&
      scheduledRun["accept_plugin_change"] !== undefined &&
      scheduledRun["accept_plugin_change"] !== null)
  ) {
    return {
      code: "person_required",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: a model call cannot grant \`accept_plugin_change\``,
      fix: "Approve plugin changes directly from trusted program code or as a person.",
    };
  }
  if (
    operation === "run.new_session" &&
    params["source"] !== undefined &&
    params["source"] !== null
  ) {
    return {
      code: "person_required",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: a model call on a custom Connection without per-call caller separation cannot open a Session with \`source\``,
      fix: "Use a Goodfetch SDK Connection (`Collie` or `Foxhound`) so login-source approval is enforced, or configure the Session source in trusted program code.",
    };
  }
  if (params["force"] === true) {
    return {
      code: "setting_locked",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: a model call on a custom Connection without per-call caller separation cannot set \`force: true\``,
      fix: "Use a Goodfetch SDK Connection (`Collie` or `Foxhound`), or leave `force` out of the call unless trusted layers enable `action.force`.",
      details: { key: "action.force" },
    };
  }
  const restricted = findRestrictedSettingInParams(params);
  if (restricted !== undefined) {
    return {
      code: "setting_locked",
      group: "refused",
      retryable: false,
      operation,
      message: `${operation}: a model call on a custom Connection without per-call caller separation cannot set \`${restricted}\``,
      fix: "Use a Goodfetch SDK Connection (`Collie` or `Foxhound`) and configure privileged settings on the trusted Connection or in configuration.",
      details: { key: restricted },
    };
  }
  return undefined;
}

/**
 * Throws {@link UnregisteredModelCallError} when `operation`/`params` require
 * per-call model authority on an unregistered custom connection.
 */
export function assertUnregisteredModelCallSafe(
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
): void {
  const refused = checkUnregisteredModelCall(operation, params);
  if (refused !== undefined) {
    throw new UnregisteredModelCallError(refused);
  }
}

/**
 * Invokes `operation` through the SDK's trusted model-acting seam when
 * `connection` is a registered Goodfetch Connection, else enforces local
 * fail-closed checks before falling back to `connection.call`.
 */
export function invokeModelToolConnection(
  connection: { readonly call: ToolCallInvoker },
  tryInvokeAsModel: ModelCallHook,
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  options: { readonly signal?: AbortSignal | undefined; readonly form?: "tool" | undefined },
): Promise<ReadonlyJsonValue> {
  const modelCall = tryInvokeAsModel(connection, operation, params, options);
  if (modelCall !== undefined) {
    return modelCall;
  }
  assertUnregisteredModelCallSafe(operation, params);
  return connection.call(operation, params, options);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Projects canonical MCP tool metadata fields for AI SDK and LangChain. */
export function toolMetadataOf(spec: McpToolSpecLike): ToolMetadata {
  return {
    readOnly: spec.readOnly,
    operationClass: spec.class,
    destructive: spec.destructive,
    idempotent: spec.idempotent,
    openWorld: spec.openWorld,
  };
}

/** Projects canonical MCP annotation hints for Mastra tools. */
export function mcpAnnotationsOf(spec: McpToolSpecLike): McpAnnotations {
  return {
    readOnlyHint: spec.readOnly,
    destructiveHint: spec.destructive,
    idempotentHint: spec.idempotent,
    openWorldHint: spec.openWorld,
  };
}

/** Wraps a raw JSON Schema object as a Standard Schema v1 + Standard JSON Schema object. */
export function standardJsonSchema(schema: Readonly<Record<string, unknown>>): StandardJsonSchema {
  const copy = (): Record<string, unknown> => ({ ...schema });
  return {
    "~standard": {
      version: 1,
      vendor: "goodfetch",
      validate: (value: unknown) => ({ value: toRawParams(value) }),
      jsonSchema: {
        input: copy,
        output: copy,
      },
    },
  };
}

/**
 * Executes one catalog tool call in `"tool"` form, mapping Goodfetch errors
 * onto structured `{ ok: false, error }` outputs while rethrowing unexpected
 * errors.
 */
export async function executeToolCall(
  invoke: ToolCallInvoker,
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  isError: (error: unknown) => error is GoodfetchErrorLike,
  options: { readonly signal?: AbortSignal | undefined } = {},
): Promise<ToolOutput> {
  try {
    const result = await invoke(operation, params, {
      signal: options.signal,
      form: "tool",
    });
    return { ok: true, result };
  } catch (error) {
    if (error instanceof UnregisteredModelCallError) {
      return { ok: false, error: error.toolError };
    }
    if (isError(error)) {
      return { ok: false, error: toToolError(error, operation) };
    }
    throw error;
  }
}

/** Recursively converts an arbitrary runtime value into a plain {@link MutableJsonValue}. */
export function toJsonValue(value: unknown): MutableJsonValue {
  if (
    value === null ||
    typeof value === "string" ||
    typeof value === "number" ||
    typeof value === "boolean"
  ) {
    return value;
  }
  if (value instanceof Date) {
    return value.toJSON();
  }
  if (Array.isArray(value)) {
    const out: MutableJsonArray = [];
    for (let i = 0; i < value.length; i += 1) {
      out.push(toJsonValue(value[i]));
    }
    return out;
  }
  if (isRecord(value)) {
    return toJsonObject(value);
  }
  return typeof value === "bigint" ? value.toString() : "";
}

/** Converts a record into a {@link JsonObject}, dropping `undefined` entries in one pass. */
export function toJsonObject(record: Readonly<Record<string, unknown>>): JsonObject {
  const out: JsonObject = {};
  for (const key in record) {
    if (!Object.hasOwn(record, key)) {
      continue;
    }
    const entry = record[key];
    if (entry !== undefined) {
      out[key] = toJsonValue(entry);
    }
  }
  return out;
}

/** Normalizes untrusted framework tool arguments into a readonly JSON object. */
export function toRawParams(input: unknown): Readonly<Record<string, ReadonlyJsonValue>> {
  if (!isRecord(input)) {
    return {};
  }
  return toJsonObject(input);
}

/** Maps a Goodfetch Error onto a structured {@link ToolError}. */
export function toToolError(error: GoodfetchErrorLike, fallbackOperation: string): ToolError {
  const details = Object.keys(error.details).length > 0 ? toJsonObject(error.details) : undefined;
  return {
    code: error.code,
    group: error.group,
    retryable: error.retryable,
    message: error.message,
    operation: error.operation ?? fallbackOperation,
    ...(error.fix === undefined ? {} : { fix: error.fix }),
    ...(error.target === undefined ? {} : { target: error.target }),
    ...(error.url === undefined ? {} : { url: error.url }),
    ...(error.observed === undefined ? {} : { observed: error.observed }),
    ...(error.limit === undefined ? {} : { limit: toJsonValue(error.limit) }),
    ...(details === undefined ? {} : { details }),
  };
}

/** Serializes a {@link ToolError} to a plain {@link JsonObject}. */
export function errorToJsonObject(error: ToolError): JsonObject {
  const out: JsonObject = {
    code: error.code,
    group: error.group,
    retryable: error.retryable,
    message: error.message,
  };
  if (error.operation !== undefined) {
    out["operation"] = error.operation;
  }
  if (error.fix !== undefined) {
    out["fix"] = error.fix;
  }
  if (error.target !== undefined) {
    out["target"] = error.target;
  }
  if (error.url !== undefined) {
    out["url"] = error.url;
  }
  if (error.observed !== undefined) {
    out["observed"] = error.observed;
  }
  if (error.limit !== undefined) {
    out["limit"] = toJsonValue(error.limit);
  }
  if (error.details !== undefined) {
    out["details"] = toJsonValue(error.details);
  }
  return out;
}
