// Unit tests for website bundle-budget staging (route JS + per-section x
// version search indexes) and size-limit ceiling + +5 kB delta evaluation.
import { spawnSync } from "node:child_process";
import { brotliCompressSync, constants as zlibConstants } from "node:zlib";
import {
  existsSync,
  mkdtempSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { describe, expect, test } from "vitest";
import {
  BUNDLE_DELTA_LIMIT_BYTES,
  evaluateSizeLimitReport,
  prepareWebsiteBudgets,
  resolveSizeLimitLaunch,
  SEARCH_INDEX_DELTA_RATIO,
  toPosixPath,
} from "./bundle-budgets.ts";

const ROUTE_JS_LIMIT_BYTES = 83_900;
const REPO_ROOT = resolve(import.meta.dirname, "../..");

describe("prepareWebsiteBudgets", () => {
  test("toPosixPath normalizes Windows backslash separators to POSIX slashes", () => {
    expect(toPosixPath({ filePath: "v1\\search-index-collie.json", pathSep: "\\" })).toBe(
      "v1/search-index-collie.json",
    );
    expect(toPosixPath({ filePath: "a\\b\\c\\search-index.json", pathSep: "\\" })).toBe(
      "a/b/c/search-index.json",
    );
    expect(toPosixPath({ filePath: "v1/search-index-collie.json", pathSep: "/" })).toBe(
      "v1/search-index-collie.json",
    );
  });

  test("resolveSizeLimitLaunch resolves size-limit bin.js for direct Node execution and fails fast when missing", () => {
    const launch = resolveSizeLimitLaunch({ repoRoot: REPO_ROOT });
    expect(launch.command).toBe(process.execPath);
    expect(launch.args).toEqual([resolve(REPO_ROOT, "node_modules/size-limit/bin.js")]);
    expect(existsSync(launch.args[0] ?? "")).toBe(true);

    const probe = spawnSync(launch.command, [...launch.args, "--version"], {
      cwd: REPO_ROOT,
      encoding: "utf8",
      shell: false,
    });
    expect(probe.error).toBeUndefined();
    expect(probe.status).toBe(0);
    expect(probe.stdout.trim()).toMatch(/^size-limit\s+\d+\.\d+\.\d+/);

    const dir = mkdtempSync(join(tmpdir(), "gf-size-limit-launch-"));
    try {
      expect(() => resolveSizeLimitLaunch({ repoRoot: dir })).toThrow(/Missing package manifest/);

      const pkgDir = join(dir, "node_modules", "size-limit");
      mkdirSync(pkgDir, { recursive: true });
      writeFileSync(
        join(pkgDir, "package.json"),
        JSON.stringify({ name: "size-limit", bin: { "size-limit": "./dist/bin.mjs" } }),
      );
      expect(
        resolveSizeLimitLaunch({ repoRoot: dir, execPath: "C:\\Program Files\\nodejs\\node.exe" }),
      ).toEqual({
        command: "C:\\Program Files\\nodejs\\node.exe",
        args: [resolve(pkgDir, "dist/bin.mjs")],
      });

      writeFileSync(
        join(pkgDir, "package.json"),
        JSON.stringify({ name: "size-limit", bin: { other: "./other.js" } }),
      );
      expect(() => resolveSizeLimitLaunch({ repoRoot: dir })).toThrow(
        /has no "size-limit" bin entry/,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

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
      expect(result.worstRoute.brotliBytes).toBeLessThan(ROUTE_JS_LIMIT_BYTES);
      expect(readFileSync(join(budgetDir, "worst-route", "000-heavy.js"), "utf8")).toBe(heavyChunk);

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

  test("measures multi-chunk routes by per-chunk Brotli sum and stages individual chunks cleanly", () => {
    const dir = mkdtempSync(join(tmpdir(), "gf-website-budgets-per-chunk-"));
    try {
      const buildDir = join(dir, "build");
      const docusaurusDir = join(dir, ".docusaurus");
      const budgetDir = join(dir, "budget");
      mkdirSync(join(buildDir, "assets", "js"), { recursive: true });
      mkdirSync(join(budgetDir, "worst-route"), { recursive: true });
      mkdirSync(docusaurusDir, { recursive: true });

      // Stale staged chunk from an earlier run must be pruned before staging.
      writeFileSync(join(budgetDir, "worst-route", "999-stale.js"), "stale();\n");

      const sharedBody =
        "export const repeated = 'goodfetch-collie-foxhound-chunk-payload';\n".repeat(60);
      writeFileSync(join(buildDir, "assets", "js", "a.js"), sharedBody);
      writeFileSync(join(buildDir, "assets", "js", "b.js"), sharedBody);
      writeFileSync(join(buildDir, "search-index.json"), JSON.stringify({ docs: ["root"] }));
      writeFileSync(join(buildDir, "search-index-collie.json"), JSON.stringify({ docs: ["c"] }));
      writeFileSync(join(buildDir, "search-index-foxhound.json"), JSON.stringify({ docs: ["f"] }));

      writeFileSync(
        join(docusaurusDir, "client-manifest.json"),
        JSON.stringify({
          origins: { rPair: [1, 2] },
          assets: {
            "1": { js: [{ file: "assets/js/a.js" }] },
            "2": { js: [{ file: "assets/js/b.js" }] },
          },
        }),
      );
      writeFileSync(
        join(docusaurusDir, "routesChunkNames.json"),
        JSON.stringify({ "/docs/pair": { content: "rPair" } }),
      );

      const result = prepareWebsiteBudgets({ buildDir, docusaurusDir, budgetDir });
      const stagedFiles = readdirSync(join(budgetDir, "worst-route")).toSorted();
      expect(stagedFiles).toEqual(["000-a.js", "001-b.js"]);

      const brotliOpts = { params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 11 } };
      const individualSum = brotliCompressSync(Buffer.from(sharedBody), brotliOpts).length * 2;
      const concatenatedSize = brotliCompressSync(
        Buffer.concat([Buffer.from(sharedBody), Buffer.from(sharedBody)]),
        brotliOpts,
      ).length;

      expect(concatenatedSize).toBeLessThan(individualSum);
      expect(result.worstRoute.brotliBytes).toBe(individualSum);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test(".size-limit.json uses uniform kB units and points website-route-js to per-chunk glob", () => {
    const parsed: unknown = JSON.parse(readFileSync(join(REPO_ROOT, ".size-limit.json"), "utf8"));
    expect(Array.isArray(parsed)).toBe(true);
    if (!Array.isArray(parsed)) {
      return;
    }
    let routePath: unknown;
    for (const item of parsed) {
      if (typeof item !== "object" || item === null || Array.isArray(item)) {
        throw new Error("Expected object entry in .size-limit.json");
      }
      const limit = "limit" in item ? item.limit : undefined;
      expect(typeof limit).toBe("string");
      expect(String(limit)).toMatch(/^\d+(?:\.\d+)? kB$/);
      if ("name" in item && item.name === "website-route-js") {
        routePath = "path" in item ? item.path : undefined;
      }
    }
    expect(routePath).toBe("target/docs-site/budget/worst-route/*.js");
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
        size: ROUTE_JS_LIMIT_BYTES + 100,
        sizeLimit: ROUTE_JS_LIMIT_BYTES,
        passed: false,
      },
    ];

    const result = evaluateSizeLimitReport(head);

    expect(result.passed).toBe(false);
    expect(result.failures).toEqual([
      {
        name: "website-route-js",
        kind: "ceiling",
        size: ROUTE_JS_LIMIT_BYTES + 100,
        limit: ROUTE_JS_LIMIT_BYTES,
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

  test("applies relative percentage delta to large search indexes while keeping +5 kB floor on small ones", () => {
    const base = [
      { name: "website-search-index-collie", size: 600_000, sizeLimit: 650_000, passed: true },
      { name: "website-search-index-root", size: 15_000, sizeLimit: 25_000, passed: true },
    ];
    // +25 kB on a 600 kB index is 4.17% (< 5% = 30 kB); +4.5 kB on a 15 kB index is under the 5 kB floor.
    const within = [
      { name: "website-search-index-collie", size: 625_000, sizeLimit: 650_000, passed: true },
      { name: "website-search-index-root", size: 19_500, sizeLimit: 25_000, passed: true },
    ];
    expect(evaluateSizeLimitReport(within, base)).toEqual({ passed: true, failures: [] });

    // +30,001 B on a 600 kB index exceeds 5% (30,000 B).
    const over = [
      { name: "website-search-index-collie", size: 630_001, sizeLimit: 650_000, passed: true },
      { name: "website-search-index-root", size: 19_500, sizeLimit: 25_000, passed: true },
    ];
    const result = evaluateSizeLimitReport(over, base);
    expect(result.passed).toBe(false);
    expect(result.failures).toEqual([
      {
        name: "website-search-index-collie",
        kind: "delta",
        size: 630_001,
        limit: Math.ceil(600_000 * SEARCH_INDEX_DELTA_RATIO),
        baseSize: 600_000,
      },
    ]);
  });
});
