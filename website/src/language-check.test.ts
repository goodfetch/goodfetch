import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, test } from "vitest";
import { createLanguageCheck } from "./language-check.ts";

const at = (line: number) => ({ start: { line } });
const code = (lang: string | null, line: number, meta?: string) => ({
  type: "code",
  lang,
  meta,
  position: at(line),
});

const tempDirs: string[] = [];
function makeTempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "goodfetch-language-check-"));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir !== undefined) {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

describe("languageCheck", () => {
  test("fails on a fenced block with no language inside an MDX component", () => {
    const check = createLanguageCheck({ docsDir: "/site/docs" });
    const tree = {
      type: "root",
      children: [
        {
          type: "mdxJsxFlowElement",
          name: "Tabs",
          children: [
            {
              type: "mdxJsxFlowElement",
              name: "TabItem",
              children: [code("", 18)],
            },
          ],
        },
      ],
    };

    expect(() => check.remarkPlugin()(tree, { path: "/site/docs/collie/guide.mdx" })).toThrow(
      "/site/docs/collie/guide.mdx:18: a fenced block names no language; use `text` for output and prose",
    );
  });

  test("records every sample block across both renderings and skips non-samples and generated reference pages", () => {
    const dir = makeTempDir();
    const outputPath = join(dir, "language-check.json");
    const check = createLanguageCheck({ docsDir: "/site/docs", outputPath });

    const plugin = check.remarkPlugin();
    plugin(
      {
        type: "root",
        children: [
          code("sh", 4),
          code("text", 8),
          code("ts", 12),
          {
            type: "mdxJsxFlowElement",
            name: "TabItem",
            children: [
              code("tsx", 16),
              code("python", 20),
              code("rust", 24, "no_run"),
              code("console", 28),
              code("json", 32, "mcp-request"),
              code("json", 36, "mcp-answer"),
              code("json", 40),
            ],
          },
        ],
      },
      { path: "/site/docs/collie/guide.mdx" },
    );
    plugin(
      {
        type: "root",
        children: [code("ts", 10)],
      },
      { path: "/site/docs/foxhound/guide.mdx" },
    );
    // Generated reference pages live under `<product>/reference/` and are not
    // source pages in `docs/`, so they stay out of the docs-samples list.
    plugin(
      {
        type: "root",
        children: [code("ts", 5)],
      },
      { path: "/site/docs/collie/reference/api.md" },
    );

    // The remark plugin accumulates entries without writing synchronously on every file;
    // the build flushes once via `write()`.
    expect(existsSync(outputPath)).toBe(false);
    check.write();

    const written: unknown = JSON.parse(readFileSync(outputPath, "utf8"));
    expect(written).toEqual({
      samples: [
        { page: "docs/guide.mdx", rendering: "collie", line: 12, language: "ts" },
        { page: "docs/guide.mdx", rendering: "collie", line: 16, language: "tsx" },
        { page: "docs/guide.mdx", rendering: "collie", line: 20, language: "python" },
        { page: "docs/guide.mdx", rendering: "collie", line: 24, language: "rust" },
        { page: "docs/guide.mdx", rendering: "collie", line: 28, language: "console" },
        { page: "docs/guide.mdx", rendering: "collie", line: 32, language: "json" },
        { page: "docs/guide.mdx", rendering: "foxhound", line: 10, language: "ts" },
      ],
    });
  });

  test("counts published package README samples alongside docs pages in one list", () => {
    const repoRoot = makeTempDir();
    const outputPath = join(repoRoot, "language-check.json");

    const colliePkg = join(repoRoot, "sdks/typescript/collie");
    mkdirSync(colliePkg, { recursive: true });
    writeFileSync(join(colliePkg, "package.json"), '{"name":"@goodfetch/collie"}\n');
    writeFileSync(
      join(colliePkg, "README.md"),
      '# Collie\n\n```ts\nimport { Collie } from "@goodfetch/collie";\n```\n\n```text\noutput\n```\n',
    );

    const foxhoundPkg = join(repoRoot, "crates/foxhound/goodfetch-foxhound");
    mkdirSync(foxhoundPkg, { recursive: true });
    writeFileSync(join(foxhoundPkg, "Cargo.toml"), '[package]\nname = "goodfetch-foxhound"\n');
    writeFileSync(join(foxhoundPkg, "README.md"), "# Foxhound\n\n```rust\nlet x = 1;\n```\n");

    // Unpackaged directory with README is ignored.
    const unpackaged = join(repoRoot, "sdks/typescript/collie-extra");
    mkdirSync(unpackaged, { recursive: true });
    writeFileSync(join(unpackaged, "README.md"), "```ts\nconst x = 1;\n```\n");

    const check = createLanguageCheck({ docsDir: "/site/docs", repoRoot, outputPath });
    check.remarkPlugin()(
      { type: "root", children: [code("ts", 5)] },
      { path: "/site/docs/collie/guide.mdx" },
    );
    check.write();

    const written: unknown = JSON.parse(readFileSync(outputPath, "utf8"));
    expect(written).toEqual({
      samples: [
        {
          page: "crates/foxhound/goodfetch-foxhound/README.md",
          rendering: "foxhound",
          line: 3,
          language: "rust",
        },
        { page: "docs/guide.mdx", rendering: "collie", line: 5, language: "ts" },
        {
          page: "sdks/typescript/collie/README.md",
          rendering: "collie",
          line: 3,
          language: "ts",
        },
      ],
    });
  });

  test("fails when a published package README has a fenced block with no language", () => {
    const repoRoot = makeTempDir();
    const pkg = join(repoRoot, "sdks/python/collie");
    mkdirSync(pkg, { recursive: true });
    writeFileSync(join(pkg, "pyproject.toml"), '[project]\nname = "goodfetch-collie"\n');
    writeFileSync(join(pkg, "README.md"), "# Collie\n\n```\nno lang\n```\n");

    const check = createLanguageCheck({ docsDir: "/site/docs", repoRoot });
    expect(() => check.entries()).toThrow(
      "sdks/python/collie/README.md:3: a fenced block names no language; use `text` for output and prose",
    );
  });

  test("skips fixtures and hidden directories and counts 4-space indented README fences", () => {
    const repoRoot = makeTempDir();
    const fixturePkg = join(repoRoot, "crates/fixtures/goodfetch-collie");
    mkdirSync(fixturePkg, { recursive: true });
    writeFileSync(join(fixturePkg, "Cargo.toml"), '[package]\nname = "goodfetch-collie"\n');
    writeFileSync(join(fixturePkg, "README.md"), "# Ignored\n\n```rust\nfn x() {}\n```\n");

    const hiddenPkg = join(repoRoot, "sdks/python/.hidden/collie");
    mkdirSync(hiddenPkg, { recursive: true });
    writeFileSync(join(hiddenPkg, "pyproject.toml"), '[project]\nname = "goodfetch-collie"\n');
    writeFileSync(join(hiddenPkg, "README.md"), "# Hidden\n\n```python\npass\n```\n");

    const realPkg = join(repoRoot, "sdks/typescript/collie");
    mkdirSync(realPkg, { recursive: true });
    writeFileSync(join(realPkg, "package.json"), '{"name":"@goodfetch/collie"}');
    writeFileSync(
      join(realPkg, "README.md"),
      "# Collie\n\n1. Install:\n\n    ```ts\n    export const x = 1;\n    ```\n",
    );

    const check = createLanguageCheck({ docsDir: "/site/docs", repoRoot });
    expect(check.entries()).toEqual([
      {
        page: "sdks/typescript/collie/README.md",
        rendering: "collie",
        line: 5,
        language: "ts",
      },
    ]);
  });
});
