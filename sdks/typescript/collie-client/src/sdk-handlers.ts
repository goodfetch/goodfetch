// SDK handlers (ADRs 0033, 0104 and 0132): serves incoming Plugin-kind
// requests from the engine to the program's registered handlers, keeping a
// `GoodfetchError`'s code, wrapping any other exception in the kind's
// `<kind>_handler_failed` with its type, message and stack, cancelling on
// `$/cancel`, and making the request's `_meta` Trace context current around
// the handler's code.
import type { Served } from "./client-connection.ts";
import type { ErrorClasses } from "./errors.ts";
import { isRecord } from "./framing.ts";
import {
  GoodfetchError,
  ProgramError,
  SDK_HANDLER_SPECS,
  UnavailableError,
  type CallOptions,
  type SdkHandlerOptions,
  type SdkHandlerSpec,
} from "./generated/index.ts";
import { thrownException } from "./thrown.ts";
import { extractTraceContext, type TraceContextRunner } from "./trace-context.ts";
import { fromWire, toWire, type WireTypes } from "./wire.ts";

type GenericHandler = (request: unknown, options: CallOptions) => unknown;

function readHandlerMap(
  options: object,
  optionName: string,
): Readonly<Record<string, GenericHandler>> | undefined {
  const value: unknown = Reflect.get(options, optionName);
  if (!isRecord(value)) {
    return undefined;
  }
  const entries = Object.entries(value).filter(
    (entry): entry is [string, GenericHandler] => typeof entry[1] === "function",
  );
  if (entries.length === 0) {
    return undefined;
  }
  return Object.fromEntries(entries);
}

/** Extracts only the generated SDK handler option maps from a connect options bag. */
export function pickSdkHandlers(
  options: SdkHandlerOptions,
  specs: readonly SdkHandlerSpec[] = SDK_HANDLER_SPECS,
): Readonly<Record<string, Readonly<Record<string, GenericHandler>>>> {
  const picked: Record<string, Readonly<Record<string, GenericHandler>>> = {};
  for (const spec of specs) {
    const map = readHandlerMap(options, spec.option);
    if (map !== undefined) {
      picked[spec.option] = map;
    }
  }
  return picked;
}

/** Whether any SDK handler map in `options` declares at least one handler. */
export function hasSdkHandlers(
  options: SdkHandlerOptions,
  specs: readonly SdkHandlerSpec[] = SDK_HANDLER_SPECS,
): boolean {
  return firstSdkHandlerSpec(options, specs) !== undefined;
}

/** The first Plugin kind spec whose handler map in `options` declares at least one handler. */
export function firstSdkHandlerSpec(
  options: SdkHandlerOptions,
  specs: readonly SdkHandlerSpec[] = SDK_HANDLER_SPECS,
): SdkHandlerSpec | undefined {
  return specs.find((spec) => readHandlerMap(options, spec.option) !== undefined);
}

/** The `hello.handlers` map declaring registered SDK handler names by kind. */
export function declaredHandlers(
  options: SdkHandlerOptions,
  specs: readonly SdkHandlerSpec[] = SDK_HANDLER_SPECS,
  extraHandlers?: Readonly<Record<string, readonly string[]>>,
): Readonly<Record<string, string[]>> | undefined {
  const declared: Record<string, string[]> = {};
  for (const spec of specs) {
    const map = readHandlerMap(options, spec.option);
    if (map !== undefined) {
      const names = Object.keys(map);
      if (names.length > 0) {
        declared[spec.kind] = names;
      }
    }
  }
  if (extraHandlers !== undefined) {
    for (const [kind, names] of Object.entries(extraHandlers)) {
      if (names.length > 0) {
        declared[kind] = [...names];
      }
    }
  }
  return Object.keys(declared).length === 0 ? undefined : declared;
}

/**
 * Builds one `Served` dispatcher per registered Plugin kind in `options`,
 * keyed by the kind's wire method (ADR 0104).
 */
