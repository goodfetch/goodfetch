// The docs build's `language-check` remark plugin (ADR 0068, ADR 0097):
// fails on any fenced code block with an empty info string — including inside
// MDX components such as `<Tabs>` / `<TabItem>` — and writes the list of
// sample blocks it saw so `xtask docs-samples check` can compare the build's
// count against `target/docs-samples/manifest.json`.
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, relative, sep } from "node:path";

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
  // Generated reference and API pages live under `<product>/reference/` and
  // `<product>/api/` and are not source pages in `docs/`.
  if (pageRel.startsWith("reference/") || pageRel.startsWith("api/")) {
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

function packageProduct(pkgDir: string): "collie" | "foxhound" | undefined {
  const words = new Set(pkgDir.split(/[/\-_]/));
  if (words.has("foxhound")) {
    return "foxhound";
  }
  if (words.has("collie")) {
    return "collie";
  }
  return undefined;
}

function walkPackageReadmes(
  repoRoot: string,
  dir: string,
  found: { relPath: string; absPath: string; product: "collie" | "foxhound" }[],
): void {
  const entries = readdirSync(dir, { withFileTypes: true });
  const names = new Set(entries.map((entry) => entry.name));
  if (names.has("README.md") && PACKAGE_MANIFESTS.some((manifest) => names.has(manifest))) {
    const pkgRel = relative(repoRoot, dir).split(sep).join("/");
    const product = packageProduct(pkgRel);
    if (product !== undefined) {
      found.push({
        relPath: `${pkgRel}/README.md`,
        absPath: join(dir, "README.md"),
        product,
      });
    }
  }
  for (const entry of entries) {
    if (entry.isDirectory() && !entry.name.startsWith(".") && !SKIP_DIRS.has(entry.name)) {
      walkPackageReadmes(repoRoot, join(dir, entry.name), found);
    }
  }
}

function scanFencedBlocks(
  relPath: string,
  rendering: "collie" | "foxhound",
  text: string,
): LanguageCheckEntry[] {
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
        `${relPath}:${lineNumber}: a fenced block names no language; use \`text\` for output and prose`,
      );
    }
    const spaceIdx = info.search(/\s/);
    const lang = spaceIdx === -1 ? info : info.slice(0, spaceIdx);
    const meta = spaceIdx === -1 ? undefined : info.slice(spaceIdx + 1).trim();
    if (isSampleBlock(lang, meta)) {
      entries.push({
        page: relPath,
        rendering,
        line: lineNumber,
        language: lang,
      });
    }
  }
  return entries;
}

function scanPackageReadmes(repoRoot: string): LanguageCheckEntry[] {
  const readmes: { relPath: string; absPath: string; product: "collie" | "foxhound" }[] = [];
  for (const folder of PACKAGE_FOLDERS) {
    const abs = join(repoRoot, folder);
    if (existsSync(abs)) {
      walkPackageReadmes(repoRoot, abs, readmes);
    }
  }
  const entries: LanguageCheckEntry[] = [];
  for (const readme of readmes) {
    const text = readFileSync(readme.absPath, "utf8");
    entries.push(...scanFencedBlocks(readme.relPath, readme.product, text));
  }
  return entries;
}

function walkDocsSection(
  docsDir: string,
  dir: string,
  rendering: "collie" | "foxhound",
  seen: ReadonlySet<string>,
  found: LanguageCheckEntry[],
): void {
  const entries = readdirSync(dir, { withFileTypes: true });
  for (const entry of entries) {
    if (entry.name.startsWith(".")) {
      continue;
    }
    const absPath = join(dir, entry.name);
    if (entry.isDirectory()) {
      const rel = relative(docsDir, absPath).split(sep).join("/");
      const pageRel = rel.slice(rendering.length + 1);
      if (pageRel === "reference" || pageRel === "api") {
        continue;
      }
      walkDocsSection(docsDir, absPath, rendering, seen, found);
      continue;
    }
    if (!entry.name.endsWith(".md") && !entry.name.endsWith(".mdx")) {
      continue;
    }
    if (seen.has(absPath)) {
      continue;
    }
    const mapped = mapDocPath(docsDir, absPath);
    if (mapped === undefined) {
      continue;
    }
    const text = readFileSync(absPath, "utf8");
    found.push(...scanFencedBlocks(mapped.page, mapped.rendering, text));
  }
}

function scanCachedDocs(docsDir: string, seen: ReadonlySet<string>): LanguageCheckEntry[] {
  const found: LanguageCheckEntry[] = [];
  for (const rendering of ["collie", "foxhound"] as const) {
    const sectionDir = join(docsDir, rendering);
    if (existsSync(sectionDir)) {
      walkDocsSection(docsDir, sectionDir, rendering, seen, found);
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
