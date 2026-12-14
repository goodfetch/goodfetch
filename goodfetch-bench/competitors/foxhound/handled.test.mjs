import assert from "node:assert/strict";
import { performance } from "node:perf_hooks";
import test from "node:test";

import {
  drainHandledSnapshot,
  HANDLED_FIELDS,
  runHandledCrawlOnConnection,
  runWarmHandledLoop,
} from "./handled.ts";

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

void test("runWarmHandledLoop executes multiple jobs on one persistent Foxhound connection until quit", async () => {
  const startedRuns = [];
  const outputs = [];
  const fakeFoxhound = {
    async startCrawl(_crawl, options) {
      startedRuns.push(options.runId);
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
        records: [
          {
            number: 1,
            url: `http://article.localhost:18080/sites/1/1`,
            value: { title: `Run ${String(params["run_id"])}` },
          },
        ],
      };
    },
  };

  await runWarmHandledLoop(fakeFoxhound, warmHandledInputLines(), (line) => {
    outputs.push(JSON.parse(line));
  });

  assert.deepEqual(startedRuns, ["warm-1", "warm-2"]);
  assert.equal(outputs.length, 2);
  assert.equal(outputs[0]?.pages_fetched, 1);
  assert.equal(outputs[1]?.items?.[0]?.title, "Run warm-2");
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
