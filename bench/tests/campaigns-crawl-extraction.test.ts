// Integration test (spec #152, issue 185): validates the declared HTTP crawl,
// rendered crawl, and Extraction campaigns and their release-gate and registry
// claims (including `extraction_macro_f1`), executes all three families
// (`catalog/1`, `rendered/1`, `catalog/2`, `extraction/5`) end-to-end on the
// smallest Goodfetch Product carrying each family (ADR 0094) beside real
// competitors, and verifies oracle-backed field-level extraction quality.
import { execFile } from "node:child_process";
import { mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { productEnv, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import type { Attempt } from "../src/cell.ts";
import { loadCampaign } from "../src/campaign.ts";
import { oracleQualityMacroF1 } from "../src/extraction-quality.ts";
import { provingGround as connectProvingGround } from "../src/proving-ground.ts";
import { loadRegistry } from "../src/registry.ts";
import { loadReleaseGateClaims } from "../src/release-gate.ts";
import type { RunRecord } from "../src/runner.ts";

const exec = promisify(execFile);
const repoRoot = fileURLToPath(new URL("../..", import.meta.url));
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
const scrapyConfig = fileURLToPath(
  new URL("../adapters/scrapy/configuration.json", import.meta.url),
);

describe(
  "HTTP crawl, rendered crawl and Extraction campaigns",
  { tags: ["story:2-11", "story:2-12"] },
  () => {
    test.override("provingGroundSeed", 152);
    test.override("withBrowser", true);

    test("validates declared campaigns and release-gate claims, runs all three families on smallest Products + competitors, and reports oracle extraction_macro_f1", async ({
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
      expect(extraction.declared.claims.map((c) => c.id).toSorted()).toEqual([
        "C-extraction-collie",
        "C-extraction-collie-quality",
      ]);
      const registry = await loadRegistry(
        fileURLToPath(new URL("../campaigns/registry", import.meta.url)),
      );
      expect(registry.decisions.find((d) => d.id === "D-extraction")?.secondary_metrics).toContain(
        "extraction_macro_f1",
      );
      expect(registry.claims.find((c) => c.id === "C-extraction-collie-quality")?.metric).toBe(
        "extraction_macro_f1",
      );

      const releaseClaims = loadReleaseGateClaims();
      expect(releaseClaims.claims.find((c) => c.family === "http-crawl")?.product).toBe("foxhound");
      expect(releaseClaims.claims.find((c) => c.family === "rendered-crawl")?.product).toBe(
        "foxhound",
      );
      expect(releaseClaims.claims.find((c) => c.family === "extraction")?.product).toBe("collie");

      // Run all three families end-to-end:
      // - http-crawl (`catalog/1`): Foxhound + Crawlee JS + Spider
      // - rendered-crawl (`rendered/1`): Foxhound + Crawlee JS (PlaywrightCrawler)
      // - extraction (`catalog/2`, `extraction/5`): Collie + Crawlee JS + Scrapy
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
            concurrency: 4,
            timeout_ms: 90000,
            max_duration_ms: 300000,
            max_restarts: 0,
            tasks: ["catalog/1", "rendered/1", "catalog/2", "extraction/5"],
            adapters: [
              {
                id: "foxhound",
                tasks: ["catalog/1", "rendered/1"],
                command: [
                  "node",
                  goodfetchAdapter,
                  "--product",
                  "foxhound",
                  "--setting",
                  "crawl.handler.concurrency=4",
                ],
              },
              {
                id: "collie",
                tasks: ["catalog/2", "extraction/5"],
                command: ["node", goodfetchAdapter, "--product", "collie"],
              },
              {
                id: "crawlee-js",
                tasks: ["catalog/1", "rendered/1", "catalog/2", "extraction/5"],
                command: ["node", crawleeJsAdapter],
                configuration: crawleeJsConfig,
              },
              {
                id: "spider",
                tasks: ["catalog/1"],
                command: ["node", spiderAdapter],
                configuration: spiderConfig,
              },
              {
                id: "scrapy",
                tasks: ["catalog/2", "extraction/5"],
                command: [
                  "uv",
                  "run",
                  "--project",
                  repoRoot,
                  "--no-sync",
                  "python",
                  "-B",
                  "-m",
                  "goodfetch_bench_scrapy.adapter",
                ],
                configuration: scrapyConfig,
              },
            ],
          }),
        );

        const out = join(dir, "out");
        const realHome = homedir();
        const env: Record<string, string> = {
          PATH: process.env["PATH"] ?? "",
          UV_CACHE_DIR: process.env["UV_CACHE_DIR"] ?? join(realHome, ".cache", "uv"),
          UV_PYTHON_INSTALL_DIR:
            process.env["UV_PYTHON_INSTALL_DIR"] ??
            join(realHome, ".local", "share", "uv", "python"),
          ...(process.env["PLAYWRIGHT_BROWSERS_PATH"] !== undefined
            ? { PLAYWRIGHT_BROWSERS_PATH: process.env["PLAYWRIGHT_BROWSERS_PATH"] }
            : {}),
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
        const runDir = join(out, folder ?? "");
        const record: RunRecord = JSON.parse(await readFile(join(runDir, "run.json"), "utf8"));
        const attemptsRaw: readonly Attempt[] = (
          await readFile(join(runDir, "attempts.jsonl"), "utf8")
        )
          .trim()
          .split("\n")
          .map((line): Attempt => JSON.parse(line));
        expect(record.status).toBe("complete");
        expect(record.adapters.map((a) => [a.id, a.product])).toEqual([
          ["foxhound", "foxhound"],
          ["collie", "collie"],
          ["crawlee-js", null],
          ["spider", null],
          ["scrapy", null],
        ]);

        const expectedCells: readonly (readonly [string, string])[] = [
          ["foxhound", "catalog/1"],
          ["foxhound", "rendered/1"],
          ["collie", "catalog/2"],
          ["collie", "extraction/5"],
          ["crawlee-js", "catalog/1"],
          ["crawlee-js", "rendered/1"],
          ["crawlee-js", "catalog/2"],
          ["crawlee-js", "extraction/5"],
          ["spider", "catalog/1"],
          ["scrapy", "catalog/2"],
          ["scrapy", "extraction/5"],
        ];
        for (const [adapterId, taskId] of expectedCells) {
          const cell = record.cells.find((c) => c.adapter === adapterId && c.task === taskId);
          const cellAttempts = attemptsRaw.filter((a) => a.cell_id === cell?.cell_id);
          expect(cell, `cell ${adapterId}:${taskId}`).toBeDefined();
          expect(
            cell?.gate,
            `cell ${adapterId}:${taskId} gate (${JSON.stringify(cellAttempts)})`,
          ).toBe("passed");
          expect(cell?.counts.verified, `cell ${adapterId}:${taskId} verified`).toBe(2);
          expect(
            cell?.metrics.extraction_macro_f1.value,
            `cell ${adapterId}:${taskId} extraction_macro_f1`,
          ).toBe(1);
        }

        // Verify oracle field-level quality degrades against seeded Proving ground truth when a field is perturbed.
        const pg = connectProvingGround(provingGround.address);
        const perturbed = await pg.judge({
          task: "catalog/2",
          status: "success",
          records: [{ id: "P-0000", name: "Wrong", price: "0.00" }],
        });
        expect(perturbed.outcome).toBe("false_success");
        const perturbedF1 = oracleQualityMacroF1(perturbed);
        expect(perturbedF1).not.toBeNull();
        expect(perturbedF1 ?? 1).toBeLessThan(1);
      } finally {
        await rm(dir, { recursive: true, force: true });
      }
    });
  },
);
