import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { errorOfReply } from "../../../sdks/typescript/collie-client/src/errors.ts";
import { handlerOf } from "../../../sdks/typescript/foxhound/src/crawl.ts";
import {
  DeadlineExceededError,
  EngineExitedError,
  EngineOutputInvalidError,
} from "../../../sdks/typescript/foxhound/src/index.ts";
import { adapterTestEnv } from "../../tests/adapter-test-env.mjs";

import {
  drainHandledSnapshot,
  HANDLED_FIELDS,
  runHandledCrawlOnConnection,
  runWarmHandledLoop,
} from "./handled.ts";

async function handledConnectionError(t, args) {
  const { cwd, env } = await adapterTestEnv(t);
  // Project loading precedes engine selection. A malformed project must
  // not hide the deliberately missing engine in either CLI lifecycle.
  writeFileSync(join(cwd, "goodfetch.toml"), "[invalid\n");
  const script = fileURLToPath(new URL("./handled.ts", import.meta.url));
  const probe = `
    import { pathToFileURL } from "node:url";
    try {
      await import(pathToFileURL(process.argv[1]));
    } catch (error) {
      process.stdout.write(error.code);
    }
  `;
  return execFileSync(process.execPath, ["--input-type=module", "-e", probe, script, ...args], {
    cwd,
    encoding: "utf8",
    env: { ...env, GOODFETCH_FOXHOUND_ENGINE_PATH: join(cwd, "absent-engine") },
  });
}

void test("a warm handled connection ignores the ambient project", async (t) => {
  assert.equal(await handledConnectionError(t, ["--warm"]), "engine_not_found");
});

void test("a cold handled connection ignores the ambient project", async (t) => {
  const error = await handledConnectionError(t, [
    "--url=http://article.localhost/sites/1/1",
    "--settings={}",
    "--run=cold",
    "--dataset=pages",
    "--out=result.json",
  ]);
  assert.equal(error, "engine_not_found");
});

void test("HANDLED_FIELDS declares all twenty independently checked article fields", () => {
  const expectedNames = [
    "title",
    "name",
    "id",
    "home",
    "home_label",
    "header",
    "nav",
    "footer",
    "first_child",
    "first_child_name",
    "second_child",
    "second_child_name",
    "paragraph_1",
    "paragraph_2",
    "paragraph_3",
    "paragraph_4",
    "paragraph_5",
    "paragraph_6",
    "paragraph_7",
    "paragraph_8",
  ];
  assert.deepEqual(Object.keys(HANDLED_FIELDS), expectedNames);
});

void test("drainHandledSnapshot drains 1,002 records across pinned through snapshot", async () => {
  const calls = [];
  const drained = await drainHandledSnapshot(async ({ after, through, limit }) => {
    calls.push({ after, through, limit });
    if (after === undefined) {
      return {
        through: 1_002,
        next: 1_000,
        records: Array.from({ length: 1_000 }, (_, i) => ({
          number: i + 1,
          url: `http://article.localhost:18080/sites/1002/${i + 1}`,
          value: { title: `Item ${i + 1}`, id: `S-${String(i + 1).padStart(7, "0")}` },
        })),
      };
    }
    assert.equal(after, 1_000);
    assert.equal(through, 1_002);
    return {
      through: 1_002,
      next: null,
      records: [1_001, 1_002].map((n) => ({
        number: n,
        url: `http://article.localhost:18080/sites/1002/${n}`,
        value: { title: `Item ${n}`, id: `S-${String(n).padStart(7, "0")}` },
      })),
    };
  }, performance.now());

  assert.equal(drained.fixedThrough, 1_002);
  assert.equal(drained.pagesRead, 2);
  assert.equal(drained.items.length, 1_002);
  assert.equal(drained.items[1_001]?.url, "http://article.localhost:18080/sites/1002/1002");
  assert.equal(drained.items[1_001]?.format, "fields");
  assert.deepEqual(calls, [
    { after: undefined, through: undefined, limit: 1_000 },
    { after: 1_000, through: 1_002, limit: 1_000 },
  ]);
});

