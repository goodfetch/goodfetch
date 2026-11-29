// The docs build's `language-check` remark plugin (ADR 0068, ADR 0097):
// fails on any fenced code block with an empty info string — including inside
// MDX components such as `<Tabs>` / `<TabItem>` — and writes the list of
// sample blocks it saw so `xtask docs-samples check` can compare the build's
// count against `target/docs-samples/manifest.json`.
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, relative, sep } from "node:path";

export interface MarkdownNode {
  type: string;
  lang?: string | null | undefined;
  meta?: string | null | undefined;
  value?: string | undefined;
  name?: string | undefined;
  attributes?: Record<string, unknown> | null | undefined;
  data?: Record<string, unknown> | undefined;
  position?: { start: { line: number } } | undefined;
  children?: MarkdownNode[] | undefined;
}

export interface MarkdownFile {
  path: string;
}

export type RemarkTransformer = (tree: MarkdownNode, file: MarkdownFile) => void;
export type RemarkPlugin = () => RemarkTransformer;

export interface LanguageCheckEntry {
  page: string;
  rendering: "collie" | "foxhound";
  line: number;
  language: string;
}

export interface LanguageCheckList {
  samples: LanguageCheckEntry[];
}

export interface LanguageCheckOptions {
  /** Absolute path to the rendered docs root (e.g. `target/docs-site/source/docs`). */
  docsDir?: string | undefined;
  /** When set, writes the sorted JSON list of seen sample blocks to this path. */
  outputPath?: string | undefined;
}

export interface LanguageCheckController {
  remarkPlugin: RemarkPlugin;
  entries: () => LanguageCheckEntry[];
  write: () => void;
}

const SAMPLE_LANGUAGES = new Set(["ts", "tsx", "python", "rust", "console"]);

/** Walks a Markdown/MDX AST depth-first, calling `each` on every node. */
export function visit(node: MarkdownNode, each: (node: MarkdownNode) => void): void {
  each(node);
  for (const child of node.children ?? []) {
    visit(child, each);
  }
}

/** Formats a `path:line` diagnostic location for a Markdown AST node. */
export function where(file: MarkdownFile, node: MarkdownNode): string {
  return `${file.path}:${node.position?.start.line ?? 0}`;
}

function infoMarkers(meta: string | null | undefined): string[] {
  if (meta === null || meta === undefined || meta.trim() === "") {
    return [];
  }
  const words: string[] = [];
  let current = "";
  let quoted = false;
  for (const ch of meta) {
    if (ch === '"') {
      quoted = !quoted;
      current += ch;
    } else if (/\s/.test(ch) && !quoted) {
      if (current.length > 0) {
        words.push(current);
        current = "";
      }
    } else {
      current += ch;
    }
  }
  if (current.length > 0) {
    words.push(current);
  }
  return words.filter((word) => !word.includes("=") && !word.startsWith("{"));
}

function isSampleBlock(lang: string, meta: string | null | undefined): boolean {
  if (SAMPLE_LANGUAGES.has(lang)) {
    return true;
  }
  if (lang === "json") {
    return infoMarkers(meta).includes("mcp-request");
  }
  return false;
}

function mapDocPath(
  docsDir: string | undefined,
  filePath: string,
): { page: string; rendering: "collie" | "foxhound" } | undefined {
  if (docsDir === undefined) {
    return undefined;
  }
  const rel = relative(docsDir, filePath).split(sep).join("/");
  if (rel.startsWith("../") || rel === "..") {
    return undefined;
  }
  const slash = rel.indexOf("/");
  if (slash === -1) {
    return undefined;
  }
  const section = rel.slice(0, slash);
  if (section !== "collie" && section !== "foxhound") {
    return undefined;
  }
  const pageRel = rel.slice(slash + 1);
  // Generated reference pages live under `<product>/reference/` and are not
  // source pages in `docs/`.
  if (pageRel.startsWith("reference/")) {
    return undefined;
  }
  return {
    page: `docs/${pageRel}`,
    rendering: section,
  };
}

function compareEntries(a: LanguageCheckEntry, b: LanguageCheckEntry): number {
  return (
    a.page.localeCompare(b.page) ||
    a.rendering.localeCompare(b.rendering) ||
    a.line - b.line ||
    a.language.localeCompare(b.language)
  );
}

/**
 * Creates a `language-check` remark plugin and collector. Each file's fenced
 * blocks are validated for a non-empty language; sample blocks are recorded and
 * flushed to `outputPath` when configured.
 */
export function createLanguageCheck(options: LanguageCheckOptions = {}): LanguageCheckController {
  const byFile = new Map<string, LanguageCheckEntry[]>();

  const entries = (): LanguageCheckEntry[] => [...byFile.values()].flat().toSorted(compareEntries);

  const write = (): void => {
    if (options.outputPath === undefined) {
      return;
    }
    const list: LanguageCheckList = { samples: entries() };
    mkdirSync(dirname(options.outputPath), { recursive: true });
    writeFileSync(options.outputPath, `${JSON.stringify(list, null, 2)}\n`);
  };

  const remarkPlugin: RemarkPlugin = () => (tree, file) => {
    const mapped = mapDocPath(options.docsDir, file.path);
    const found: LanguageCheckEntry[] = [];
    visit(tree, (node) => {
      if (node.type !== "code") {
        return;
      }
      const lang = (node.lang ?? "").trim();
      if (lang === "") {
        throw new Error(
          `${where(file, node)}: a fenced block names no language; use \`text\` for output and prose`,
        );
      }
      if (mapped !== undefined && isSampleBlock(lang, node.meta)) {
        found.push({
          page: mapped.page,
          rendering: mapped.rendering,
          line: node.position?.start.line ?? 0,
          language: lang,
        });
      }
    });
    if (mapped !== undefined) {
      byFile.set(file.path, found);
    }
  };

  return { remarkPlugin, entries, write };
}
