// Strictly on-demand Playwright lab configuration for the documentation website
// (ADR 0071, owner decision D7): runs paired PerformanceObserver CWV/LoAF checks
// and the 100-route fuite-style SPA memory-leak soak against the built site.
// Files use `*.lab.ts` so the root `playwright.config.ts` (`**/*.spec.ts`) never
// discovers or runs them during fast PR merge gates.
import { resolve } from "node:path";
import { sharedPlaywrightInvariants } from "@goodfetch/test-support/playwright";
import { defineConfig, type PlaywrightTestConfig } from "@playwright/test";

const baseInvariants = sharedPlaywrightInvariants({
  repoRoot: resolve(import.meta.dirname, ".."),
  junitOutputFile: "../target/junit/playwright-lab.xml",
});

const config: PlaywrightTestConfig = defineConfig({
  ...baseInvariants,
  testDir: "./tests/lab",
  testMatch: "**/*.lab.ts",
  outputDir: "../target/junit/playwright-lab",
  fullyParallel: false,
  workers: 1,
  use: {
    ...baseInvariants.use,
    browserName: "chromium",
    headless: true,
  },
});

export default config;