void test("handled snapshot never invents HTTP success or byte counts", async () => {
  const drained = await drainHandledSnapshot(
    async () => ({
      through: 1,
      records: [
        {
          number: 1,
          url: "http://article.localhost/a",
          value: { title: "Unknown response status" },
        },
      ],
    }),
    performance.now(),
  );
  assert.equal(drained.items[0]?.status, 0);
  assert.equal(drained.items[0]?.bytes, 0);
  assert.equal(drained.firstResultMs, drained.lastConsumedMs);
});

void test("drainHandledSnapshot rejects missing continuation before pinned through", async () => {
  await assert.rejects(
    () =>
      drainHandledSnapshot(
        async () => ({
          through: 1_002,
          next: null,
          records: [
            {
              number: 1,
              url: "http://article.localhost:18080/sites/1002/1",
              value: { title: "Item 1" },
            },
          ],
        }),
        performance.now(),
      ),
    /omitted continuation cursor/,
  );
});

void test("drainHandledSnapshot rejects upper bound drift mid-drain", async () => {
  await assert.rejects(
    () =>
      drainHandledSnapshot(
        async ({ after }) => {
          if (after === undefined) {
            return {
              through: 2,
              next: 1,
              records: [
                {
                  number: 1,
                  url: "http://article.localhost:18080/sites/2/1",
                  value: { title: "Item 1" },
                },
              ],
            };
          }
          return {
            through: 3,
            next: null,
            records: [
              {
                number: 2,
                url: "http://article.localhost:18080/sites/2/2",
                value: { title: "Item 2" },
              },
            ],
          };
        },
        performance.now(),
        1,
      ),
    /upper bound drifted/,
  );
});

async function* warmHandledInputLines() {
  yield JSON.stringify({
    url: "http://article.localhost:18080/sites/1/1",
    settings: {},
    runId: "warm-1",
    datasetName: "pages",
  });
  yield JSON.stringify({
    url: "http://article.localhost:18080/sites/1/1",
    settings: {},
    runId: "warm-2",
    datasetName: "pages",
  });
  yield JSON.stringify({ type: "quit" });
  yield JSON.stringify({
    url: "http://article.localhost:18080/sites/1/1",
    settings: {},
    runId: "must-not-run",
    datasetName: "pages",
  });
}

async function deliverRecord(crawl, url, status, values, tier = "http") {
  const handle = handlerOf(crawl, "page");
  assert.ok(handle);
  let record;
  await handle({
    tier: () => tier,
    response: { url: () => url, status: () => status },
    page: { read: async () => ({ values }), locator: () => null },
    push: async (_dataset, value) => {
      record = { number: 1, url, value };
    },
    enqueueLinks: async () => 0,
  });
  assert.ok(record);
  return record;
}

void test("runWarmHandledLoop executes multiple jobs on one persistent Foxhound connection until quit", async () => {
  const startedRuns = [];
  const outputs = [];
  const records = new Map();
  const fakeFoxhound = {
    async startCrawl(crawl, options) {
      startedRuns.push(options.runId);
      records.set(
        options.runId,
        await deliverRecord(crawl, "http://article.localhost:18080/sites/1/1", 200, {
          title: `Run ${options.runId}`,
        }),
      );
      return {
        async finish() {
          return {
            lifecycle: "finished",
            completeness: "complete",
            requests: { succeeded: 1 },
            usage: { browserTime: 0 },
          };
        },
      };
    },
    async call(method, params) {
      assert.equal(method, "dataset.page");
      return {
        through: 1,
        next: null,
        records: [records.get(params["run_id"])],
      };
    },
  };

  await runWarmHandledLoop(fakeFoxhound, warmHandledInputLines(), (line) => {
    outputs.push(JSON.parse(line));
  });

  assert.deepEqual(startedRuns, ["warm-1", "warm-2"]);
  assert.equal(outputs.length, 2);
  assert.ok(outputs.every((output) => output.ok && output.handler_calls === 1));
  assert.ok(outputs.every((output) => output.crawl_dispatched === true));
  assert.equal(outputs[0]?.pages_fetched, 1);
  assert.equal(outputs[1]?.items?.[0]?.title, "Run warm-2");
});

