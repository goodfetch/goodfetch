// Shared internal helpers for both Products' TypeScript framework adapters
// (ADRs 0011, 0070, 0095 and 0099; specs #608 and #611): canonical JSON value
// conversion, parameter normalization, and structured Goodfetch Error mapping.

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
