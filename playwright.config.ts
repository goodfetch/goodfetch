// Playwright Test for the whole pnpm workspace (TESTING.md: No retries and
// Time budgets; ADRs 0064 and 0068). Its tests run above the Quick suite, so
// they take its caps: slow after 30 s, killed at 5 min.
//
// Screenshot tests (`*.visual.spec.ts`) form the `visual` project, which
// test support's shared visual config gives only inside the pinned Playwright
// image (ADR 0073; ci/visual/). No suite writes a Reference screenshot; only
// the `update-screenshots` workflow does.
//
// A test declares a Feature with a `covers` annotation (ADR 0072). The
// configuration reads the Feature inventory, validated against its schema,
// and passes its IDs as `metadata.features`, so test support's `test` fails a
// test whose annotation names an unknown Feature.
import { sep } from "node:path";
import { sharedPlaywrightInvariants, type ServedOptions } from "@goodfetch/test-support/playwright";
import { resolvePlaywrightWorkers } from "@goodfetch/test-support/runner-grants";
import { defineConfig, type PlaywrightTestConfig } from "@playwright/test";
import { PLAYWRIGHT_VISUAL_TESTS, visualConfig } from "@goodfetch/test-support/visual-config";

// Playwright matches a glob against a test file's absolute path, from any
// folder (it prefixes `**/`), so a glob of a folder at the repository's root
// would also ignore a checkout inside such a folder (a worktree under
// `.claude/`): those folders are matched from the root, as a pattern.
const root = import.meta.dirname
  .split(sep)
  .join("/")
  .replaceAll(/[.*+?^${}()|[\]\\]/g, "\\$&");
const ignored = [
  "**/node_modules/**",
  "**/fixtures/**",
  new RegExp(`^${root}/(?:\\.[^/]+|rnd|ci/proofs)/`),
];

// The docs site's tests (`website/tests/`) read the built site, which their
// setup project builds once per run before any of them starts, every kept
// version included (TESTING.md, Docs site). In merge gates (`N3`, #4340), the
// dedicated `docs-site-build` gate step builds the site first and sets
// `GOODFETCH_DOCS_SITE_PREBUILT=1` so Playwright skips rebuilding inside setup,
// while ad-hoc local Playwright runs leave it unset and auto-build as before.
// When `GOODFETCH_DOCS_AXE_SEPARATE=1` is set outside the Release suite, the
// dedicated `docs-site-axe` gate step owns the 32 axe shards on Chromium so
// `docs-site` skips duplicating them. Only their own projects run them, on
// Chromium, and in the Release suite on Firefox and WebKit too, but for the
// link check, which opens no browser.
const docsSiteTests = new RegExp(`^${root}/website/tests/[^/]+\\.spec\\.ts$`);
const docsSiteBuild = new RegExp(`^${root}/website/tests/build\\.setup\\.ts$`);
const docsSiteLinks = new RegExp(`^${root}/website/tests/links\\.spec\\.ts$`);
const docsSiteAxe = new RegExp(`^${root}/website/tests/pages-axe\\.spec\\.ts$`);
const docsSitePrebuilt = process.env["GOODFETCH_DOCS_SITE_PREBUILT"] === "1";
const excludeDocsSite =
  process.env["GOODFETCH_EXCLUDE_DOCS_SITE"] === "1" &&
  process.env["GOODFETCH_TEST_SUITE"] === "release";
const docsAxeSeparate =
  process.env["GOODFETCH_DOCS_AXE_SEPARATE"] === "1" &&
  process.env["GOODFETCH_TEST_SUITE"] !== "release";
const docsLinksSeparate =
  process.env["GOODFETCH_DOCS_LINKS_SEPARATE"] === "1" &&
  process.env["GOODFETCH_TEST_SUITE"] !== "release";
const docsSiteProjects = (browserNames: readonly ("chromium" | "firefox" | "webkit")[]) =>
  browserNames.map((browserName) => ({
    name: browserName === "chromium" ? "docs-site" : `docs-site-${browserName}`,
    testDir: "website/tests",
    testMatch: docsSiteTests,
    testIgnore: [
      PLAYWRIGHT_VISUAL_TESTS,
      ...(browserName !== "chromium" || docsLinksSeparate ? [docsSiteLinks] : []),
      ...(browserName === "chromium" && docsAxeSeparate ? [docsSiteAxe] : []),
    ],
    dependencies: docsSitePrebuilt ? [] : ["docs-site-build"],
    use: { browserName },
  }));

