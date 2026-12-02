// A Block cause as Collie's package types it (ADRs 0079 and 0095): the
// closed list's values Collie produces, and any other string an engine sends,
// such as Foxhound's `decoy` or a cause a later minor adds, kept as received.
import { BlockedError, type BlockCause } from "@goodfetch/collie";
import { connectOver } from "@goodfetch/collie/testing";
import { goodfetchFailure, playScript, test } from "@goodfetch/test-support";
import { describe, expect, expectTypeOf } from "vitest";

/** The values a generated open type names: its members but the bare string. */
type Named<Open> = Open extends string ? (string extends Open ? never : Open) : never;

describe("a Block cause", { tags: ["hermetic"] }, () => {
  test("names each cause Collie produces", () => {
    expectTypeOf<Named<BlockCause>>().toEqualTypeOf<
      "challenge" | "captcha" | "rate_limit" | "ip_block" | "payment_required" | "consent_required"
    >();
  });

  test("keeps a cause the package does not know as received", () => {
    expectTypeOf<"decoy" | "tarpit">().toExtend<BlockCause>();
  });

  test("preserves an unknown Block cause sent by the Scripted engine at runtime", async () => {
    const played = playScript("run/blocked-unknown-cause.json");
    const collie = await connectOver(played.transport);
    const run = await collie.start();
    const page = await run.newPage();

    const error = await goodfetchFailure(page.goto("https://shop.test/tarpit"));
    await run.finish();
    await collie.close();

    expect(error).toBeInstanceOf(BlockedError);
    expect(error).toMatchObject({
      code: "blocked",
      details: { cause: "tarpit", status: 429 },
    });
    expect(played.done()).toEqual({ kind: "finished" });
  });
});
