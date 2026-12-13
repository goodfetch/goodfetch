// Unit tests for website bundle-budget staging (route JS + per-section x
// version search indexes) and size-limit ceiling + +5 kB delta evaluation.
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import {
  BUNDLE_DELTA_LIMIT_BYTES,
  evaluateSizeLimitReport,
  MAX_ROUTE_JS_BROTLI_BYTES,
  prepareWebsiteBudgets,
} from "./bundle-budgets.ts";

describe("prepareWebsiteBudgets", () => {
  test("selects the heaviest route JS chunk set and heaviest per-section x version search index", () => {
    const dir = mkdtempSync(join(tmpdir(), "gf-website-budgets-"));
    try {
      const buildDir = join(dir, "build");
      const docusaurusDir = join(dir, ".docusaurus");
      const budgetDir = join(dir, "budget");
      mkdirSync(join(buildDir, "assets", "js"), { recursive: true });
      mkdirSync(join(buildDir, "v1"), { recursive: true });
      mkdirSync(docusaurusDir, { recursive: true });

      const smallChunk = "export const small = 1;\n";
      const heavyChunk = Array.from(
        { length: 400 },
        (_, i) => `export const v${i} = "${i}_${(i * 7919) % 104729}";`,
      ).join("\n");
      writeFileSync(join(buildDir, "assets", "js", "small.js"), smallChunk);
      writeFileSync(join(buildDir, "assets", "js", "heavy.js"), heavyChunk);

      writeFileSync(
        join(docusaurusDir, "client-manifest.json"),
        JSON.stringify({
          origins: { rSmall: [1], rHeavy: [2] },
          assets: {
            "1": { js: [{ file: "assets/js/small.js" }] },
            "2": { js: [{ file: "assets/js/heavy.js" }] },
          },
        }),
      );
      writeFileSync(
        join(docusaurusDir, "routesChunkNames.json"),
        JSON.stringify({
          "/docs/small": { content: "rSmall" },
          "/docs/heavy": { content: "rHeavy" },
        }),
      );

      // Two versions of search-index-collie.json; v1 is larger and must win.
      writeFileSync(join(buildDir, "search-index.json"), JSON.stringify({ docs: ["root"] }));
      writeFileSync(join(buildDir, "search-index-collie.json"), JSON.stringify({ docs: ["c"] }));
      writeFileSync(
        join(buildDir, "v1", "search-index-collie.json"),
        JSON.stringify({
          docs: Array.from({ length: 200 }, (_, i) => `collie-doc-${i}-${(i * 3571) % 99991}`),
        }),
      );
      writeFileSync(join(buildDir, "search-index-foxhound.json"), JSON.stringify({ docs: ["f"] }));

      const result = prepareWebsiteBudgets({ buildDir, docusaurusDir, budgetDir });

      expect(result.worstRoute.route).toBe("/docs/heavy");
      expect(result.worstRoute.files).toEqual(["assets/js/heavy.js"]);
      expect(result.worstRoute.brotliBytes).toBeLessThan(MAX_ROUTE_JS_BROTLI_BYTES);
      expect(readFileSync(join(budgetDir, "worst-route.js"), "utf8")).toBe(heavyChunk);

      expect(result.worstSearchIndexes.collie.relativePath).toBe("v1/search-index-collie.json");
      expect(result.totalSearchIndexes).toBe(4);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("fails fast when a manifest-referenced JS chunk is missing on disk", () => {
    const dir = mkdtempSync(join(tmpdir(), "gf-website-budgets-missing-"));
    try {
      const buildDir = join(dir, "build");
      const docusaurusDir = join(dir, ".docusaurus");
      const budgetDir = join(dir, "budget");
      mkdirSync(join(buildDir, "assets", "js"), { recursive: true });
      mkdirSync(docusaurusDir, { recursive: true });

      writeFileSync(
        join(docusaurusDir, "client-manifest.json"),
        JSON.stringify({
          origins: { rMissing: [1] },
          assets: {
            "1": { js: [{ file: "assets/js/ghost.js" }] },
          },
        }),
      );
      writeFileSync(
        join(docusaurusDir, "routesChunkNames.json"),
        JSON.stringify({
          "/docs/missing": { content: "rMissing" },
        }),
      );

      expect(() => prepareWebsiteBudgets({ buildDir, docusaurusDir, budgetDir })).toThrow(
        /Manifest-referenced JS chunk missing on disk:.*ghost\.js/,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("evaluateSizeLimitReport", () => {
  test("passes when all entries stay within absolute ceilings and +5 kB delta", () => {
    const base = [{ name: "collie-client", size: 40_000, sizeLimit: 100_000, passed: true }];
    const head = [{ name: "collie-client", size: 45_000, sizeLimit: 100_000, passed: true }];

    const result = evaluateSizeLimitReport(head, base);

    expect(result).toEqual({ passed: true, failures: [] });
  });

  test("fails when an absolute ceiling is breached", () => {
    const head = [
      {
        name: "website-route-js",
        size: MAX_ROUTE_JS_BROTLI_BYTES + 100,
        sizeLimit: MAX_ROUTE_JS_BROTLI_BYTES,
        passed: false,
      },
    ];

    const result = evaluateSizeLimitReport(head);

    expect(result.passed).toBe(false);
    expect(result.failures).toEqual([
      {
        name: "website-route-js",
        kind: "ceiling",
        size: MAX_ROUTE_JS_BROTLI_BYTES + 100,
        limit: MAX_ROUTE_JS_BROTLI_BYTES,
      },
    ]);
  });

  test("fails when growth exceeds the +5 kB delta bound even below the absolute ceiling", () => {
    const base = [{ name: "collie-client", size: 40_000, sizeLimit: 100_000, passed: true }];
    const head = [
      {
        name: "collie-client",
        size: 40_000 + BUNDLE_DELTA_LIMIT_BYTES + 1,
        sizeLimit: 100_000,
        passed: true,
      },
    ];

    const result = evaluateSizeLimitReport(head, base);

    expect(result.passed).toBe(false);
    expect(result.failures).toEqual([
      {
        name: "collie-client",
        kind: "delta",
        size: 45_001,
        limit: BUNDLE_DELTA_LIMIT_BYTES,
        baseSize: 40_000,
      },
    ]);
  });
});