// The Release suite runs every test on every browser Playwright ships; the
// Pre-merge suite on Chromium alone (TESTING.md, Browsers). Its translation
// project reruns the served tests with test support's translation-emulation
// script on every page, which wraps each new text node in `<font>` as page
// translators do; they must still pass, with no uncaught error (ADR 0073).
// Its elsewhere project reruns them in a browser whose locale and time zone
// are Turkish and Nepal's, whose offset is a quarter hour (ADR 0073): no
// test asserts formatted text, so each passes there as it does here.
//
// A project of this configuration takes Playwright's own options as well as
// the served fixtures' (`Project<ServedOptions>` alone drops Playwright's).
type ServedProject = NonNullable<PlaywrightTestConfig<ServedOptions>["projects"]>[number];
const releaseProjects: ServedProject[] =
  process.env["GOODFETCH_TEST_SUITE"] === "release"
    ? [
        ...(["firefox", "webkit"] as const).map((browserName) => ({
          name: browserName,
          testIgnore: [...ignored, PLAYWRIGHT_VISUAL_TESTS, docsSiteTests],
          use: { browserName },
        })),
        {
          name: "translation",
          testIgnore: [...ignored, PLAYWRIGHT_VISUAL_TESTS, docsSiteTests],
          use: { translationEmulation: true },
        },
        {
          name: "elsewhere",
          testIgnore: [...ignored, PLAYWRIGHT_VISUAL_TESTS, docsSiteTests],
          use: { locale: "tr-TR", timezoneId: "Asia/Kathmandu" },
        },
        ...(excludeDocsSite ? [] : docsSiteProjects(["firefox", "webkit"])),
      ]
    : [];

// The docs site's Live checks (`website/tests/live/*.live.ts`; ADR 0068),
// which reach other sites, run only when `GOODFETCH_TEST_SUITE` is `live`:
// `docs-external-links` over the built site, `docs-deploy-smoke` over the
// deployed one, which needs no build. Their workflow uploads Playwright's
// JUnit file under the `live` tier.
const liveProjects: ServedProject[] =
  process.env["GOODFETCH_TEST_SUITE"] === "live"
    ? [
        {
          name: "docs-external-links",
          testDir: "website/tests",
          testMatch: new RegExp(`^${root}/website/tests/live/external-links\\.live\\.ts$`),
          dependencies: docsSitePrebuilt ? [] : ["docs-site-build"],
        },
        {
          name: "docs-deploy-smoke",
          testDir: "website/tests",
          testMatch: new RegExp(`^${root}/website/tests/live/deploy-smoke\\.live\\.ts$`),
        },
      ]
    : [];

const visual = visualConfig.playwright(process.env, { ignore: ignored });

const baseInvariants = sharedPlaywrightInvariants({
  repoRoot: import.meta.dirname,
  junitOutputFile: "target/junit/playwright.xml",
});

const config: PlaywrightTestConfig<ServedOptions> = defineConfig<ServedOptions>({
  ...baseInvariants,
  testMatch: "**/*.spec.ts",
  testIgnore: ignored,
  // Each test's output, a failed test's trace among it, sits beside the JUnit
  // files, which every job uploads pass or fail (ADR 0068).
  outputDir: "target/junit/playwright",
  fullyParallel: true,
  // Honor explicit budget-derived worker grants inside a gate
  // (`GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS`, #4329) while keeping
  // bounded local defaults outside a gate.
  workers: resolvePlaywrightWorkers(process.env),
  updateSnapshots: visual.updateSnapshots,
  projects: [
    { name: "default", testIgnore: [...ignored, PLAYWRIGHT_VISUAL_TESTS, docsSiteTests] },
    ...(docsSitePrebuilt || excludeDocsSite
      ? []
      : [{ name: "docs-site-build", testDir: "website/tests", testMatch: docsSiteBuild }]),
    ...(excludeDocsSite ? [] : docsSiteProjects(["chromium"])),
    ...releaseProjects,
    ...liveProjects,
    ...visual.projects,
  ],
});

export default config;