function localDeadline() {
  return new DeadlineExceededError("deadline", {
    code: "deadline_exceeded",
    group: "deadline_exceeded",
    retryable: false,
  });
}

void test("a warm job retains a confirmed start through finish failure and resets it for the next job", async () => {
  const outputs = [];
  const connection = {
    async startCrawl(_crawl, { runId }) {
      if (runId === "warm-2") throw localDeadline();
      return {
        async finish() {
          throw localDeadline();
        },
      };
    },
  };
  await runWarmHandledLoop(connection, warmHandledInputLines(), (line) => {
    const { error, ok, crawl_dispatched } = JSON.parse(line);
    outputs.push({ error, ok, crawl_dispatched });
  });
  assert.deepEqual(outputs, [
    { error: "deadline", ok: false, crawl_dispatched: true },
    { error: "deadline", ok: false, crawl_dispatched: false },
  ]);
});

function coldJob() {
  return {
    url: "http://article.localhost/a",
    settings: {},
    runId: "cold",
    datasetName: "pages",
    mode: "read",
  };
}

for (const [cause, failure, confirmed] of [
  ["engine exit", new EngineExitedError("engine exited"), false],
  ["invalid output", new EngineOutputInvalidError("no response frame"), false],
  ["local deadline", localDeadline(), false],
  [
    "engine deadline reply",
    errorOfReply({ code: -32005, message: "deadline", data: { code: "deadline_exceeded" } }, {}),
    true,
  ],
]) {
  void test(`cold handled start with ${cause} reports crawl_dispatched=${confirmed}`, async () => {
    const trial = await runHandledCrawlOnConnection(
      {
        async startCrawl(_crawl, options) {
          // The SDK announces dispatch before writing the request.
          options.onDispatch?.();
          throw failure;
        },
      },
      coldJob(),
    );
    assert.equal(trial.ok, false);
    assert.equal(trial.error, failure.message);
    assert.equal(trial.crawl_dispatched, confirmed);
  });
}

void test("an engine exit during cold finish preserves the confirmed start", async () => {
  const trial = await runHandledCrawlOnConnection(
    {
      async startCrawl() {
        return {
          async finish() {
            throw new EngineExitedError("engine exited");
          },
        };
      },
    },
    coldJob(),
  );
  assert.equal(trial.ok, false);
  assert.equal(trial.error, "engine exited");
  assert.equal(trial.crawl_dispatched, true);
});

void test("an engine exit stops the warm reader without reporting a completed job", async () => {
  const outputs = [];
  const connection = {
    async startCrawl() {
      throw new EngineExitedError("engine exited");
    },
  };

  await assert.rejects(
    runWarmHandledLoop(connection, warmHandledInputLines(), (line) => outputs.push(line)),
    { code: "engine_exited" },
  );
  assert.deepEqual(outputs, []);
});

void test("a deadline counts, then invalid engine output during delivery ends the warm session", async () => {
  const outputs = [];
  const connection = {
    async startCrawl(_crawl, { runId }) {
      if (runId === "warm-1") throw localDeadline();
      return {
        finish: async () => ({
          lifecycle: "finished",
          completeness: "complete",
          requests: { succeeded: 1 },
          usage: { browserTime: 0 },
        }),
      };
    },
    async call() {
      throw new EngineOutputInvalidError("no response frame");
    },
  };

  await assert.rejects(
    runWarmHandledLoop(connection, warmHandledInputLines(), (line) =>
      outputs.push(JSON.parse(line)),
    ),
    { code: "engine_output_invalid" },
  );
  assert.equal(outputs.length, 1);
  assert.equal(outputs[0].ok, false);
  assert.equal(outputs[0].pages_fetched, 0);
});

