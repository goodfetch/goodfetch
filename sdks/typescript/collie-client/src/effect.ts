// Declared Effects (ADR 0106): `run.effect(key, body, options)` wraps a block
// that changes the world outside, keeping its JSON output in the Run's Effect
// journal under `key`. On a restart under the same Run ID, the journal returns
// that output instead of running the body again. A body that sent something
// and did not return leaves the Effect uncertain (`effect_uncertain`) until a
// person reconciles it, unless declared `repeatable`.
import type { Caller } from "./caller.ts";
import {
  CallCancelledError,
  EffectOutputInvalidError,
  EffectUncertainError,
  collieOperations,
  type CollieOperationTypes,
  type EffectCloseParams,
  type EffectClosed,
  type PointInTime,
  type UncertainEffect,
} from "./generated/index.ts";
import { collieWire } from "./generated/wire.ts";
import { isRecord } from "./framing.ts";
import { isGoodfetchError, runtimeMessage } from "./goodfetch-error.ts";
import { nonJSON } from "./json.ts";
import { warnEntry } from "./markers.ts";
import { toWire } from "./wire.ts";

/** Context passed to a declared Effect's body (ADR 0106). */
export interface Effect {
  /** The Effect key the program chose. */
  readonly key: string;
  /**
   * An opaque key, the same on every attempt and resume of this Effect on any
   * machine and different in every Run and install, for the body to send as a
   * site's `Idempotency-Key` header.
   */
  readonly idempotencyKey: string;
}

/** Options for `run.effect(key, body, options)` (ADR 0106). */
export interface EffectOptions {
  /**
   * Whether the body is safe to run again: a body that sent something and did
   * not return then propagates its original error and runs again at its next
   * declaration instead of leaving the Effect uncertain. `false` by default.
   */
  readonly repeatable?: boolean | undefined;
}

/**
 * What a declared Effect answered (ADR 0106), narrowed on `source`:
 * - `performed`: the body ran now, with its `output` and `performedAt`;
 * - `journal`: the Effect journal already held it, with its `output` and `performedAt`;
 * - `reconciled`: a person answered "it happened", with `reconciledBy` and `reconciledAt`;
 * - `unknown`: a source a newer engine sent that this SDK does not know (ADR 0079).
 */
export type EffectResult<T> =
  | { readonly source: "performed"; readonly output: T; readonly performedAt: PointInTime }
  | { readonly source: "journal"; readonly output: T; readonly performedAt: PointInTime }
  | {
      readonly source: "reconciled";
      readonly reconciledBy: string;
      readonly reconciledAt: PointInTime;
    }
  | {
      readonly source: "unknown";
      readonly rawSource: string;
      readonly raw: Readonly<Record<string, unknown>>;
    };

/** Whether `error` is a cancellation or attempt end whose original must propagate unchanged. */
function isCutShort(error: unknown): boolean {
  if (error instanceof CallCancelledError) {
    return true;
  }
  if (
    isGoodfetchError(error) &&
    (error.code === "call_cancelled" || error.code === "attempt_ended")
  ) {
    return true;
  }
  if (error instanceof Error && error.name === "AbortError") {
    return true;
  }
  return false;
}

function uncertainError(effect: UncertainEffect, cause: unknown): EffectUncertainError {
  const wired = toWire(effect, { type: "UncertainEffect" }, collieWire.types);
  const details = isRecord(wired) ? wired : {};
  const key = effect.key ?? "";
  const message = runtimeMessage(
    `The Effect ${JSON.stringify(key)} may or may not have happened (${effect.reason}): it is never run again until a person reconciles it.`,
  );
  return new EffectUncertainError(message, { details, cause });
}

function outputInvalidError(key: string, problem: string): EffectOutputInvalidError {
  return new EffectOutputInvalidError(
    runtimeMessage(
      `The body of the Effect ${JSON.stringify(key)} returned a value the Effect journal cannot keep: ${problem}`,
    ),
    { details: { key, problem } },
  );
}

/** Runs `effect.open`, the body when told to perform, and `effect.close`. */
export async function runEffect<T>(
  calls: Caller<CollieOperationTypes>,
  runId: string,
  key: string,
  body: (effect: Effect) => Promise<T> | T,
  options: EffectOptions = {},
): Promise<EffectResult<T>> {
  warnEntry(collieOperations, "effect.open");
  warnEntry(collieOperations, "effect.close");

  const opened = await calls.call(
    "effect.open",
    {
      runId,
      key,
      repeatable: options.repeatable ?? false,
    },
    {},
  );

  if (opened.answer === "journal") {
    return {
      source: "journal",
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- journal output is the JSON value the Effect's body returned for T (ADR 0106).
      output: opened.output as T,
      performedAt: opened.performedAt,
    };
  }
  if (opened.answer === "reconciled") {
    return {
      source: "reconciled",
      reconciledBy: opened.reconciledBy,
      reconciledAt: opened.reconciledAt,
    };
  }
  if (opened.answer !== "perform") {
    const unknownOpened: unknown = opened;
    const raw: Readonly<Record<string, unknown>> = isRecord(unknownOpened) ? unknownOpened : {};
    const rawSource = typeof raw["answer"] === "string" ? raw["answer"] : "";
    return {
      source: "unknown",
      rawSource,
      raw,
    };
  }

  const { entry, idempotencyKey } = opened;
  const effect: Effect = { key, idempotencyKey };

  let value: T;
  try {
    value = await body(effect);
  } catch (error) {
    const cutShort = isCutShort(error);
    let closed: EffectClosed;
    try {
      closed = await calls.call(
        "effect.close",
        {
          runId,
          entry,
          outcome: cutShort ? { ended: "cut_short" } : { ended: "threw" },
        },
        {},
      );
    } catch (closeError) {
      if (cutShort) {
        throw error;
      }
      throw closeError;
    }
    if (cutShort) {
      throw error;
    }
    if (closed.judged === "uncertain") {
      throw uncertainError(closed.effect, error);
    }
    throw error;
  }

  if (value !== undefined) {
    const bad = nonJSON(value);
    if (bad !== undefined) {
      const problem = `${bad.found} at ${bad.path || "/"}`;
      const outputError = outputInvalidError(key, problem);
      const closed = await calls.call(
        "effect.close",
        {
          runId,
          entry,
          outcome: { ended: "threw" },
        },
        {},
      );
      if (closed.judged === "uncertain") {
        throw uncertainError(closed.effect, outputError);
      }
      throw outputError;
    }
  }

  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- nonJSON(value) verified value is JSON; generated EffectOutcome types serde_json::Value as an object.
  const outcome = (
    value === undefined ? { ended: "returned" } : { ended: "returned", output: value }
  ) as EffectCloseParams["outcome"];
  const closed = await calls.call(
    "effect.close",
    {
      runId,
      entry,
      outcome,
    },
    {},
  );
  if (closed.judged === "done") {
    return {
      source: "performed",
      output: value,
      performedAt: closed.performedAt,
    };
  }
  if (closed.judged === "uncertain") {
    const cause =
      closed.cause === "effect_output_invalid"
        ? outputInvalidError(key, "output exceeded `effect.output.max_size`")
        : closed.cause;
    throw uncertainError(closed.effect, cause);
  }
  throw outputInvalidError(key, "the engine dropped the Effect entry");
}
