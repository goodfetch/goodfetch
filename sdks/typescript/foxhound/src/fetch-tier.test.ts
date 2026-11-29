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
});
