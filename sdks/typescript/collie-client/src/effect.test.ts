// Unit tests for `runEffect`: unknown `source` from a newer engine (ADR 0079)
// and non-JSON output rejection (ADR 0106).
import { describe, expect, it } from "vitest";
import type { Caller } from "./caller.ts";
import { runEffect } from "./effect.ts";
import { EffectOutputInvalidError, EffectUncertainError } from "./generated/errors.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";

function fakeCaller(handler: (method: string) => Promise<unknown>): Caller<CollieOperationTypes> {
  return {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- unit-test stub returning scripted replies for effect.open/effect.close.
    call: handler as Caller<CollieOperationTypes>["call"],
  };
}

describe("runEffect unit edge cases", () => {
  it("preserves an unknown source from a newer engine without throwing", async () => {
    const calls = fakeCaller(async () => ({ answer: "external_vault", vault: "v1" }));

    const result = await runEffect(calls, "run-1", "k-1", async () => "never");
    expect(result).toEqual({
      source: "unknown",
      rawSource: "external_vault",
      raw: { answer: "external_vault", vault: "v1" },
    });
  });

  it("raises EffectOutputInvalidError for non-JSON output when nothing was sent", async () => {
    const sent: string[] = [];
    const calls = fakeCaller(async (method) => {
      sent.push(method);
      if (method === "effect.open") {
        return { answer: "perform", entry: "eff-1", idempotencyKey: "idem-1" };
      }
      return { judged: "dropped", sent: false };
    });

    await expect(
      runEffect(calls, "run-1", "k-nonjson", async () => ({ bad: Number.NaN })),
    ).rejects.toBeInstanceOf(EffectOutputInvalidError);
    expect(sent).toEqual(["effect.open", "effect.close"]);
  });

  it("raises EffectUncertainError with EffectOutputInvalidError cause for non-JSON output after a send", async () => {
    const calls = fakeCaller(async (method) => {
      if (method === "effect.open") {
        return { answer: "perform", entry: "eff-2", idempotencyKey: "idem-2" };
      }
      return {
        judged: "uncertain",
        effect: {
          entry: "eff-2",
          key: "k-nonjson-sent",
          request: null,
          reason: "failed_after_send",
          since: new Date("2026-11-28T12:00:00Z"),
        },
      };
    });

    const caught = await runEffect(calls, "run-1", "k-nonjson-sent", async () => ({
      bad: Number.POSITIVE_INFINITY,
    })).catch((error: unknown) => error);
    expect(caught).toBeInstanceOf(EffectUncertainError);
    expect(caught).toHaveProperty("cause", expect.any(EffectOutputInvalidError));
  });
});
