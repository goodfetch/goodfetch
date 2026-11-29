// Integration test (spec #152, issue 185): validates the declared HTTP crawl,
// rendered crawl, and Extraction campaigns and their release-gate and registry
// claims, verifies each campaign runs on the smallest Product carrying its
// family (ADR 0094) beside competitors, and scores field-level extraction
// quality against Proving ground's seeded ground truth.
import { execFile } from "node:child_process";
import { mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { productEnv, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { extractCatalogProductHttp } from "../src/adapter-runtime.ts";
import { loadCampaign } from "../src/campaign.ts";
import { scoreExtractionQuality } from "../src/extraction-quality.ts";
import { provingGround as connectProvingGround } from "../src/proving-ground.ts";
import { loadReleaseGateClaims } from "../src/release-gate.ts";
import type { RunRecord } from "../src/runner.ts";

const exec = promisify(execFile);
const cli = fileURLToPath(new URL("../src/cli.ts", import.meta.url));
const goodfetchAdapter = fileURLToPath(
  new URL("../adapters/goodfetch/src/adapter.ts", import.meta.url),
);
const crawleeJsAdapter = fileURLToPath(
  new URL("../adapters/crawlee-js/src/adapter.ts", import.meta.url),
);
const crawleeJsConfig = fileURLToPath(
  new URL("../adapters/crawlee-js/configuration.json", import.meta.url),
);
const spiderAdapter = fileURLToPath(new URL("../adapters/spider/src/adapter.ts", import.meta.url));
const spiderConfig = fileURLToPath(
  new URL("../adapters/spider/configuration.json", import.meta.url),
);

describe(
  "HTTP crawl, rendered crawl and Extraction campaigns",
  { tags: ["story:2-11", "story:2-12"] },
  () => {
    test.override("provingGroundSeed", 152);
    test.override("withBrowser", true);

    test("validates declared campaigns and release-gate claims, names each Product, and reports field-level extraction quality", async ({
      testEnv,
      provingGround,
    }) => {
      const httpCrawl = await loadCampaign(
        fileURLToPath(new URL("../campaigns/http-crawl.json", import.meta.url)),
      );
      const renderedCrawl = await loadCampaign(
        fileURLToPath(new URL("../campaigns/rendered-crawl.json", import.meta.url)),
      );
      const extraction = await loadCampaign(
        fileURLToPath(new URL("../campaigns/extraction.json", import.meta.url)),
      );

      expect(httpCrawl.declared.decisions.map((d) => d.id)).toEqual(["D-http-crawl"]);
      expect(httpCrawl.declared.claims.map((c) => c.id)).toEqual(["C-http-crawl-foxhound"]);
      expect(renderedCrawl.declared.decisions.map((d) => d.id)).toEqual(["D-rendered-crawl"]);
      expect(renderedCrawl.declared.claims.map((c) => c.id)).toEqual(["C-rendered-crawl-foxhound"]);
      expect(extraction.declared.decisions.map((d) => d.id)).toEqual(["D-extraction"]);
      expect(extraction.declared.claims.map((c) => c.id)).toEqual(["C-extraction-collie"]);

      const releaseClaims = loadReleaseGateClaims();
      expect(releaseClaims.claims.find((c) => c.family === "http-crawl")?.product).toBe("foxhound");
      expect(releaseClaims.claims.find((c) => c.family === "rendered-crawl")?.product).toBe(
        "foxhound",
      );
      expect(releaseClaims.claims.find((c) => c.family === "extraction")?.product).toBe("collie");

      // Run a live smoke execution with Foxhound (crawl), Collie (extract), and competitors.
      const dir = await mkdtemp(join(tmpdir(), "goodfetch-185-"));
      try {
        const campaignPath = join(dir, "crawl-extraction-smoke.json");
        await writeFile(
          campaignPath,
          JSON.stringify({
            id: "crawl-extraction-smoke",
            host_class: { requested: "local-dev", allow_downgrade: false },
            order_seed: 185,
            blocks: 1,
            warmup: 0,
            iterations: 1,
            concurrency: 1,
            timeout_ms: 60000,
            max_duration_ms: 300000,
            max_restarts: 0,
            tasks: ["catalog/1", "catalog/2"],
            adapters: [
              {
                id: "foxhound",
                tasks: ["catalog/1"],
                command: ["node", goodfetchAdapter, "--product", "foxhound"],
              },
              {
                id: "collie",
                tasks: ["catalog/2"],
                command: ["node", goodfetchAdapter, "--product", "collie"],
              },
              {
                id: "crawlee-js",
                command: ["node", crawleeJsAdapter],
                configuration: crawleeJsConfig,
              },
              {
                id: "spider",
                tasks: ["catalog/1"],
                command: ["node", spiderAdapter],
                configuration: spiderConfig,
              },
            ],
          }),
        );

        const out = join(dir, "out");
        const env = {
          PATH: process.env["PATH"] ?? "",
          ...productEnv(testEnv, "collie"),
          ...productEnv(testEnv, "foxhound"),
        };
        const { stderr } = await exec(
          process.execPath,
          [cli, "run", campaignPath, "--proving-ground", provingGround.address, "--out", out],
          { env },
        );
        expect(stderr).toBe("");

        const [folder] = await readdir(out);
        const record: RunRecord = JSON.parse(
          await readFile(join(out, folder ?? "", "run.json"), "utf8"),
        );
        expect(record.status).toBe("complete");
        expect(record.adapters.map((a) => [a.id, a.product])).toEqual([
          ["foxhound", "foxhound"],
          ["collie", "collie"],
          ["crawlee-js", null],
          ["spider", null],
        ]);

        // Score field-level extraction quality against Proving ground's seeded ground truth.
        const pg = connectProvingGround(provingGround.address);
        const list = await pg.tasks();
        const extractTask = list.tasks.find((t) => t.id === "catalog/2");
        expect(extractTask).toBeDefined();
        const extracted = await extractCatalogProductHttp(
          extractTask?.start_url ?? "",
          provingGround.address,
        );
        const judgement = await pg.judge({
          task: "catalog/2",
          status: "success",
          records: extracted,
        });
        expect(judgement.outcome).toBe("verified");

        const qualityExact = scoreExtractionQuality(
          extracted.map((r) => ({ ...r })),
          extracted.map((r) => ({ ...r })),
        );
        expect(qualityExact.macro_f1).toBe(1);
        expect(qualityExact.records_exact_match).toBe(1);

        const qualityPerturbed = scoreExtractionQuality(
          extracted.map((r) => ({ ...r })),
          extracted.map((r) => ({ ...r, price: "0.00" })),
        );
        expect(qualityPerturbed.records_exact_match).toBe(0);
        expect(qualityPerturbed.fields.find((f) => f.field === "price")?.wrong).toBe(1);
        expect(qualityPerturbed.fields.find((f) => f.field === "name")?.f1).toBe(1);
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
    });
  },
);
