import { describe, expect, onTestFinished, test } from "vitest";
import { SchemaValidatorFailedError, type TypedSchema } from "@goodfetch/collie-client";
import { isLocalValidationError } from "@goodfetch/collie-client/runtime";
import {
  playedEngine,
  type PlayedEngine,
} from "../../collie-client/tests/helpers/played-engine.ts";
import { answerFoxhoundHello } from "../tests/helpers/fake-engine.ts";
import { Crawl, checkRecords, parseStagedRecord, readPayload, seed } from "./crawl.ts";
import { connectOver } from "./foxhound.ts";
import { CrawlSelection } from "./selection.ts";

async function openFoxhoundPlayed(): Promise<{
  readonly foxhound: Awaited<ReturnType<typeof connectOver>>;
  readonly engine: PlayedEngine;
}> {
  const engine = playedEngine();
  const opening = connectOver(engine.transport);
  await answerFoxhoundHello(engine);
  const foxhound = await opening;
  onTestFinished(async () => {
    engine.end();
    await foxhound.close().catch(() => undefined);
  });
  return { foxhound, engine };
}

describe("CrawlSelection (#4832)", () => {
  test("reviews distinct planned Run IDs, rejects stale reviews unsent, and preserves detached on crawl.start", async () => {
    const { foxhound, engine } = await openFoxhoundPlayed();

    const selection = new CrawlSelection();
    const p0 = selection.add({
      crawl: {
        extraction: {
          formats: { markdown: true },
        },
      },
      seeds: [{ url: "https://example.test/a", label: "page" }],
      detached: true,
      tags: ["nightly"],
      sessionName: "crawl-a",
      credentials: { token: "tok-a" },
      effectApprovals: ["sink-write"],
    });
    const staleReview = selection.review();
    selection.setSessionName(p0, "crawl-a-v2");

    await expect(selection.start(staleReview, foxhound)).rejects.toMatchObject({
      code: "invalid_params",
    });
    expect(engine.written).toMatchObject([{ method: "hello" }]);

    const review = selection.review();
    const plannedId = review.planned[0]?.runId ?? "";
    expect(plannedId).toMatch(/^[0-9a-hjkmnp-tv-z]{26}$/);

    const starting = selection.start(review, foxhound);
    const req = await engine.next();
    expect(req).toMatchObject({
      method: "crawl.start",
      params: { run_id: plannedId, detached: true, tags: ["nightly"] },
    });
    engine.send({
      id: req["id"],
      result: {
        run_id: plannedId,
        lifecycle: "running",
        started_at: "2026-12-01T09:00:00Z",
        started_as: "new",
        needs: "foxhound",
      },
    });

    const outcomes = await starting;
    expect(outcomes).toHaveLength(1);
    expect(outcomes[0]).toMatchObject({ kind: "started", position: p0, runId: plannedId });
  });

  test("Foxhound pre-send validation errors carry local-validation marker and classify as unsent(invalidInput)", async () => {
    const { foxhound, engine } = await openFoxhoundPlayed();
    const selection = new CrawlSelection();
    const unhandled = new Crawl();
    unhandled.label("unhandled");
    const handled = new Crawl();
    handled.handle(handled.label("ok"), () => undefined);
    selection.add({
      crawl: unhandled,
      seeds: [{ url: "https://example.test/", label: "unhandled" }],
    });
    selection.add({
      crawl: handled,
      seeds: [{ url: "https://example.test/", label: "missing" }],
    });
    selection.add({
      crawl: handled,
      seeds: [{ url: "https://example.test/", label: "ok" }],
      workers: 2,
    });

    const outcomes = await selection.start(selection.review(), foxhound);

    const invalid = { kind: "unsent", reason: { kind: "invalidInput" } };
    expect(outcomes).toMatchObject([
      { ...invalid, position: 0, error: { code: "label_unhandled" } },
      { ...invalid, position: 1, error: { code: "label_unknown" } },
      { ...invalid, position: 2, error: { code: "crawl_not_importable" } },
    ]);
    expect(
      outcomes.every(
        (outcome) => outcome.kind === "unsent" && isLocalValidationError(outcome.error),
      ),
    ).toBe(true);
    expect(engine.written).toMatchObject([{ method: "hello" }]);
  });

  test("throwing Seed Payload validator marks pre-send SchemaValidatorFailedError and classifies CrawlSelection.start as unsent(invalidInput)", async () => {
    const throwingSchema: TypedSchema<{ readonly page: number }, { readonly page: number }> = {
      "~standard": {
        version: 1,
        vendor: "test",
        validate: () => {
          throw new Error("validator exploded");
        },
        jsonSchema: {
          input: () => ({ type: "object", title: "ThrowingPayload" }),
          output: () => ({ type: "object", title: "ThrowingPayload" }),
        },
      },
    };

    const { foxhound, engine } = await openFoxhoundPlayed();
    const crawl = new Crawl();
    const page = crawl.label("page", { payload: throwingSchema });
    const items = crawl.dataset("items", { schema: throwingSchema });
    crawl.handle(page, () => undefined);

    const selection = new CrawlSelection();
    const p0 = selection.add({
      crawl,
      seeds: [seed("https://example.test/page", page, { page: 1 })],
    });
    const review = selection.review();
    const plannedId = review.planned[0]?.runId ?? "";

    const outcomes = await selection.start(review, foxhound);
    expect(outcomes).toHaveLength(1);
    const outcome = outcomes[0];
    expect(outcome).toMatchObject({
      kind: "unsent",
      position: p0,
      runId: plannedId,
      reason: { kind: "invalidInput" },
    });
    const outcomeError = outcome?.kind === "unsent" ? outcome.error : undefined;
    expect(outcomeError).toBeInstanceOf(SchemaValidatorFailedError);
    expect(isLocalValidationError(outcomeError)).toBe(true);
    expect(engine.written).toMatchObject([{ method: "hello" }]);

    await expect(checkRecords(items, [{ page: 1 }])).rejects.toSatisfy(
      (error: unknown) =>
        error instanceof SchemaValidatorFailedError && isLocalValidationError(error),
    );

    // A reply that fails validation cannot be treated as an unsent request.
    await expect(readPayload(crawl, "page", { page: 1 })).rejects.toSatisfy(
      (error: unknown) =>
        error instanceof SchemaValidatorFailedError && !isLocalValidationError(error),
    );
    await expect(parseStagedRecord(items, { page: 1 }, 0)).rejects.toSatisfy(
      (error: unknown) =>
        error instanceof SchemaValidatorFailedError && !isLocalValidationError(error),
    );
  });
});
