// Builds the docs site once per Playwright run, before any test of the
// `docs-site` projects starts (TESTING.md, Docs site): the render of
// `docs/`, then every kept version, into `target/docs-site/build/`. A build
// that fails, on a broken link or a page without its `.md` twin, fails this
// setup, and the site's tests do not run.
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test as setup } from "@playwright/test";
import { resolvePnpmCommand } from "../src/pnpm-command.ts";

setup("build the docs site", () => {
  setup.setTimeout(300_000);
  const root = `${import.meta.dirname}/../..`;
  if (!existsSync(join(root, "target/docs-samples/manifest.json"))) {
    execFileSync("cargo", ["run", "--quiet", "--bin", "xtask", "--", "docs-samples", "extract"], {
      cwd: root,
      stdio: "inherit",
    });
  }
  const pnpmBuild = resolvePnpmCommand(["--filter", "@goodfetch/website", "run", "build"]);
  if (pnpmBuild.shell) {
    execFileSync(pnpmBuild.command, {
      cwd: root,
      stdio: "inherit",
      shell: true,
    });
  } else {
    execFileSync(pnpmBuild.command, [...pnpmBuild.args], {
      cwd: root,
      stdio: "inherit",
      shell: false,
    });
  }
  // Inside a split non-Rust gate DAG (`S4`, spec #4312 / #4333), Vitest and
  // pytest may run concurrently with Playwright while reading/writing
  // `target/docs-samples/`, and the dedicated `docs-samples-check` DAG node
  // runs after all runners finish; skip inline checks here so sibling runners
  // never race on `target/docs-samples/`.
  if (process.env["GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK"] === "1") {
    return;
  }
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
