// Stages website bundle-budget artifacts (`target/docs-site/budget/*`) from
// the built Docusaurus site for `.size-limit.json`. Builds the website first
// if `target/docs-site/build` or `website/.docusaurus/client-manifest.json`
// does not exist yet.
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { prepareWebsiteBudgets } from "../src/bundle-budgets.ts";
import { resolvePnpmCommand } from "../src/pnpm-command.ts";

const websiteDir = resolve(fileURLToPath(new URL("..", import.meta.url)));
const repoRoot = resolve(websiteDir, "..");
const buildDir = join(repoRoot, "target", "docs-site", "build");
const docusaurusDir = join(websiteDir, ".docusaurus");
const budgetDir = join(repoRoot, "target", "docs-site", "budget");

const hasBuiltSite =
  existsSync(join(buildDir, "index.html")) &&
  existsSync(join(docusaurusDir, "client-manifest.json")) &&
  existsSync(join(docusaurusDir, "routesChunkNames.json"));

if (!hasBuiltSite) {
  const pnpmBuild = resolvePnpmCommand(["--filter", "@goodfetch/website", "run", "build:site"]);
  const build = pnpmBuild.shell
    ? spawnSync(pnpmBuild.command, {
        cwd: repoRoot,
        stdio: "inherit",
        shell: true,
      })
    : spawnSync(pnpmBuild.command, [...pnpmBuild.args], {
        cwd: repoRoot,
        stdio: "inherit",
        shell: false,
      });
  if (build.error !== undefined) {
    throw build.error;
  }
  if (build.status !== 0) {
    process.exit(build.status ?? 1);
  }
}

prepareWebsiteBudgets({ buildDir, docusaurusDir, budgetDir });