void test("an unsuccessful handler invocation still counts", async () => {
  const trial = await runHandledCrawlOnConnection(
    {
      async startCrawl(crawl) {
        const handle = handlerOf(crawl, "page");
        assert.ok(handle);
        await handle({
          tier: () => "browser",
          response: { url: () => "http://article.localhost/a", status: () => 200 },
          page: {
            async read() {
              throw new Error("read failed");
            },
          },
        });
        assert.fail("the read must fail");
      },
    },
    {
      url: "http://article.localhost/a",
      settings: {},
      runId: "failed",
      datasetName: "pages",
      mode: "read",
    },
  );
  assert.equal(trial.ok, false);
  assert.equal(trial.error, "read failed");
  assert.equal(trial.handler_calls, 1);
  assert.equal(trial.browser_launched, true);
});

void test("Default's HTTP and browser callbacks count even when browser time is zero", async () => {
  const url = "http://article.localhost/a";
  let record;
  const trial = await runHandledCrawlOnConnection(
    {
      async startCrawl(crawl) {
        await deliverRecord(crawl, url, 200, { title: "HTTP" });
        record = await deliverRecord(crawl, url, 200, { title: "Rendered" }, "browser");
        return {
          finish: async () => ({
            lifecycle: "finished",
            completeness: "complete",
            requests: { succeeded: 1 },
            usage: { browserTime: 0 },
          }),
        };
      },
      call: async () => ({ through: 1, records: [record] }),
    },
    { url, settings: {}, runId: "default", datasetName: "pages", mode: "read" },
  );
  assert.equal(trial.ok, false);
  assert.equal(trial.handler_calls, 2);
  assert.equal(trial.browser_launched, true);
  assert.equal(trial.items[0]?.title, "Rendered");
});

void test("the delivered item carries the observed status and the pre-connection clock", async () => {
  const url = "http://article.localhost/a";
  const fields = { title: "Unavailable" };
  let record;
  const trial = await runHandledCrawlOnConnection(
    {
      async startCrawl(crawl) {
        record = await deliverRecord(crawl, url, 503, fields);
        return {
          finish: async () => ({
            lifecycle: "finished",
            completeness: "complete",
            requests: { succeeded: 1 },
            usage: { browserTime: 0 },
          }),
        };
      },
      call: async () => ({ through: 1, records: [record] }),
    },
    { url, settings: {}, runId: "status", datasetName: "pages", mode: "read" },
    performance.now() - 500,
  );
  assert.equal(trial.handler_calls, 1);
  assert.equal(trial.items[0]?.status, 503);
  assert.equal(trial.items[0]?.bytes, 0);
  assert.equal(trial.ok, false);
  assert.ok(trial.delivery_timing.first_result_ms >= 500);
  assert.equal(trial.delivery_timing.last_consumed_ms, trial.delivery_timing.first_result_ms);
  assert.ok(trial.delivery_timing.close_completed_ms >= trial.delivery_timing.last_consumed_ms);
});

void test("a handled trial without request counts fails but still accounts for browser use", async () => {
  const report = {
    runId: "missing-counts",
    startedAt: new Date("2026-12-10T12:00:00Z"),
    endedAt: new Date("2026-12-10T12:00:01Z"),
    lifecycle: "finished",
    completeness: "complete",
    verdict: "verified",
    requests: null,
    usage: {
      browserTime: 50,
      requests: 1,
      proxyBytes: 0,
      model: {
        calls: 0,
        inputTokens: 0,
        outputTokens: 0,
        reasoningTokens: 0,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        tokens: 0,
      },
    },
  };
  let reads = 0;

  const trial = await runHandledCrawlOnConnection(
    {
      async startCrawl() {
        return {
          async finish() {
            return report;
          },
        };
      },
      async call() {
        reads += 1;
        assert.fail("a trial without request counts cannot drain its Dataset");
      },
    },
    {
      url: "http://article.localhost:18080/sites/1/1",
      runId: report.runId,
      settings: {},
      datasetName: "pages",
      mode: "read",
    },
  );

  assert.equal(trial.ok, false);
  assert.equal(trial.error, "Foxhound handled crawl finished without request counts");
  assert.equal(trial.browser_launched, true);
  assert.equal(trial.pages_fetched, 0);
  assert.deepEqual(trial.items, []);
  assert.equal(reads, 0);
});
