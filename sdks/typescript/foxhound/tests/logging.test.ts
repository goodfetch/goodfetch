// Foxhound TypeScript SDK logging (ADR 0078; #1505): a crawl run with a custom
// logger delivers library records, re-emitted engine stderr, resume/ended-run
// logs and pressed-harder `weakened` warnings to it while stdout stays empty;
// with no logger nothing is printed; and the level set at `connect()` filters
// the engine's logs.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { Crawl, Foxhound, seed, type CrawlSettings } from "@goodfetch/foxhound";
import { capturingLogger, provingGroundUrl, test, type Logged } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

function isLogMethod(value: unknown): value is Logged["method"] {
  return value === "debug" || value === "info" || value === "warn" || value === "error";
}

function isPlainRecord(value: unknown): value is Readonly<Record<string, unknown>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseLoggedEntries(raw: unknown): Logged[] {
  if (!Array.isArray(raw)) {
    throw new Error("expected logged output to be a JSON array");
  }
  const entries: Logged[] = [];
  for (const [index, item] of raw.entries()) {
    if (!isPlainRecord(item)) {
      throw new Error(`logged entry at index ${index} must be an object`);
    }
    const { method, message, fields } = item;
    if (!isLogMethod(method)) {
      throw new Error(`logged entry at index ${index} has invalid method`);
    }
    if (typeof message !== "string") {
      throw new Error(`logged entry at index ${index} has non-string message`);
    }
    if (fields !== undefined && !isPlainRecord(fields)) {
      throw new Error(`logged entry at index ${index} has non-object fields`);
    }
    entries.push({ method, message, fields });
  }
  return entries;
}

function siteSettings(provingGround: {
  readonly resolve: Readonly<Record<string, string>>;
}): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

