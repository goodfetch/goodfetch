// The docs build's remark plugin that fails what Docusaurus only warns about
// (TESTING.md, Docs site; ADR 0068):
// - `directivesUsed`, a directive no plugin rendered, such as a mistyped
//   admonition, which Docusaurus 3.10 logs and prints as text. It runs among
//   the `remarkPlugins`, after the admonitions plugin.

import { visit, where, type MarkdownFile, type MarkdownNode } from "./language-check.ts";

type Transformer = (tree: MarkdownNode, file: MarkdownFile) => void;

const markers: Record<string, string> = {
  containerDirective: ":::",
  leafDirective: "::",
  textDirective: ":",
};

/**
 * Throws on the first directive no plugin rendered. A text directive with no
 * label or attributes, such as the `:30` of `10:30`, is text, as Docusaurus
 * reads it.
 */
export function directivesUsed(): Transformer {
  return (tree, file) => {
    visit(tree, (node) => {
      const marker = markers[node.type];
      if (marker === undefined || node.data !== undefined) {
        return;
      }
      const bare =
        node.type === "textDirective" &&
        Object.keys(node.attributes ?? {}).length === 0 &&
        (node.children ?? []).length === 0;
      if (!bare) {
        throw new Error(
          `${where(file, node)}: the directive \`${marker}${node.name ?? ""}\` is unused; no plugin renders it`,
        );
      }
    });
  };
}
