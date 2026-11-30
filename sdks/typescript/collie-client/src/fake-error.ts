// `fakeError` (ADRs 0069 and 0105): builds a generated GoodfetchError instance
// with its group, retryable flag and typed details for a program's own unit
// tests, with no engine.
import { isRecord } from "./framing.ts";
import {
  detailsWireOf,
  type ErrorClass,
  type ErrorFields,
  type GoodfetchError,
} from "./goodfetch-error.ts";
import { toWireJson } from "./wire.ts";

/** The typed details property of error class `E`, or a plain object when it has none. */
type TypedDetailsOf<E> = E extends { readonly typedDetails: infer D }
  ? Exclude<D, undefined>
  : Readonly<Record<string, unknown>>;

/** Options accepted by `fakeError(ErrorClass, options)` (ADR 0105). */
export interface FakeErrorOptions<
  Details extends object = Readonly<Record<string, unknown>>,
> extends Omit<ErrorFields, "details"> {
  /** Human-readable error message; defaults to the error class name. */
  readonly message?: string | undefined;
  /** Typed details for this error class (camelCase or wire snake_case). */
  readonly details?: Details | Readonly<Record<string, unknown>> | undefined;
}

/** Copies own defined properties without renaming keys (preserving user-data maps). */
function copyDefined(details: object): Readonly<Record<string, unknown>> {
  const out: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(details)) {
    if (entry !== undefined) {
      Object.defineProperty(out, key, {
        value: entry,
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
  }
  return out;
}

/**
 * Converts typed details into wire format using the error class's generated
 * wire-table mapping so initialisms (`browserURL` -> `browser_url`) and points
 * in time (`Date` -> RFC 3339) convert accurately while user-data map keys
 * stay untouched (ADR 0099).
 */
function detailsRecordToWire(
  ErrorCtor: ErrorClass,
  details: object,
): Readonly<Record<string, unknown>> {
  const wire = detailsWireOf(ErrorCtor);
  if (wire === undefined) {
    return copyDefined(details);
  }
  const converted = toWireJson(details, wire.path, wire.types);
  return isRecord(converted) ? converted : copyDefined(details);
}

/**
 * Builds a fake instance of a generated GoodfetchError subclass for a program's
 * own unit tests, with its group, retryable flag and typed details, and no
 * engine (ADRs 0069 and 0105).
 */
export function fakeError<E extends GoodfetchError>(
  ErrorCtor: new (message: string, fields?: ErrorFields) => E,
  options: FakeErrorOptions<TypedDetailsOf<E>> = {},
): E {
  const { message, details, ...rest } = options;
  const fields: ErrorFields =
    details === undefined ? rest : { ...rest, details: detailsRecordToWire(ErrorCtor, details) };
  return new ErrorCtor(message ?? ErrorCtor.name, fields);
}
