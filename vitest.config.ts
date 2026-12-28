// Vitest for the whole pnpm workspace (TESTING.md: No retries, Before merge,
// Time budgets; ADRs 0061, 0062 and 0064). Unit tests sit beside their module
// and take the Quick suite's caps; integration tests under `tests/` take the
// caps above it. CI runs with `CI` set, so a missing or mismatched snapshot
// fails and none is written.
//
// Screenshot tests (`*.visual.test.ts[x]`) form the `visual` project, which
// test support's shared visual config gives only inside the pinned Playwright
// image (ADR 0073; ci/visual/).
import { readdirSync } from "node:fs";
import { join } from "node:path";
import { CaseLogReporter, clientCaseTags, readClientCases } from "@goodfetch/test-support/case-log";
import { readFeatureIds } from "@goodfetch/test-support/features";
import { browserCommands } from "@goodfetch/test-support/vitest-browser/commands";
import { resolveVitestWorkers } from "@goodfetch/test-support/runner-grants";
import { VITEST_VISUAL_TESTS, visualConfig } from "@goodfetch/test-support/visual-config";
import { playwright } from "@vitest/browser-playwright";
import {
  defineConfig,
  type TestProjectInlineConfiguration,
  type ViteUserConfig,
} from "vitest/config";

const outside = [
  "**/node_modules/**",
  ".*/**",
  "**/fixtures/**",
  "rnd/**",
  "ci/proofs/**",
  "target/**",
];
const visualTests = VITEST_VISUAL_TESTS;
// Install harness tests (`*.install.test.ts`) form the `install` project: they
// publish packed packages to a local Verdaccio and install them with each
// package manager (ADR 0069; TESTING.md, Installed packages).
const installTests = "**/*.install.test.ts";

// A `.test.tsx` file renders or needs the DOM, so it runs in Vitest Browser
// Mode with the Playwright provider (ADR 0068; TESTING.md, Components), never
// in Node. It starts a browser, so it runs above the Quick suite. Test
// support's setup resets hover and browser state before each test, and its
// commands set that state through the provider.
const componentInstances =
  process.env["GOODFETCH_TEST_SUITE"] === "release"
    ? [
        { browser: "chromium" as const },
        { browser: "firefox" as const },
        { browser: "webkit" as const },
      ]
    : [{ browser: "chromium" as const }];

const component: TestProjectInlineConfiguration = {
  extends: true,
  test: {
    name: "component",
    include: ["**/*.test.tsx"],
    exclude: [...outside, visualTests],
    testTimeout: 300_000,
    setupFiles: ["@goodfetch/test-support/vitest-browser/setup"],
    browser: {
      enabled: true,
      headless: true,
      provider: playwright(),
      instances: componentInstances,
      commands: browserCommands,
    },
  },
};

const visual = visualConfig.vitest(process.env, playwright, { exclude: outside });

// The order seed (ci/order-seed.sh) is the tree under test's first 8 bytes;
// the constrained test-health run (ADR 0064; ci/test-health/constrained.sh)
// takes a fresh one and detects leaked asynchronous resources. Vitest's
// shuffle adds 1 to its seed per test, which a number past 2^53 cannot hold,
// so every test would draw alike: it takes the seed's low 53 bits.
const orderSeedText = process.env["GOODFETCH_ORDER_SEED"];
const orderSeed =
  orderSeedText === undefined ? undefined : Number(BigInt(orderSeedText) % 2n ** 53n);

// The tags a Journey test carries (ADR 0063; TESTING.md, Journeys): its
// Journey's ID, one per file of the catalog, and its surface, of those
// Vitest runs. `strictTags` refuses any other tag.
const journeyTags = readdirSync(join(import.meta.dirname, "journeys"))
  .filter((name) => /^J-\d{3,9}\.toml$/.test(name))
  .map((name) => ({ name: name.slice(0, -".toml".length) }));
