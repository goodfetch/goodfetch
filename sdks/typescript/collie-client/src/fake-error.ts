// `fakeError` (ADRs 0069 and 0105): builds a generated GoodfetchError instance
// with its group, retryable flag and typed details for a program's own unit
// tests, with no engine.
import type { ErrorFields, GoodfetchError } from "./goodfetch-error.ts";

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

/** Converts a camelCase identifier into wire snake_case; leaves snake_case intact. */
function camelToSnake(key: string): string {
  return key.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`);
}

/**
 * Converts typed details (camelCase keys, `Date` points in time) into wire
 * format so generated error constructors populate both `details` and
 * `typedDetails` / `retryAfter`.
 */
function detailsToWire(value: unknown): unknown {
  if (value instanceof Date) {
    return value.toISOString();
  }
  if (Array.isArray(value)) {
    return value.map(detailsToWire);
  }
  if (value !== null && typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [key, entry] of Object.entries(value)) {
      if (entry !== undefined) {
        out[camelToSnake(key)] = detailsToWire(entry);
      }
    }
    return out;
  }
  return value;
}

/** Converts a plain details object to a wire-keyed record. */
function detailsRecordToWire(details: object): Readonly<Record<string, unknown>> {
  const out: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(details)) {
    if (entry !== undefined) {
      out[camelToSnake(key)] = detailsToWire(entry);
    }
  }
  return out;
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
    details === undefined ? rest : { ...rest, details: detailsRecordToWire(details) };
  return new ErrorCtor(message ?? ErrorCtor.name, fields);
}
