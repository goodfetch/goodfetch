/**
 * Open `FetchTier` in reported results vs closed `fetch.tier` in settings (ADRs 0079, 0095; #3968).
 *
 * Covers: story:11-1085
 */
import { describe, expect, it } from "vitest";
import type {
  BrowserRequiredDetails,
  CrawlRequestHandleParams,
  FetchTier,
  TierProvenance,
} from "./generated/index.ts";
import type { FoxhoundSettings } from "./index.ts";

describe("open FetchTier (#3968)", () => {
  it("keeps unknown reported tiers in handle params, TierProvenance and BrowserRequiredDetails as strings", () => {
    const unknownTier: FetchTier = "future_tier";
    const handle: Pick<CrawlRequestHandleParams, "tier"> = {
      tier: unknownTier,
    };
    const provenance: TierProvenance = {
      tier: "future_tier",
      chosen: "compared",
      callsSentOn: "future_calls_tier",
    };
    const details: BrowserRequiredDetails = {
      key: "fetch.tier",
      tier: "future_tier",
      call: "page.evaluate",
    };

    expect(handle.tier).toBe("future_tier");
    expect(provenance.tier).toBe("future_tier");
    expect(provenance.callsSentOn).toBe("future_calls_tier");
    expect(details.tier).toBe("future_tier");
  });

  it("keeps fetch.tier in FoxhoundSettings closed to the five known tiers and auto", () => {
    const valid: FoxhoundSettings = {
      fetch: { tier: "http" },
    };
    const invalid: FoxhoundSettings = {
      // @ts-expect-error settings fetch.tier stays closed (#3968)
      fetch: { tier: "future_tier" },
    };
    expect(valid.fetch?.tier).toBe("http");
    expect(invalid.fetch?.tier).toBe("future_tier");
  });

  it("marks tier and pageId required on CrawlRequestHandleParams (#2511)", () => {
    const requiredFields: Pick<CrawlRequestHandleParams, "tier" | "pageId"> = {
      tier: "http",
      pageId: "page-1",
    };
    const missingTier: Pick<CrawlRequestHandleParams, "tier" | "pageId"> = {
      // @ts-expect-error tier is required on CrawlRequestHandleParams (#2511)
      tier: undefined,
      pageId: "page-1",
    };
    const missingPageId: Pick<CrawlRequestHandleParams, "tier" | "pageId"> = {
      tier: "http",
      // @ts-expect-error pageId is required on CrawlRequestHandleParams (#2511)
      pageId: undefined,
    };
    expect(requiredFields.tier).toBe("http");
    expect(requiredFields.pageId).toBe("page-1");
    expect(missingTier.pageId).toBe("page-1");
    expect(missingPageId.tier).toBe("http");
  });
});