export function serveSdkHandlers(
  options: SdkHandlerOptions,
  errorClasses: ErrorClasses,
  runner: () => TraceContextRunner,
  wireTypes: WireTypes,
  specs: readonly SdkHandlerSpec[] = SDK_HANDLER_SPECS,
): ReadonlyMap<string, Served> {
  const served = new Map<string, Served>();
  for (const spec of specs) {
    const registered = readHandlerMap(options, spec.option);
    if (registered !== undefined) {
      served.set(spec.wireMethod, serveKind(spec, registered, errorClasses, runner, wireTypes));
    }
  }
  return served;
}

function unavailableDetails(
  kind: string,
  handlerName: string,
  fields: Record<string, unknown>,
): Record<string, unknown> {
  switch (kind) {
    case "extract":
      return { extractor: handlerName };
    case "notification":
      return { channel: handlerName };
    case "secret":
      return {
        placeholder: "",
        reference: typeof fields["reference"] === "string" ? fields["reference"] : "",
        provider: handlerName,
        failure: "provider_failed",
        fix: `Register a \`secret\` SDK handler named \`${handlerName}\` on connect().`,
      };
    case "proxy":
      return {
        provider: handlerName,
        proxy: "",
        failure: "unrecognized",
      };
    case "browser":
      return { backend: handlerName };
    case "model":
      return { reason: "unreachable" };
    case "decision":
    case "search":
      return { provider: handlerName };
    case "challenge":
      return { solver: handlerName };
    case "code":
      return { source: handlerName };
    default:
      return { handler: handlerName };
  }
}

function serveKind(
  spec: SdkHandlerSpec,
  registered: Readonly<Record<string, GenericHandler>>,
  errorClasses: ErrorClasses,
  runner: () => TraceContextRunner,
  wireTypes: WireTypes,
): Served {
  return async (rawParams: unknown, signal: AbortSignal): Promise<unknown> => {
    const meta = extractTraceContext(rawParams);
    const fields = isRecord(rawParams) ? rawParams : {};
    const handlerName = typeof fields["handler"] === "string" ? fields["handler"] : "";
    const handler = Object.hasOwn(registered, handlerName) ? registered[handlerName] : undefined;
    if (handler === undefined) {
      const UnavailableClass = errorClasses[spec.unavailableCode];
      const message = `no \`${spec.kind}\` SDK handler named \`${handlerName}\` is registered on this Connection`;
      const details = unavailableDetails(spec.kind, handlerName, fields);
      if (UnavailableClass !== undefined) {
        throw new UnavailableClass(message, { details });
      }
      throw new UnavailableError(message, {
        code: spec.unavailableCode,
        group: "unavailable",
        retryable: true,
        details,
      });
    }
    const cleanWire: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(fields)) {
      if (key !== "_meta" && key !== "handler") {
        cleanWire[key] = value;
      }
    }
    const decodedParams = fromWire(cleanWire, { type: spec.paramsType }, wireTypes);
    const result = await runner()(meta, async () => {
      try {
        return await handler(decodedParams, { signal });
      } catch (error) {
        if (error instanceof GoodfetchError) {
          throw error;
        }
        const thrown = thrownException(error);
        const stack = error instanceof Error ? (error.stack ?? "") : "";
        const details: Record<string, unknown> = {
          handler: handlerName,
          exception_type: thrown.type,
          exception_message: thrown.message,
          exception_stack: stack,
        };
        if (spec.kind === "extract") {
          details["extractor"] = handlerName;
          details["url"] = typeof fields["url"] === "string" ? fields["url"] : "";
        } else if (spec.kind === "notification") {
          details["channel"] = handlerName;
          details["event_id"] = typeof fields["event_id"] === "string" ? fields["event_id"] : "";
        }
        const FailedClass = errorClasses[spec.handlerFailedCode];
        const message = `\`${spec.kind}\` SDK handler \`${handlerName}\` failed with ${thrown.type}: ${thrown.message}`;
        if (FailedClass !== undefined) {
          throw new FailedClass(message, { details, cause: error });
        }
        throw new ProgramError(message, {
          code: spec.handlerFailedCode,
          group: "program",
          retryable: false,
          details,
          cause: error,
        });
      }
    });
    if (spec.voidMeansDelivered && result === undefined) {
      return { delivered: true };
    }
    return toWire(result, { type: spec.resultType }, wireTypes);
  };
}
