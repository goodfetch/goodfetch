// Builds the docs site once per Playwright run, before any test of the
// `docs-site` projects starts (TESTING.md, Docs site): the render of
// `docs/`, then every kept version, into `target/docs-site/build/`. A build
// that fails, on a broken link or a page without its `.md` twin, fails this
// setup, and the site's tests do not run.
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test as setup } from "@playwright/test";

setup("build the docs site", () => {
  setup.setTimeout(300_000);
  const root = `${import.meta.dirname}/../..`;
  if (!existsSync(join(root, "target/docs-samples/manifest.json"))) {
    execFileSync("cargo", ["run", "--quiet", "--bin", "xtask", "--", "docs-samples", "extract"], {
      cwd: root,
      stdio: "inherit",
    });
  }
  execFileSync("pnpm", ["--filter", "@goodfetch/website", "run", "build"], {
    cwd: root,
    stdio: "inherit",
  });
  execFileSync(
    "cargo",
    [
      "run",
      "--quiet",
      "--bin",
      "xtask",
      "--",
      "docs-samples",
      "check",
      "--language-check",
      "target/docs-site/language-check.json",
    ],
    {
      cwd: root,
      stdio: "inherit",
    },
  );
});
