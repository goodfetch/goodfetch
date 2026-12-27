// The docs build's `language-check` remark plugin (ADR 0068, ADR 0097):
// fails on any fenced code block with an empty info string — including inside
// MDX components such as `<Tabs>` / `<TabItem>` — and writes the list of
// sample blocks it saw so `xtask docs-samples check` can compare the build's
// count against `target/docs-samples/manifest.json`.
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, relative, sep } from "node:path";
import { products, sectionOf, type ProductKey } from "./product-switch.ts";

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
  rendering: ProductKey;
  line: number;
  language: string;
}

export interface LanguageCheckList {
  samples: LanguageCheckEntry[];
}

export interface LanguageCheckOptions {
  /** Absolute path to the rendered docs root (e.g. `target/docs-site/source/docs`). */
  docsDir?: string | undefined;
  /**
   * Optional repository root used to scan published package READMEs alongside
   * docs pages so `language-check.json` holds one unified list (ADR 0097, issue 150).
   */
  repoRoot?: string | undefined;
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

type SamplePage = Pick<LanguageCheckEntry, "page" | "rendering">;

function mapDocPath(docsDir: string | undefined, filePath: string): SamplePage | undefined {
  if (docsDir === undefined) {
    return undefined;
  }
  const rel = relative(docsDir, filePath).split(sep).join("/");
  const rendering = sectionOf(rel);
  if (rendering === undefined) {
    return undefined;
  }
  const page = rel.slice(rendering.length + 1);
  // Only top-level reference and API directories are generated.
  const [section] = page.split("/", 1);
  if (section === "reference" || section === "api") {
    return undefined;
  }
  return { page: `docs/${page}`, rendering };
}

function compareEntries(a: LanguageCheckEntry, b: LanguageCheckEntry): number {
  return (
    a.page.localeCompare(b.page) ||
    a.rendering.localeCompare(b.rendering) ||
    a.line - b.line ||
    a.language.localeCompare(b.language)
  );
}

const PACKAGE_FOLDERS = ["sdks", "adapters", "integrations", "crates"] as const;
const PACKAGE_MANIFESTS = ["package.json", "pyproject.toml", "Cargo.toml"] as const;
const SKIP_DIRS = new Set([
  "node_modules",
  "target",
  ".git",
  ".venv",
  "__pycache__",
  "dist",
  "fixtures",
]);

function packageProduct(pkgDir: string): ProductKey | undefined {
  const words = new Set(pkgDir.split(/[/\-_]/));
  if (words.has("foxhound")) {
    return "foxhound";
  }
  if (words.has("collie")) {
    return "collie";
  }
  return undefined;
}

function scanFencedBlocks(source: SamplePage, text: string): LanguageCheckEntry[] {
  const entries: LanguageCheckEntry[] = [];
  let open: { char: string; length: number } | undefined;
  const lines = text.split(/\r?\n/);
  for (let index = 0; index < lines.length; index++) {
    const line = lines[index] ?? "";
    const trimmed = line.trimStart();
    if (open !== undefined) {
      let count = 0;
      while (count < trimmed.length && trimmed[count] === open.char) {
        count++;
      }
      if (count >= open.length && trimmed.slice(count).trim() === "") {
        open = undefined;
      }
      continue;
    }
    const ch = trimmed[0];
    if (ch !== "`" && ch !== "~") {
      continue;
    }
    let count = 0;
    while (count < trimmed.length && trimmed[count] === ch) {
      count++;
    }
    if (count < 3) {
      continue;
    }
    const info = trimmed.slice(count).trim();
    if (ch === "`" && info.includes("`")) {
      continue;
    }
    open = { char: ch, length: count };
    const lineNumber = index + 1;
    if (info === "") {
      throw new Error(
        `${source.page}:${lineNumber}: a fenced block names no language; use \`text\` for output and prose`,
      );
    }
    const spaceIdx = info.search(/\s/);
    const lang = spaceIdx === -1 ? info : info.slice(0, spaceIdx);
    const meta = spaceIdx === -1 ? undefined : info.slice(spaceIdx + 1).trim();
    if (isSampleBlock(lang, meta)) {
      entries.push({
        ...source,
        line: lineNumber,
        language: lang,
      });
    }
  }
  return entries;
}

function scanPackageReadmes(repoRoot: string): LanguageCheckEntry[] {
  const found: LanguageCheckEntry[] = [];

  function walk(dir: string): void {
    const entries = readdirSync(dir, { withFileTypes: true });
    const names = new Set(entries.map((entry) => entry.name));
    if (names.has("README.md") && PACKAGE_MANIFESTS.some((manifest) => names.has(manifest))) {
      const pkgRel = relative(repoRoot, dir).split(sep).join("/");
      const rendering = packageProduct(pkgRel);
      if (rendering !== undefined) {
        const text = readFileSync(join(dir, "README.md"), "utf8");
        found.push(...scanFencedBlocks({ page: `${pkgRel}/README.md`, rendering }, text));
      }
    }
    for (const entry of entries) {
      if (entry.isDirectory() && !entry.name.startsWith(".") && !SKIP_DIRS.has(entry.name)) {
        walk(join(dir, entry.name));
      }
    }
  }

  for (const folder of PACKAGE_FOLDERS) {
    const dir = join(repoRoot, folder);
    if (existsSync(dir)) {
      walk(dir);
    }
  }
  return found;
}

function scanCachedDocs(docsDir: string, seen: ReadonlySet<string>): LanguageCheckEntry[] {
  const found: LanguageCheckEntry[] = [];

  function walk(dir: string): void {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (entry.name.startsWith(".")) {
        continue;
      }
      const path = join(dir, entry.name);
      const mapped = mapDocPath(docsDir, path);
      if (mapped === undefined) {
        continue;
      }
      if (entry.isDirectory()) {
        walk(path);
      } else if (!seen.has(path) && /\.mdx?$/.test(entry.name)) {
        found.push(...scanFencedBlocks(mapped, readFileSync(path, "utf8")));
      }
    }
  }

  for (const product of products) {
    const dir = join(docsDir, product);
    if (existsSync(dir)) {
      walk(dir);
    }
  }
  return found;
}

/**
 * Creates a `language-check` remark plugin and collector. Each file's fenced
 * blocks are validated for a non-empty language; sample blocks are recorded and
 * flushed to `outputPath` when configured. When `repoRoot` is set, published
 * package READMEs are scanned and included in the same list (ADR 0097).
 */
export function createLanguageCheck(options: LanguageCheckOptions = {}): LanguageCheckController {
  const byFile = new Map<string, LanguageCheckEntry[]>();

  const entries = (): LanguageCheckEntry[] => {
    const cachedDocsEntries =
      options.docsDir !== undefined && existsSync(options.docsDir)
        ? scanCachedDocs(options.docsDir, new Set(byFile.keys()))
        : [];
    const readmeEntries =
      options.repoRoot === undefined ? [] : scanPackageReadmes(options.repoRoot);
    return [...byFile.values(), cachedDocsEntries, readmeEntries].flat().toSorted(compareEntries);
  };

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
          ...mapped,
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
