// Shared plain-object type guard for boundary parsing in `evals/`.

/** Returns true iff `value` is a non-null, non-array plain object record. */
export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
