import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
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
});
