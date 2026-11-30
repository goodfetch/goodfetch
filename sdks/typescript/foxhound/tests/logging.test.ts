// Foxhound TypeScript SDK logging (ADR 0078; #1505): a crawl run with a custom
// logger delivers library records, re-emitted engine stderr, resume/ended-run
// logs and pressed-harder `weakened` warnings to it while stdout stays empty;
// with no logger nothing is printed; and the level set at `connect()` filters
// the engine's logs.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { Crawl, Foxhound, seed, type CrawlSettings, type Logger } from "@goodfetch/foxhound";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

interface Logged {
  readonly method: "debug" | "info" | "warn" | "error";
  readonly message: string;
  readonly fields: Readonly<Record<string, unknown>> | undefined;
}

function recordingLogger(level: string): {
  readonly logger: Logger & { level: string };
  readonly logged: Logged[];
} {
  const logged: Logged[] = [];
  const record =
    (method: Logged["method"]) =>
    (message: string, fields?: Readonly<Record<string, unknown>>): void => {
      logged.push({ method, message, fields });
    };
  const logger = {
    level,
    debug: record("debug"),
    info: record("info"),
    warn: record("warn"),
    error: record("error"),
  };
  return { logger, logged };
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

describe("Foxhound library logging and stdout silence (Attached engine)", () => {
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

      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- fixture writes a JSON array of `Logged` entries.
      const logged = JSON.parse(await readFile(logOut, "utf8")) as Logged[];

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
      for (const key of ["politeness.domain.concurrency", "site_preferences.respect_robots_txt"]) {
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
      const atError = recordingLogger("error");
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
      const atWarn = recordingLogger("warn");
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
});
