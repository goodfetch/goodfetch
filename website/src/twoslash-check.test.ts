import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { describe, expect, test } from "vitest";
import {
  createTwoslashCheck,
  createTwoslashCheckController,
  parseTwoslashHovers,
  productPaths,
  type TwoslashCodeNode,
} from "./twoslash-check.ts";

const repoRoot = resolve(import.meta.dirname, "../..");
const docsDir = "/site/docs";

function tsNode(
  value: string,
  lang: "ts" | "tsx" = "ts",
  line = 10,
  meta?: string,
): TwoslashCodeNode {
  return {
    type: "code",
    lang,
    meta,
    value,
    position: { start: { line } },
  };
}

describe("twoslashCheck", () => {
  const plugin = createTwoslashCheck({ docsDir, repoRoot })();

  test("type-checks a valid Collie ts block, strips cut lines, and attaches hovers", () => {
    const node = tsNode(
      [
        'import { Collie } from "@goodfetch/collie";',
        "// ---cut---",
        "export async function open(collie: Collie): Promise<void> {",
        "  const run = await collie.start();",
        "  await run.finish();",
        "}",
      ].join("\n"),
    );

    plugin({ type: "root", children: [node] }, { path: `${docsDir}/collie/guide.md` });

    expect(node.value).not.toContain("// ---cut---");
    expect(node.value).toContain("export async function open(collie: Collie)");
    const hovers = node.data?.twoslashHovers ?? [];
    expect(hovers.length).toBeGreaterThan(0);
    expect(hovers.some((hover) => hover.text.includes("Collie"))).toBe(true);
    expect(node.data?.hProperties?.["data-twoslash-hovers"]).toBeTypeOf("string");
  });

  test("type-checks a valid Foxhound ts block against Foxhound's packages", () => {
    const node = tsNode(
      [
        'import { Foxhound } from "@goodfetch/foxhound";',
        "export async function start(foxhound: Foxhound): Promise<void> {",
        "  const run = await foxhound.start();",
        "  await run.finish();",
        "}",
      ].join("\n"),
    );

    plugin({ type: "root", children: [node] }, { path: `${docsDir}/foxhound/guide.md` });

    const hovers = node.data?.twoslashHovers ?? [];
    expect(hovers.some((hover) => hover.text.includes("Foxhound"))).toBe(true);
  });

  test("fails on a TypeScript type error in Collie's rendering", () => {
    const node = tsNode(
      ['import { Collie } from "@goodfetch/collie";', "const broken: Collie = 42;"].join("\n"),
      "ts",
      14,
    );

    expect(() =>
      plugin({ type: "root", children: [node] }, { path: `${docsDir}/collie/broken.md` }),
    ).toThrow(/broken\.md:14.*collie/i);
  });

  test("fails on a TypeScript type error in Foxhound's rendering", () => {
    const node = tsNode(
      [
        'import { Foxhound } from "@goodfetch/foxhound";',
        "const broken: Foxhound = 'not-a-foxhound';",
      ].join("\n"),
      "ts",
      22,
    );

    expect(() =>
      plugin({ type: "root", children: [node] }, { path: `${docsDir}/foxhound/broken.md` }),
    ).toThrow(/broken\.md:22.*foxhound/i);
  });

  test("fails when Collie's rendering imports Foxhound's package", () => {
    const node = tsNode(
      'import { Foxhound } from "@goodfetch/foxhound";\nvoid Foxhound;\n',
      "ts",
      9,
    );

    expect(() =>
      plugin({ type: "root", children: [node] }, { path: `${docsDir}/collie/wrong-product.md` }),
    ).toThrow(/wrong-product\.md:9.*collie/i);
  });

  test("type-checks tsx blocks and ignores non-TypeScript blocks", () => {
    const tsx = tsNode(
      "const label: string = 'ok';\nexport const view = <span>{label}</span>;\n",
      "tsx",
      5,
    );
    const py = {
      type: "code",
      lang: "python",
      value: "def f(): pass\n",
      position: { start: { line: 12 } },
    };

    plugin({ type: "root", children: [tsx, py] }, { path: `${docsDir}/collie/tsx-page.mdx` });

    expect(tsx.data?.twoslashHovers?.some((hover) => hover.text.includes("string"))).toBe(true);
    expect(py.value).toBe("def f(): pass\n");
  });

  test("enforces exactOptionalPropertyTypes and noUncheckedIndexedAccess", () => {
    const uncheckedIndex = tsNode(
      "const items: string[] = ['a'];\nexport const first: string = items[0];\n",
      "ts",
      7,
    );
    expect(() =>
      plugin(
        { type: "root", children: [uncheckedIndex] },
        { path: `${docsDir}/collie/strict-index.md` },
      ),
    ).toThrow(/strict-index\.md:7/);

    const exactOptional = tsNode(
      "interface Opts { flag?: boolean }\nexport const opts: Opts = { flag: undefined };\n",
      "ts",
      11,
    );
    expect(() =>
      plugin(
        { type: "root", children: [exactOptional] },
        { path: `${docsDir}/collie/strict-optional.md` },
      ),
    ).toThrow(/strict-optional\.md:11/);
  });

  test("checks `{/* names: foxhound */}` blocks on a Collie page against Foxhound packages and strips meta", () => {
    const node = tsNode(
      ['import { Foxhound } from "@goodfetch/foxhound";', "export type F = Foxhound;"].join("\n"),
      "ts",
      15,
      'title="Foxhound" goodfetch-names=foxhound',
    );

    plugin({ type: "root", children: [node] }, { path: `${docsDir}/collie/cross-product.md` });

    expect(node.meta).toBe('title="Foxhound"');
    const hovers = parseTwoslashHovers(node.data?.hProperties?.["data-twoslash-hovers"]);
    expect(hovers.some((hover) => hover.text.includes("Foxhound"))).toBe(true);
  });

  test("checks `{/* names: collie */}` blocks on a Foxhound page against Collie packages and strips meta", () => {
    const node = tsNode(
      ['import { Collie } from "@goodfetch/collie";', "export type C = Collie;"].join("\n"),
      "ts",
      21,
      "goodfetch-names=collie",
    );

    plugin({ type: "root", children: [node] }, { path: `${docsDir}/foxhound/cross-product.md` });

    expect(node.meta).toBeNull();
    const hovers = parseTwoslashHovers(node.data?.hProperties?.["data-twoslash-hovers"]);
    expect(hovers.some((hover) => hover.text.includes("Collie"))).toBe(true);
  });

  test("parseTwoslashHovers deduplicates repeated hovers and rejects malformed payloads", () => {
    const raw = JSON.stringify([
      { text: "const x: string", target: "x", line: 0, character: 6, length: 1 },
      { text: "const x: string", target: "x", line: 1, character: 0, length: 1 },
      {
        text: "function f(): void",
        target: "f",
        docs: "Runs f.",
        line: 2,
        character: 9,
        length: 1,
      },
    ]);
    expect(parseTwoslashHovers(raw)).toEqual([
      { text: "const x: string", target: "x", line: 0, character: 6, length: 1 },
      {
        text: "function f(): void",
        target: "f",
        docs: "Runs f.",
        line: 2,
        character: 9,
        length: 1,
      },
    ]);
    expect(parseTwoslashHovers("not-json")).toEqual([]);
    expect(parseTwoslashHovers(undefined)).toEqual([]);
  });

  test("caches compiled outputs by content hash across builds and records build timings", () => {
    const workDir = mkdtempSync(join(tmpdir(), "goodfetch-twoslash-cache-"));
    try {
      const cachePath = join(workDir, "twoslash-cache.json");
      const timingsPath = join(workDir, "twoslash-timings.json");
      const sample = [
        'import { Collie } from "@goodfetch/collie";',
        "// ---cut---",
        "export function count(c: Collie): Collie { return c; }",
      ].join("\n");

      const first = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        timingsPath,
      });
      const firstRun = first.remarkPlugin();
      const firstNode = tsNode(sample, "ts", 5);
      const duplicateNode = tsNode(sample, "ts", 18);
      firstRun(
        { type: "root", children: [firstNode, duplicateNode] },
        { path: `${docsDir}/collie/cached.md` },
      );
      first.write();

      const firstReport = first.report();
      expect(firstReport.totalBlocks).toBe(2);
      expect(firstReport.cacheMisses).toBe(1);
      expect(firstReport.cacheHits).toBe(1);
      expect(firstReport.totalCompileMs).toBeGreaterThanOrEqual(0);
      expect(firstReport.byProduct.collie.blocks).toBe(2);
      expect(duplicateNode.value).toBe(firstNode.value);
      expect(duplicateNode.data?.twoslashHovers).toEqual(firstNode.data?.twoslashHovers);

      const persistedTimings: unknown = JSON.parse(readFileSync(timingsPath, "utf8"));
      expect(persistedTimings).toMatchObject({
        totalBlocks: 2,
        cacheHits: 1,
        cacheMisses: 1,
      });

      const second = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        timingsPath,
      });
      const secondRun = second.remarkPlugin();
      const secondNode = tsNode(sample, "ts", 5);
      secondRun({ type: "root", children: [secondNode] }, { path: `${docsDir}/collie/cached.md` });
      second.write();

      const secondReport = second.report();
      expect(secondReport.totalBlocks).toBe(1);
      expect(secondReport.cacheHits).toBe(1);
      expect(secondReport.cacheMisses).toBe(0);
      expect(secondNode.value).toBe(firstNode.value);
      expect(secondNode.data?.twoslashHovers).toEqual(firstNode.data?.twoslashHovers);
    } finally {
      rmSync(workDir, { recursive: true, force: true });
    }
  });

  test("invalidates cached Twoslash output when content or context fingerprint changes and never caches errors", () => {
    const workDir = mkdtempSync(join(tmpdir(), "goodfetch-twoslash-invalidate-"));
    try {
      const cachePath = join(workDir, "twoslash-cache.json");
      const sample = "export const answer: number = 42;";

      const cold = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "v1",
      });
      cold.remarkPlugin()(
        { type: "root", children: [tsNode(sample)] },
        { path: `${docsDir}/collie/page.md` },
      );
      cold.write();
      expect(cold.report().cacheMisses).toBe(1);

      const changedContext = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "v2",
      });
      changedContext.remarkPlugin()(
        { type: "root", children: [tsNode(sample)] },
        { path: `${docsDir}/collie/page.md` },
      );
      expect(changedContext.report().cacheMisses).toBe(1);
      expect(changedContext.report().cacheHits).toBe(0);

      const broken = tsNode("const nope: number = 'bad';", "ts", 3);
      expect(() =>
        changedContext.remarkPlugin()(
          { type: "root", children: [broken] },
          { path: `${docsDir}/collie/bad.md` },
        ),
      ).toThrow(/bad\.md:3/);
      changedContext.write();

      const afterError = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "v2",
      });
      expect(() =>
        afterError.remarkPlugin()(
          { type: "root", children: [tsNode("const nope: number = 'bad';", "ts", 3)] },
          { path: `${docsDir}/collie/bad.md` },
        ),
      ).toThrow(/bad\.md:3/);
    } finally {
      rmSync(workDir, { recursive: true, force: true });
    }
  });

  test("invalidates cached Twoslash output when compilerOptions change or schema version is stale", () => {
    const workDir = mkdtempSync(join(tmpdir(), "goodfetch-twoslash-opts-"));
    try {
      const cachePath = join(workDir, "twoslash-cache.json");
      const strictOnlyFailure = [
        "const items: string[] = ['a'];",
        "export const first: string = items[0];",
      ].join("\n");

      const relaxed = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "fixed-context",
        compilerOptions: { noUncheckedIndexedAccess: false },
      });
      relaxed.remarkPlugin()(
        { type: "root", children: [tsNode(strictOnlyFailure, "ts", 9)] },
        { path: `${docsDir}/collie/opts.md` },
      );
      relaxed.write();
      expect(relaxed.report().cacheMisses).toBe(1);

      const persisted: unknown = JSON.parse(readFileSync(cachePath, "utf8"));
      expect(persisted).toMatchObject({ version: 3 });

      // Same cachePath and contextFingerprint, but default strict compilerOptions
      // (noUncheckedIndexedAccess: true) MUST miss the cache and fail type-checking.
      const strict = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "fixed-context",
      });
      expect(() =>
        strict.remarkPlugin()(
          { type: "root", children: [tsNode(strictOnlyFailure, "ts", 9)] },
          { path: `${docsDir}/collie/opts.md` },
        ),
      ).toThrow(/opts\.md:9/);
      expect(strict.report().cacheHits).toBe(0);
    } finally {
      rmSync(workDir, { recursive: true, force: true });
    }
  });

  test("populates all subpath and adapter productPaths per Product while isolating Collie from Foxhound", () => {
    const collie = productPaths(repoRoot, "collie");
    expect(collie["@goodfetch/collie-client"]).toBeDefined();
    expect(collie["@goodfetch/collie-client/browser"]).toBeDefined();
    expect(collie["@goodfetch/collie-client/mcp-tools"]).toBeDefined();
    expect(collie["@goodfetch/collie-client/testing"]).toBeDefined();
    expect(collie["@goodfetch/collie"]).toBeDefined();
    expect(collie["@goodfetch/collie/testing"]).toBeDefined();
    expect(collie["@goodfetch/collie-ai-sdk"]).toBeDefined();
    expect(collie["@goodfetch/collie-langchain"]).toBeDefined();
    expect(collie["@goodfetch/collie-mastra"]).toBeDefined();
    expect(collie["@goodfetch/foxhound"]).toBeUndefined();
    expect(collie["@goodfetch/foxhound-ai-sdk"]).toBeUndefined();

    const foxhound = productPaths(repoRoot, "foxhound");
    expect(foxhound["@goodfetch/collie-client/mcp-tools"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound/mcp-tools"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound/generated"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound/testing"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound-ai-sdk"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound-langchain"]).toBeDefined();
    expect(foxhound["@goodfetch/foxhound-mastra"]).toBeDefined();
    expect(foxhound["@goodfetch/collie"]).toBeUndefined();

    const subpathNode = tsNode(
      'import { COLLIE_MCP_TOOLS } from "@goodfetch/collie-client/mcp-tools";\nexport const toolCount: number = Object.keys(COLLIE_MCP_TOOLS).length;\n',
    );
    plugin({ type: "root", children: [subpathNode] }, { path: `${docsDir}/collie/subpath.md` });
    expect(subpathNode.data?.twoslashHovers?.length).toBeGreaterThan(0);
  });

  test("invalidates cached Twoslash output when external @types/node version changes", () => {
    const workDir = mkdtempSync(join(tmpdir(), "goodfetch-twoslash-types-"));
    try {
      const cachePath = join(workDir, "twoslash-cache.json");
      const fakeTypeRoot = join(workDir, "types");
      const fakeNodeTypes = join(fakeTypeRoot, "node");
      mkdirSync(fakeNodeTypes, { recursive: true });
      writeFileSync(
        join(fakeNodeTypes, "package.json"),
        JSON.stringify({ name: "@types/node", version: "26.6.5", types: "index.d.ts" }),
      );
      writeFileSync(
        join(fakeNodeTypes, "index.d.ts"),
        "declare namespace NodeJS { interface Process { readonly version: string; } }\ndeclare const process: NodeJS.Process;\n",
      );

      const sample = "export const nodeVersion: string = process.version;";

      const first = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "fixed-context",
        compilerOptions: { typeRoots: [fakeTypeRoot], types: ["node"] },
      });
      first.remarkPlugin()(
        { type: "root", children: [tsNode(sample, "ts", 4)] },
        { path: `${docsDir}/collie/node-types.md` },
      );
      first.write();
      expect(first.report().cacheMisses).toBe(1);

      // Unchanged @types/node hits the cache.
      const warm = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "fixed-context",
        compilerOptions: { typeRoots: [fakeTypeRoot], types: ["node"] },
      });
      warm.remarkPlugin()(
        { type: "root", children: [tsNode(sample, "ts", 4)] },
        { path: `${docsDir}/collie/node-types.md` },
      );
      expect(warm.report().cacheHits).toBe(1);
      expect(warm.report().cacheMisses).toBe(0);

      // Bumping only @types/node version invalidates the cache immediately.
      writeFileSync(
        join(fakeNodeTypes, "package.json"),
        JSON.stringify({ name: "@types/node", version: "26.6.6", types: "index.d.ts" }),
      );
      const afterTypesBump = createTwoslashCheckController({
        docsDir,
        repoRoot,
        cachePath,
        contextFingerprint: "fixed-context",
        compilerOptions: { typeRoots: [fakeTypeRoot], types: ["node"] },
      });
      afterTypesBump.remarkPlugin()(
        { type: "root", children: [tsNode(sample, "ts", 4)] },
        { path: `${docsDir}/collie/node-types.md` },
      );
      expect(afterTypesBump.report().cacheHits).toBe(0);
      expect(afterTypesBump.report().cacheMisses).toBe(1);
    } finally {
      rmSync(workDir, { recursive: true, force: true });
    }
  });
});
