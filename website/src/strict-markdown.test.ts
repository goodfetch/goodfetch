// Fenced-block language validation is covered end-to-end by language-check.test.ts.
import { describe, expect, test } from "vitest";
import { directivesUsed } from "./strict-markdown.ts";

const file = { path: "collie/runs.md" };
const at = (line: number) => ({ start: { line } });

describe("directivesUsed", () => {
  test("passes the directives a plugin handled and a bare text directive", () => {
    const tree = {
      type: "root",
      children: [
        { type: "containerDirective", name: "note", data: { hName: "admonition" }, children: [] },
        { type: "paragraph", children: [{ type: "textDirective", name: "30", children: [] }] },
      ],
    };

    expect(() => directivesUsed()(tree, file)).not.toThrow();
  });

  test("fails on a directive no plugin handled, naming its page and line", () => {
    const tree = {
      type: "root",
      children: [{ type: "containerDirective", name: "nota", children: [], position: at(7) }],
    };

    expect(() => directivesUsed()(tree, file)).toThrow(
      "collie/runs.md:7: the directive `:::nota` is unused; no plugin renders it",
    );
  });
});
