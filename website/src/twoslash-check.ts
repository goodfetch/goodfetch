// The docs build's `twoslash-check` remark plugin (ADR 0068, ADR 0097):
// type-checks every `ts` and `tsx` fenced block in each Product's rendering
// against that Product's packages on `STYLE.md`'s TypeScript 6 alias, strips
// Twoslash cut markers from the rendered code, and attaches hover info.
import { createRequire } from "node:module";
import { dirname, join, relative, sep } from "node:path";
import { createTwoslasher, type TS, type TwoslashInstance, type TwoslashReturn } from "twoslash";
import ts6 from "typescript-6";
import { visit, where, type MarkdownNode, type RemarkPlugin } from "./language-check.ts";
import { parseTwoslashHovers, type TwoslashHover } from "./twoslash-hovers.ts";

export { parseTwoslashHovers, type TwoslashHover };
export type ProductRendering = "collie" | "foxhound";

export interface TwoslashCodeNode extends MarkdownNode {
  type: "code";
  lang?: string | null | undefined;
  value?: string | undefined;
  data?: {
    hProperties?: Record<string, unknown> | undefined;
    twoslashHovers?: TwoslashHover[] | undefined;
    [key: string]: unknown;
  };
}

export interface TwoslashCheckOptions {
  /** Absolute path to the rendered docs root (e.g. `target/docs-site/source/docs`). */
  docsDir: string;
  /** Absolute path to the repository root holding `sdks/typescript/`. */
  repoRoot: string;
}

const require = createRequire(import.meta.url);
const NAMES_META_PATTERN = /(?:^|\s)goodfetch-names=(collie|foxhound)(?=\s|$)/;

function ts6LibDirectory(): string {
  return join(dirname(require.resolve("typescript-6/package.json")), "lib");
}

function productForPath(docsDir: string, filePath: string): ProductRendering {
  const rel = relative(docsDir, filePath).split(sep).join("/");
  if (rel.startsWith("foxhound/")) {
    return "foxhound";
  }
  return "collie";
}

/**
 * Reads and strips a `goodfetch-names=<product>` meta token propagated by
 * `xtask docs-site render` for `{/* names: <product> *\/}` parts (ADR 0097).
 */
function takeNamedProduct(node: MarkdownNode): ProductRendering | undefined {
  if (typeof node.meta !== "string") {
    return undefined;
  }
  const match = NAMES_META_PATTERN.exec(node.meta);
  if (match === null) {
    return undefined;
  }
  const named: ProductRendering = match[1] === "foxhound" ? "foxhound" : "collie";
  const cleaned = node.meta.replace(NAMES_META_PATTERN, " ").trim();
  node.meta = cleaned === "" ? null : cleaned;
  return named;
}

function productPaths(repoRoot: string, product: ProductRendering): Record<string, string[]> {
  const shared: Record<string, string[]> = {
    "@goodfetch/collie-client": [join(repoRoot, "sdks/typescript/collie-client/src/index.ts")],
  };
  if (product === "foxhound") {
    return {
      ...shared,
      "@goodfetch/foxhound": [join(repoRoot, "sdks/typescript/foxhound/src/index.ts")],
      "@goodfetch/foxhound/testing": [join(repoRoot, "sdks/typescript/foxhound/src/testing.ts")],
      "@goodfetch/foxhound/generated": [
        join(repoRoot, "sdks/typescript/foxhound/src/generated/index.ts"),
      ],
    };
  }
  return {
    ...shared,
    "@goodfetch/collie": [join(repoRoot, "sdks/typescript/collie/src/index.ts")],
    "@goodfetch/collie/testing": [join(repoRoot, "sdks/typescript/collie/src/testing.ts")],
  };
}

function isTsModule(value: unknown): value is TS {
  return typeof value === "object" && value !== null && "createProgram" in value;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function buildTwoslasher(repoRoot: string, product: ProductRendering): TwoslashInstance {
  // `twoslash` types `tsModule` against the workspace's `typescript` package,
  // while STYLE.md keeps `typescript-6` (`npm:typescript@6.0.3`) as the
  // compiler-API alias for Twoslash.
  const candidate: unknown = ts6;
  if (!isTsModule(candidate)) {
    throw new Error("typescript-6 does not expose the TypeScript compiler API");
  }
  return createTwoslasher({
    tsModule: candidate,
    tsLibDirectory: ts6LibDirectory(),
    vfsRoot: join(repoRoot, "sdks/typescript", product),
    compilerOptions: {
      strict: true,
      target: ts6.ScriptTarget.ESNext,
      module: ts6.ModuleKind.ESNext,
      moduleResolution: ts6.ModuleResolutionKind.Bundler,
      jsx: ts6.JsxEmit.ReactJSX,
      noEmit: true,
      skipLibCheck: true,
      types: ["node"],
      typeRoots: [
        join(repoRoot, "website/node_modules/@types"),
        join(repoRoot, "node_modules/@types"),
      ],
      paths: productPaths(repoRoot, product),
    },
  });
}

function extractHovers(result: TwoslashReturn): TwoslashHover[] {
  return result.hovers.map((hover) => ({
    text: hover.text,
    ...(hover.docs !== undefined ? { docs: hover.docs } : {}),
    line: hover.line,
    character: hover.character,
    length: hover.length,
    target: hover.target,
  }));
}

/**
 * Creates the `twoslash-check` remark plugin that type-checks every `ts` and
 * `tsx` code block against the active Product's SDK packages (or the named
 * Product inside `{/* names: <product> *\/}` parts) and attaches rendered
 * Twoslash hover data to each checked block.
 */
export function createTwoslashCheck(options: TwoslashCheckOptions): RemarkPlugin {
  const instances = new Map<ProductRendering, TwoslashInstance>();
  const getInstance = (product: ProductRendering): TwoslashInstance => {
    const existing = instances.get(product);
    if (existing !== undefined) {
      return existing;
    }
    const created = buildTwoslasher(options.repoRoot, product);
    instances.set(product, created);
    return created;
  };

  return () => (tree, file) => {
    const pageProduct = productForPath(options.docsDir, file.path);
    visit(tree, (node) => {
      if (node.type !== "code") {
        return;
      }
      const namedProduct = takeNamedProduct(node);
      const lang = (node.lang ?? "").trim();
      if (lang !== "ts" && lang !== "tsx") {
        return;
      }
      const product = namedProduct ?? pageProduct;
      const source = node.value ?? "";
      const twoslash = getInstance(product);
      let result: TwoslashReturn;
      try {
        result = twoslash(source, lang);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        throw new Error(
          `${where(file, node)} (${product} rendering): Twoslash type-check failed:\n${message}`,
          { cause: error },
        );
      }
      if (result.errors.length > 0) {
        const details = result.errors.map((err) => `TS${err.code}: ${err.text}`).join("\n");
        throw new Error(
          `${where(file, node)} (${product} rendering): Twoslash type-check failed:\n${details}`,
        );
      }
      const hovers = extractHovers(result);
      node.value = result.code;
      const existingData = node.data ?? {};
      const existingProps = isRecord(existingData["hProperties"])
        ? existingData["hProperties"]
        : {};
      node.data = {
        ...existingData,
        twoslashHovers: hovers,
        hProperties: {
          ...existingProps,
          "data-twoslash-hovers": JSON.stringify(hovers),
        },
      };
    });
  };
}
