// Foxhound CrawlSelection review, detached preservation, and no-resend tests (#4832).
import { describe, expect, onTestFinished, test } from "vitest";
import { classifyStartError, isLocalValidationError } from "@goodfetch/collie-client/runtime";
import {
  playedEngine,
  type PlayedEngine,
} from "../../collie-client/tests/helpers/played-engine.ts";
import { Crawl, checkCrawlStartable } from "./crawl.ts";
import { connectOver } from "./foxhound.ts";
import { CrawlSelection } from "./selection.ts";
import { prepareWorkers } from "./workers.ts";

function paramsOf(message: Record<string, unknown>): Record<string, unknown> {
  const params = message["params"];
  if (typeof params !== "object" || params === null || Array.isArray(params)) {
    return {};
  }
  return Object.fromEntries(Object.entries(params));
}

async function openFoxhoundPlayed(): Promise<{
  readonly foxhound: Awaited<ReturnType<typeof connectOver>>;
  readonly engine: PlayedEngine;
}> {
  const engine = playedEngine();
  const opening = connectOver(engine.transport);
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "foxhound",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
    },
  });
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
    expect(engine.written).toHaveLength(1); // Only hello

    const review = selection.review();
    const plannedId = review.planned[0]?.runId ?? "";
    expect(plannedId).toMatch(/^[0-9a-hjkmnp-tv-z]{26}$/);

    const starting = selection.start(review, foxhound);
    const req = await engine.next();
    expect(req["method"]).toBe("crawl.start");
    expect(paramsOf(req)).toMatchObject({
      run_id: plannedId,
      detached: true,
      tags: ["nightly"],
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
    const crawl = new Crawl();
    crawl.label("unhandled");

    let unhandledError: unknown;
    try {
      checkCrawlStartable(crawl, [{ url: "https://example.test/", label: "unhandled" }]);
    } catch (error) {
      unhandledError = error;
    }
    expect(isLocalValidationError(unhandledError)).toBe(true);
    expect(classifyStartError(unhandledError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    const handledCrawl = new Crawl();
    const okLabel = handledCrawl.label("ok");
    handledCrawl.handle(okLabel, () => undefined);
    let unknownError: unknown;
    try {
      checkCrawlStartable(handledCrawl, [{ url: "https://example.test/", label: "missing" }]);
    } catch (error) {
      unknownError = error;
    }
    expect(isLocalValidationError(unknownError)).toBe(true);
    expect(classifyStartError(unknownError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    let workersError: unknown;
    try {
      await prepareWorkers(2);
    } catch (error) {
      workersError = error;
    }
    expect(isLocalValidationError(workersError)).toBe(true);
    expect(classifyStartError(workersError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });
  });
});
