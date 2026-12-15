// Cross-platform build script for Goodfetch n8n community node packages
// (`@goodfetch/n8n-nodes-collie` and `@goodfetch/n8n-nodes-foxhound`).
//
// 1. Compiles the package with its local TypeScript compiler (`tsconfig.build.json`)
//    into `dist/` (CommonJS, as required by the n8n host).
// 2. Copies `.svg` icon assets from `credentials/` and `nodes/*/` into `dist/`.
// 3. Writes `dist/package.json` with `{"type":"commonjs"}` so Node treats the
//    compiled CommonJS files correctly under the workspace `"type": "module"` root.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

export interface BuildN8nOptions {
  readonly tscBin?: string | undefined;
}

export interface BuildN8nResult {
  readonly distDir: string;
  readonly copiedIcons: readonly string[];
  readonly distPackageJson: string;
}

function findTscBinary(packageDir: string, override?: string): string {
  if (override !== undefined) {
    return override;
  }
  let current = resolve(packageDir);
  while (true) {
    const candidate = join(current, "node_modules", "typescript", "bin", "tsc");
    if (existsSync(candidate)) {
      return candidate;
    }
    const parent = dirname(current);
    if (parent === current) {
      throw new Error(`Could not locate typescript/bin/tsc starting from ${packageDir}`);
    }
    current = parent;
  }
}

function copySvgDirectory(sourceDir: string, destDir: string): string[] {
  if (!existsSync(sourceDir)) {
    return [];
  }
  const copied: string[] = [];
  const entries = readdirSync(sourceDir, { withFileTypes: true }).toSorted((a, b) =>
    a.name < b.name ? -1 : a.name > b.name ? 1 : 0,
  );
  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith(".svg")) {
      continue;
    }
    mkdirSync(destDir, { recursive: true });
    const destPath = join(destDir, entry.name);
    copyFileSync(join(sourceDir, entry.name), destPath);
    copied.push(destPath);
  }
  return copied;
}

export function buildN8nPackage(packageDir: string, options: BuildN8nOptions = {}): BuildN8nResult {
  const root = resolve(packageDir);
  const tsconfigPath = join(root, "tsconfig.build.json");
  if (!existsSync(tsconfigPath)) {
    throw new Error(`Missing tsconfig.build.json in ${root}`);
  }

  const tscBin = findTscBinary(root, options.tscBin);
  execFileSync(process.execPath, [tscBin, "-p", tsconfigPath], {
    cwd: root,
    stdio: "inherit",
  });

  const distDir = join(root, "dist");
  const copiedIcons: string[] = [];

  const credentialIcons = copySvgDirectory(join(root, "credentials"), join(distDir, "credentials"));
  if (credentialIcons.length === 0) {
    throw new Error(`No credential .svg icons found under ${join(root, "credentials")}`);
  }
  copiedIcons.push(...credentialIcons);

  const nodesRoot = join(root, "nodes");
  let nodeIconCount = 0;
  if (existsSync(nodesRoot)) {
    const nodeDirs = readdirSync(nodesRoot, { withFileTypes: true }).toSorted((a, b) =>
      a.name < b.name ? -1 : a.name > b.name ? 1 : 0,
    );
    for (const dir of nodeDirs) {
      if (!dir.isDirectory()) {
        continue;
      }
      const icons = copySvgDirectory(join(nodesRoot, dir.name), join(distDir, "nodes", dir.name));
      nodeIconCount += icons.length;
      copiedIcons.push(...icons);
    }
  }
  if (nodeIconCount === 0) {
    throw new Error(`No node .svg icons found under ${nodesRoot}`);
  }

  mkdirSync(distDir, { recursive: true });
  const distPackageJson = join(distDir, "package.json");
  writeFileSync(distPackageJson, '{"type":"commonjs"}\n', "utf8");

  return { distDir, copiedIcons, distPackageJson };
}

function main(): void {
  const packageDir = process.argv[2] ?? process.cwd();
  buildN8nPackage(packageDir);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