describe(
  "Foxhound library logging and stdout silence (Attached engine)",
  { tags: ["hermetic"] },
  () => {
    test.override("product", "foxhound");
    test.override("provingGroundSeed", 1505);
    test.override("withBrowser", false);

    test(
      "delivers library records, engine stderr, resume/ended and weakened warnings to custom logger with empty stdout",
      { tags: ["attached", "story:11-1122"] },
      async ({ env, testEnv, provingGround, processes }) => {
        const url1 = provingGroundUrl(provingGround, "sitemap-seed.test", "/books/1");
        const url2 = provingGroundUrl(provingGround, "sitemap-seed.test", "/books/2");
        const logOut = join(testEnv.folder, "ts-crawl-logged.json");

        const childEnv: Record<string, string> = {
          ...env,
          GF_TEST_1505_RESOLVE: JSON.stringify(provingGround.resolve),
          GF_TEST_1505_URL_1: url1,
          GF_TEST_1505_URL_2: url2,
          GF_TEST_1505_LOG_OUT: logOut,
        };
        const program = processes.spawn(
          process.execPath,
          [
            "--no-warnings=ExperimentalWarning",
            join(import.meta.dirname, "fixtures", "crawl-logged.ts"),
          ],
          { env: childEnv },
        );
        const stdout: Buffer[] = [];
        const stderr: Buffer[] = [];
        program.child.stdout.on("data", (bytes: Buffer) => stdout.push(bytes));
        program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
        program.child.stdin.end();

        const exit = await program.exit;
        expect({
          exit,
          stdout: Buffer.concat(stdout).toString(),
          stderr: Buffer.concat(stderr).toString(),
        }).toEqual({ exit: { code: 0, signal: null }, stdout: "", stderr: "" });

        const logged = parseLoggedEntries(JSON.parse(await readFile(logOut, "utf8")));

        // Library connect record at info.
        expect(
          logged.some((entry) => entry.method === "info" && entry.fields?.["engine"] !== undefined),
        ).toBe(true);

        // Resumed run logged at info and ended run warned at warn.
        expect(
          logged.some(
            (entry) =>
              entry.method === "info" &&
              entry.fields?.["runId"] === "ts-logs-crawl" &&
              entry.fields?.["startedAs"] === "resumed",
          ),
        ).toBe(true);
        expect(
          logged.some(
            (entry) =>
              entry.method === "warn" &&
              entry.fields?.["runId"] === "ts-logs-crawl" &&
              entry.fields?.["startedAs"] === "ended",
          ),
        ).toBe(true);

        // Pressed-harder `weakened` warnings delivered via engine `$/log` at warn.
        for (const key of [
          "politeness.domain.concurrency",
          "site_preferences.respect_robots_txt",
        ]) {
          expect(
            logged.some(
              (entry) =>
                entry.method === "warn" &&
                entry.fields?.["source"] === "engine" &&
                entry.fields?.["target"] === "goodfetch::controls" &&
                entry.message.includes(key),
            ),
          ).toBe(true);
        }

        // Attached engine's stderr re-emitted at warn through the same logger.
        expect(
          logged.some(
            (entry) => entry.method === "warn" && entry.fields?.["source"] === "engine stderr",
          ),
        ).toBe(true);
      },
    );

    test(
      "prints nothing to stdout or stderr when no logger is passed",
      { tags: ["attached", "story:11-1122"] },
      async ({ env, provingGround, processes }) => {
        const url1 = provingGroundUrl(provingGround, "sitemap-seed.test", "/books/1");
        const childEnv: Record<string, string> = {
          ...env,
          GF_TEST_1505_RESOLVE: JSON.stringify(provingGround.resolve),
          GF_TEST_1505_URL_1: url1,
        };
        const program = processes.spawn(
          process.execPath,
          [
            "--no-warnings=ExperimentalWarning",
            join(import.meta.dirname, "fixtures", "crawl-unlogged.ts"),
          ],
          { env: childEnv },
        );
        const stdout: Buffer[] = [];
        const stderr: Buffer[] = [];
        program.child.stdout.on("data", (bytes: Buffer) => stdout.push(bytes));
        program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
        program.child.stdin.end();

        const exit = await program.exit;
        expect({
          exit,
          stdout: Buffer.concat(stdout).toString(),
          stderr: Buffer.concat(stderr).toString(),
        }).toEqual({ exit: { code: 0, signal: null }, stdout: "", stderr: "" });
      },
    );

    test(
      "filters the engine's logs by the logger's level set at connect()",
      { tags: ["attached", "story:11-1122"] },
      async ({ env, provingGround }) => {
        const url = provingGroundUrl(provingGround, "sitemap-seed.test", "/books/1");
        const crawl = new Crawl();
        const page = crawl.label("page");
        crawl.handle(page, () => undefined);

        // 1. At `error`, engine WARN (`weakened`) and INFO logs are filtered out.
        const atError = capturingLogger("error");
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        const errorConn = await Foxhound.connect({
          env,
          logger: atError.logger,
          settings: siteSettings(provingGround),
        });
        try {
          const run = await errorConn.startCrawl(crawl, {
            runId: "ts-level-error",
            seeds: [seed(url, page)],
            settings: { politeness: { domain: { concurrency: 2 } } },
          });
          await run.finish();
          await run.close();
        } finally {
          await errorConn.close();
        }
        expect(
          atError.logged.filter(
            (entry) =>
              entry.fields?.["source"] === "engine" &&
              (entry.method === "warn" || entry.method === "info" || entry.method === "debug"),
          ),
        ).toEqual([]);

        // 2. At `warn`, engine WARN (`weakened`) arrives while INFO and DEBUG stay filtered out.
        const atWarn = capturingLogger("warn");
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
        const warnConn = await Foxhound.connect({
          env,
          logger: atWarn.logger,
          settings: siteSettings(provingGround),
        });
        try {
          const run = await warnConn.startCrawl(crawl, {
            runId: "ts-level-warn",
            seeds: [seed(url, page)],
            settings: { politeness: { domain: { concurrency: 2 } } },
          });
          await run.finish();
          await run.close();
        } finally {
          await warnConn.close();
        }
        const warnEngine = atWarn.logged.filter((entry) => entry.fields?.["source"] === "engine");
        expect(
          warnEngine.some(
            (entry) =>
              entry.method === "warn" &&
              entry.fields?.["target"] === "goodfetch::controls" &&
              entry.message.includes("politeness.domain.concurrency"),
          ),
        ).toBe(true);
        expect(
          warnEngine.filter((entry) => entry.method === "info" || entry.method === "debug"),
        ).toEqual([]);
      },
    );
  },
);