const surfaceTags = [
  { name: "sdk-typescript" },
  { name: "adapter-ai-sdk" },
  { name: "adapter-mastra" },
  { name: "adapter-langchain" },
  { name: "integration-n8n" },
  { name: "integration-zapier" },
  { name: "integration-pipedream" },
  { name: "integration-activepieces" },
  { name: "integration-power-automate" },
];
// A test declares a Feature with a tag of its ID (ADR 0072), one per Feature
// of the inventory, validated against its schema. Vitest takes the IDs as
// they are: its tag names accept `:` and `.` (checked on Vitest 5.0.5).
const featureTags = readFeatureIds(import.meta.dirname).map((name) => ({ name }));
// A Client conformance test carries its case as `client_case/<id>`, one tag
// per case of the case list, and its mode as `attached` or `daemon` (ADR
// 0069). The case-log reporter writes one entry per case each run ran, for
// `goodfetch-conformance write`; `xtask clients check` reads the same tags
// from Vitest's listing.
const caseList = join(import.meta.dirname, "conformance", "clients", "cases.toml");
const caseTags = clientCaseTags(readClientCases(caseList));
// Every non-unit Vitest test carries exactly one cost tag (`hermetic`,
// `browser`, `container`, or `registry`), checked at lint time by
// `xtask test-tiers` and enforced at runtime by test-support helpers (spec #4339 / N6).
const costTags = [
  { name: "hermetic" },
  { name: "browser" },
  { name: "container" },
  { name: "registry" },
];

// `just coverage` (ADR 0072; TESTING.md, Code coverage) names the folder its
// reports go to: Vitest's `v8` provider then measures every project, in Node
// and in Browser Mode, with no threshold.
const coverageFolder = process.env["GOODFETCH_COVERAGE"];

// `t2-suite` excludes non-smoke journeys (covered by `smoke-journeys` in T2,
// full in T3), full `docs-samples` runners (covered by `docs-samples-changed`
// in T2, full in T3), and path-gated `conformance/mcp` when untouched (`A4`,
// `B4`, `B7`; mirrored in `xtask/src/gate/inventory.rs`).
const t2UnitExcludes: string[] = [];
const t2IntegrationExcludes: string[] = [];
if (process.env["GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS"] === "1") {
  t2IntegrationExcludes.push("**/tests/journeys/**", "**/tests/docs-samples.test.ts");
}
if (process.env["GOODFETCH_T2_SKIP_MCP_CONFORMANCE"] === "1") {
  t2UnitExcludes.push("conformance/mcp/**");
  t2IntegrationExcludes.push("conformance/mcp/**");
}

const config: ViteUserConfig = defineConfig({
  test: {
    ...(visual.update === undefined ? {} : { update: visual.update }),
    ...(coverageFolder === undefined
      ? {}
      : {
          coverage: {
            enabled: true,
            provider: "v8",
            reporter: ["text-summary", "html", "lcov"],
            reportsDirectory: join(coverageFolder, "vitest"),
            exclude: [...outside, "**/generated/**"],
          },
        }),
    // Honor explicit budget-derived worker grants inside a gate
    // (`GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS`, #4329) while keeping
    // bounded local defaults outside a gate.
    maxWorkers: resolveVitestWorkers(process.env),
    // Every project extends this, so none collects a file outside the
    // sources, such as another checkout's tests under `.claude/worktrees/`.
    exclude: outside,
    retry: 0,
    allowOnly: false,
    restoreMocks: true,
    unstubEnvs: true,
    unstubGlobals: true,
    sequence: {
      shuffle: { tests: true },
      ...(orderSeed === undefined ? {} : { seed: orderSeed }),
    },
    detectAsyncLeaks: process.env["GOODFETCH_DETECT_ASYNC_LEAKS"] === "1",
    passWithNoTests: true,
    tags: [...journeyTags, ...surfaceTags, ...featureTags, ...caseTags, ...costTags],
    strictTags: true,
    // Attachments, a failed browser test's screenshot among them, go beside
    // the JUnit files, never into the source tree.
    attachmentsDir: "target/vitest-attachments",
    // The Quick suite passes `--slowTestThreshold=1000`; Vitest sets it per run, not per project.
    slowTestThreshold: 30_000,
    reporters: [
      "default",
      "junit",
      new CaseLogReporter({ out: "target/case-logs/vitest.jsonl", caseList }),
    ],
    outputFile: { junit: "target/junit/vitest.xml" },
    projects: [
      {
        extends: true,
        test: {
          name: "unit",
          include: ["**/src/**/*.test.ts"],
          exclude: [...outside, visualTests, installTests, ...t2UnitExcludes],
          testTimeout: 10_000,
        },
      },
      {
        extends: true,
        test: {
          name: "integration",
          include: ["**/tests/**/*.test.ts"],
          exclude: [...outside, visualTests, installTests, ...t2IntegrationExcludes],
          testTimeout: 300_000,
        },
      },
      {
        extends: true,
        test: {
          name: "install",
          include: [installTests],
          exclude: outside,
          testTimeout: 300_000,
          hookTimeout: 300_000,
        },
      },
      component,
      ...visual.projects,
    ],
  },
});

export default config;
