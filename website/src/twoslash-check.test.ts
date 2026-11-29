import { resolve } from "node:path";
import { describe, expect, test } from "vitest";
import {
  createTwoslashCheck,
  parseTwoslashHovers,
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
});
