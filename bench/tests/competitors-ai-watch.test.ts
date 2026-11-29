// Integration test (spec #152, issue 183): verifies Crawl4AI, Browser Use,
// ScrapeGraphAI, Skyvern, and changedetection.io published configurations and
// CI smoke campaign against the Proving ground with the Fake model.
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { loadCampaign } from "../src/campaign.ts";
import { parserOf } from "../src/schema.ts";
import { bench, written } from "./bench.ts";

interface PublishedConfig {
  readonly tool: string;
  readonly version: string;
  readonly defaults: {
    readonly filter_list_blocking: boolean;
    readonly consent_prompt_handling: boolean;
  };
}

const publishedConfig = parserOf<PublishedConfig>({
  type: "object",
  required: ["tool", "version", "defaults"],
  properties: {
    tool: { type: "string" },
    version: { type: "string" },
    defaults: {
      type: "object",
      required: ["filter_list_blocking", "consent_prompt_handling"],
      properties: {
        filter_list_blocking: { type: "boolean" },
        consent_prompt_handling: { type: "boolean" },
      },
    },
  },
});

async function readConfig(name: string): Promise<PublishedConfig> {
  const path = fileURLToPath(new URL(`../adapters/${name}/configuration.json`, import.meta.url));
  return publishedConfig.parse(JSON.parse(await readFile(path, "utf8")), path);
}

describe(
  "AI and change-tracking competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations and runs all 5 adapters verified by the oracle with the Fake model", async ({
      provingGround,
    }) => {
      for (const name of [
        "crawl4ai",
        "browser-use",
        "scrapegraphai",
        "skyvern",
        "changedetection",
      ]) {
        const config = await readConfig(name);
        expect(config.version.length).toBeGreaterThan(0);
        expect(config.defaults).toEqual({
          filter_list_blocking: false,
          consent_prompt_handling: false,
        });
      }

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-ai-watch.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual([
        "crawl4ai",
        "browser-use",
        "scrapegraphai",
        "skyvern",
        "changedetection",
      ]);

      const ran = await bench("competitors-ai-watch.json", provingGround.address);
      expect(ran.stderr).toBe("");
      expect(ran.code).toBe(0);

      const { record, attempts } = await written(ran.out);
      expect(record.status).toBe("complete");

      for (const adapterId of ["crawl4ai", "browser-use", "scrapegraphai", "skyvern"]) {
        const cellId = `${adapterId}:catalog/2:b0`;
        const statuses = attempts
          .filter((attempt) => attempt.cell_id === cellId)
          .map((attempt) => attempt.status);
        expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
      }

      const watchStatuses = attempts
        .filter((attempt) => attempt.cell_id === "changedetection:schedule/1:b0")
        .map((attempt) => attempt.status);
      expect(watchStatuses).toEqual(["verified", "verified"]);

      // Confirm the AI adapters actually called the Proving ground's Fake model.
      const callsRes = await fetch(`http://${provingGround.address}/model-calls`);
      expect(callsRes.ok).toBe(true);
      const callsPayload = parserOf<{ readonly calls: readonly unknown[] }>({
        type: "object",
        required: ["calls"],
        properties: { calls: { type: "array" } },
      }).parse(await callsRes.json(), "/model-calls");
      expect(callsPayload.calls.length).toBeGreaterThanOrEqual(8);
    });
  },
);
