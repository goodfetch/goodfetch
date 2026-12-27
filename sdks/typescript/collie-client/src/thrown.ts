// A program's own exception, as the errors that wrap it name it (ADRs
// 0079 and 0082): `handler_failed` and `schema_validator_failed` always
// carry the exception's type and message, whatever the program threw.

/** The type and message of what a program's own code threw. */
export interface ThrownException {
  /** An `Error`'s `name`; `null`, or the `typeof` of any other value. */
  readonly type: string;
  /** An `Error`'s `message`, or any other value as a string. */
  readonly message: string;
}

/** The type and message of `thrown`, which may be any value, not only an `Error`. */
export function thrownException(thrown: unknown): ThrownException {
  if (thrown instanceof Error) {
    return { type: thrown.name, message: thrown.message };
  }
  return { type: thrown === null ? "null" : typeof thrown, message: String(thrown) };
}

/**
 * The stack trace of `thrown`, or `""` for non-`Error` values. When
 * `stripHeader` is true, drops V8's leading `Type: message` header line so
 * only stack frames remain (ADRs 0079 and 0109).
 */
export function thrownStack(
  thrown: unknown,
  options?: { readonly stripHeader?: boolean | undefined },
): string {
  const stack = thrown instanceof Error ? (thrown.stack ?? "") : "";
  if (!options?.stripHeader) {
    return stack;
  }
  const { type, message } = thrownException(thrown);
  const header = message === "" ? type : `${type}: ${message}`;
  return stack === header
    ? ""
    : stack.startsWith(`${header}\n`)
      ? stack.slice(header.length + 1)
      : stack;
}
