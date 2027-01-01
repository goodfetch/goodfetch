import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { Crawl, seed } from "../../../sdks/typescript/foxhound/src/index.ts";
import {
  scriptedEngineClientMethods,
  scriptedEngineEnv,
} from "../../../test-support/typescript/src/product-env.ts";
import { adapterTestEnv } from "../../tests/adapter-test-env.mjs";
import {
  abortRun,
  beginRun,
  crawlStart,
  datasetRequest,
  deadlineReply,
  deliverRecord,
  finishedReport,
  finishWithRecord,
  openHandledEngine,
  readPage,
  refusedReply,
  request,
} from "../../tests/handled-engine.mjs";

import {
  drainHandledSnapshot,
  HANDLED_FIELDS,
  runHandledCrawlOnConnection,
  runWarmHandledLoop,
} from "./handled.ts";

const script = fileURLToPath(new URL("./handled.ts", import.meta.url));
const finishThenAbort = ["hello", "crawl.start", "run.finish", "run.abort"];
const coldArgs = [
  "--url=http://article.localhost/a",
  "--settings={}",
  "--run=cold",
  "--dataset=pages",
];
const warmInput = `${JSON.stringify(coldJob())}\n{"type":"quit"}\n`;

async function handledTestEnv(t) {
  const context = await adapterTestEnv(t);
  // Both CLI lifecycles must ignore the working directory's project, even
  // when the SDK would reject it before selecting an engine.
  writeFileSync(join(context.cwd, "goodfetch.toml"), "[invalid\n");
  return context;
}

function connectionFailure(args, options) {
  const probe = `
    import { pathToFileURL } from "node:url";
    try {
      await import(pathToFileURL(process.argv[1]));
    } catch ({ code, limit, details }) {
      process.stdout.write(JSON.stringify({ code, limit, details }));
    }
  `;
  const line = execFileSync(
    process.execPath,
    ["--input-type=module", "-e", probe, script, ...args],
    options,
  );
  return JSON.parse(line);
}

async function missingEngineCode(t, args) {
  const { cwd, env } = await handledTestEnv(t);
  return connectionFailure(args, {
    cwd,
    encoding: "utf8",
    env: { ...env, GOODFETCH_FOXHOUND_ENGINE_PATH: join(cwd, "absent-engine") },
  }).code;
}

void test("a warm handled connection ignores the ambient project", async (t) => {
  assert.equal(await missingEngineCode(t, ["--warm"]), "engine_not_found");
});

void test("a cold handled connection ignores the ambient project", async (t) => {
  const error = await missingEngineCode(t, [
    "--url=http://article.localhost/sites/1/1",
    "--settings={}",
    "--run=cold",
    "--dataset=pages",
  ]);
  assert.equal(error, "engine_not_found");
});

for (const { mode, args, input, timeout } of [
  { mode: "warm", args: ["--warm"], input: warmInput, timeout: 500 },
  { mode: "cold", args: coldArgs, timeout: 750 },
]) {
  const matchedArgs = [...args, `--connect-timeout-ms=${timeout}`];

  void test(`a ${mode} handled job passes the matched deadline to the SDK hello`, async (t) => {
    // Keep only the Foxhound hello expectation so the engine never answers it.
    const { home, options } = await scriptedHandledClient(t, (steps) => steps.splice(1));

    const failure = connectionFailure(matchedArgs, options);

    assert.deepEqual(scriptedEngineClientMethods(home), ["hello"]);
    assert.partialDeepStrictEqual(failure, {
      code: "deadline_exceeded",
      limit: { key: "timeout.connect", value: timeout, layer: "run", origin: "argument" },
      details: { waited_for: "hello" },
    });
  });

  void test(`a ${mode} Matched job starts a crawl when the engine answers hello`, async (t) => {
    const { home, options } = await scriptedHandledClient(t, answerAbort);

    const trial = handledTrial(matchedArgs, { ...options, input });

    assert.deepEqual(scriptedEngineClientMethods(home), finishThenAbort);
    assert.equal(trial.crawl_dispatched, true);
    assert.equal(Object.hasOwn(trial, "teardown_error"), false);
  });
}

function answerAbort(steps) {
  steps.at(-1).reply = { result: finishedReport(coldJob()) };
}

async function scriptedHandledClient(t, prepareSteps) {
  const { cwd, env, description } = await handledTestEnv(t);
  const attached = scriptedEngineEnv(
    { ...description, env },
    "foxhound",
    "run/foxhound-handled-finish-close-failed.json",
  );
  if (prepareSteps) {
    const path = join(description.home, "scripted-engine", "script.json");
    const exchange = JSON.parse(readFileSync(path, "utf8"));
    prepareSteps(exchange.steps);
    writeFileSync(path, JSON.stringify(exchange));
  }
  return {
    home: description.home,
    options: { cwd, env: attached, stdio: "pipe", timeout: 30_000, encoding: "utf8" },
  };
}

function handledTrial(args, options) {
  const line = execFileSync(process.execPath, [script, ...args], options);
  assert.match(line, /^[^\n]+\n$/u);
  return JSON.parse(line);
}

void test("a cold handled trial keeps its confirmed start when finish and close both fail", async (t) => {
  const { home, options } = await scriptedHandledClient(t);

  const trial = handledTrial(coldArgs, options);

  assert.deepEqual(scriptedEngineClientMethods(home), finishThenAbort);
  const replies = readFileSync(join(home, "scripted-engine", "record.jsonl"), "utf8")
    .trimEnd()
    .split("\n")
    .map((line) => JSON.parse(line))
    .filter(({ from, message }) => from === "engine" && message.error)
    .map(({ message }) => message.error);
  assert.deepEqual(
    replies.map((error) => error.data.code),
    ["deadline_exceeded", "run_in_use"],
  );
  // Keep both failures in the summary, but only the close failure stops dispatch.
  assert.ok(trial.error.includes(replies[0].message));
  assert.ok(trial.error.includes(replies[1].message));
  assert.equal(typeof trial.teardown_error, "string");
  assert.ok(trial.teardown_error.includes(replies[1].message));
  assert.ok(!trial.teardown_error.includes(replies[0].message));
  assertEmptyFailure(trial, true);
  assert.equal(trial.elapsed_ms, trial.delivery_timing.close_completed_ms);
});

void test("a failed cold finish with a clean close carries no teardown error", async (t) => {
  const { home, options } = await scriptedHandledClient(t, answerAbort);

  const trial = handledTrial(coldArgs, options);

  assert.deepEqual(scriptedEngineClientMethods(home), finishThenAbort);
  assertEmptyFailure(trial, true);
  assert.ok(trial.error.includes(deadlineReply.error.message));
  assert.equal(Object.hasOwn(trial, "teardown_error"), false);
});

void test("a failed warm close exits unsuccessfully after the negative job reply", async (t) => {
  const { home, options } = await scriptedHandledClient(t);

  const child = spawnSync(process.execPath, [script, "--warm"], {
    ...options,
    input: warmInput,
  });

  assert.ifError(child.error);
  assert.equal(child.status, 1, child.stderr);
  assert.match(child.stderr, /\brun_in_use\b/);
  assert.deepEqual(scriptedEngineClientMethods(home), finishThenAbort);
  const trial = JSON.parse(child.stdout);
  assertEmptyFailure(trial, true);
  assert.ok(trial.error.includes(deadlineReply.error.message));
  assert.equal(Object.hasOwn(trial, "teardown_error"), false);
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
  const calls = [];
  const page = {
    through: 1_002,
    next: null,
    records: [
      {
        number: 1,
        url: "http://article.localhost:18080/sites/1002/1",
        value: { title: "Item 1" },
      },
    ],
  };

  const drained = drainHandledSnapshot(async (params) => {
    calls.push(params);
    return page;
  }, performance.now());

  await assert.rejects(drained, { name: "Error" });
  assert.deepEqual(calls, [{ limit: 1_000 }]);
});

void test("drainHandledSnapshot rejects upper bound drift mid-drain", async () => {
  const calls = [];
  const first = {
    through: 2,
    next: 1,
    records: [
      { number: 1, url: "http://article.localhost:18080/sites/2/1", value: { title: "Item 1" } },
    ],
  };
  const second = {
    through: 3,
    next: null,
    records: [
      { number: 2, url: "http://article.localhost:18080/sites/2/2", value: { title: "Item 2" } },
    ],
  };

  const drained = drainHandledSnapshot(
    async (params) => {
      calls.push(params);
      return params.after === undefined ? first : second;
    },
    performance.now(),
    1,
  );

  await assert.rejects(drained, { name: "Error" });
  assert.deepEqual(calls, [{ limit: 1 }, { after: 1, through: 2, limit: 1 }]);
});

function warmJob(runId) {
  return {
    url: "http://article.localhost:18080/sites/1/1",
    settings: {},
    runId,
    datasetName: "pages",
  };
}

async function* warmHandledInputLines() {
  yield JSON.stringify(warmJob("warm-1"));
  yield JSON.stringify(warmJob("warm-2"));
  yield JSON.stringify({ type: "quit" });
  yield JSON.stringify(warmJob("must-not-run"));
}

function startWarmLoop(foxhound, lines = warmHandledInputLines()) {
  const outputs = [];
  const done = runWarmHandledLoop(foxhound, lines, (line) => outputs.push(JSON.parse(line)));
  return { outputs, done };
}

async function completeWarmJob(engine, job, title) {
  const finish = await beginRun(engine, job);
  const record = await deliverRecord(engine, job, title);
  await finishWithRecord(engine, job, finish, record);
}

void test("runWarmHandledLoop executes multiple jobs on one persistent Foxhound connection until quit", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);

  const { outputs, done } = startWarmLoop(foxhound);
  await completeWarmJob(engine, warmJob("warm-1"), "Run warm-1");
  await completeWarmJob(engine, warmJob("warm-2"), "Run warm-2");
  await done;

  assert.deepEqual(
    engine.written
      .filter(({ method }) => method === "crawl.start")
      .map(({ params }) => params.run_id),
    ["warm-1", "warm-2"],
  );
  assert.equal(outputs.length, 2);
  assert.ok(outputs.every((output) => output.ok && output.handler_calls === 1));
  assert.ok(outputs.every((output) => output.crawl_dispatched === true));
  assert.ok(outputs.every((output) => !Object.hasOwn(output, "teardown_error")));
  assert.equal(outputs[0].pages_fetched, 1);
  assert.equal(outputs[1].pages_fetched, 1);
  assert.equal(outputs[0].items[0].title, "Run warm-1");
  assert.equal(outputs[1].items[0].title, "Run warm-2");
});

void test("a warm job retains a confirmed start through finish failure and resets it for the next job", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const first = warmJob("warm-1");
  async function* jobs() {
    yield JSON.stringify(first);
    // Force the next start to fail locally on this same Connection.
    const closing = foxhound.close();
    await abortRun(engine, first);
    await closing;
    yield JSON.stringify(warmJob("warm-2"));
  }

  const { outputs, done } = startWarmLoop(foxhound, jobs());
  const finish = await beginRun(engine, first);
  engine.send({ id: finish, ...deadlineReply });
  await done;

  assert.equal(outputs.length, 2);
  assertEmptyFailure(outputs[0], true);
  assertEmptyFailure(outputs[1], false);
  assert.deepEqual(
    engine.written.map(({ method }) => method),
    ["hello", "crawl.start", "run.finish", "run.abort"],
  );
});

void test("a warm engine refusal allows a healthy second job on the same Connection", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const first = warmJob("warm-1");
  const { error } = refusedReply;

  const { outputs, done } = startWarmLoop(foxhound);
  const id = await crawlStart(engine, first);
  engine.send({ id, error: { ...error, data: { ...error.data, run_id: first.runId } } });
  await completeWarmJob(engine, warmJob("warm-2"), "Second");
  await done;

  assert.equal(outputs.length, 2);
  assertEmptyFailure(outputs[0], true);
  assert.equal(outputs[1].crawl_dispatched, true);
  assert.equal(outputs[1].ok, true);
  assert.equal(outputs[1].handler_calls, 1);
  assert.equal(outputs[1].pages_fetched, 1);
  assert.equal(outputs[1].items[0].title, "Second");
});

void test("a deadline counts, then invalid engine output during delivery ends the warm session", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const second = warmJob("warm-2");

  const { outputs, done } = startWarmLoop(foxhound);
  const id = await crawlStart(engine, warmJob("warm-1"));
  engine.send({ id, ...deadlineReply });
  const finish = await beginRun(engine, second);
  await deliverRecord(engine, second, "Second");
  await datasetRequest(engine, second, finish);
  engine.sendLine("{");

  await assert.rejects(done, { code: "engine_output_invalid" });
  assert.equal(outputs.length, 1);
  assertEmptyFailure(outputs[0], true);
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

function assertEmptyFailure(trial, confirmed) {
  assert.equal(trial.ok, false);
  assert.equal(typeof trial.error, "string");
  assert.ok(trial.error.length > 0);
  assert.equal(trial.crawl_dispatched, confirmed);
  assert.equal(trial.handler_calls, 0);
  assert.equal(trial.pages_fetched, 0);
  assert.equal(trial.browser_launched, false);
  assert.deepEqual(trial.items, []);
}

void test("cold handled start refused by local preflight never reaches the engine", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t, { connection: { maxPendingCalls: 1 } });
  // Occupy the only pending call until the adapter has returned.
  const held = foxhound.call("run.list", {});
  const list = await request(engine, "run.list");

  const trial = await runHandledCrawlOnConnection(foxhound, coldJob());

  engine.send({ id: list.id, result: { runs: [] } });
  await held;
  assert.deepEqual(
    engine.written.map(({ method }) => method),
    ["hello", "run.list"],
  );
  assertEmptyFailure(trial, false);
});

void test("a local deadline's late reply cannot confirm the next cold handled start", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();
  const crawl = new Crawl();
  const page = crawl.label("page");
  crawl.handle(page, async () => assert.fail("the start was never accepted"));
  crawl.dataset(job.datasetName);

  // The adapter leaves dispatchTimeout unset. Exercise this local deadline
  // on the SDK itself, where the rejected call still exposes its Error code.
  const started = foxhound.startCrawl(crawl, {
    seeds: [seed(job.url, page)],
    runId: job.runId,
    dispatchTimeout: 10,
  });
  const rejected = assert.rejects(started, { code: "deadline_exceeded", operation: "crawl.start" });
  const id = await crawlStart(engine, job);
  const cancel = await engine.next();
  await rejected;
  assert.equal(cancel.method, "$/cancel");
  assert.deepEqual(cancel.params, { id });

  const second = { ...job, runId: "next" };
  const pending = runHandledCrawlOnConnection(foxhound, second);
  const currentId = await crawlStart(engine, second);
  engine.send({ id, ...deadlineReply });
  engine.end();

  assert.notEqual(currentId, id);
  assertEmptyFailure(await pending, false);
});

for (const { cause, reply } of [
  { cause: "engine deadline reply", reply: deadlineReply },
  { cause: "engine refusal", reply: refusedReply },
]) {
  void test(`cold handled start with ${cause} reports crawl_dispatched=true`, async (t) => {
    const { engine, foxhound } = await openHandledEngine(t);
    const job = coldJob();

    const trial = runHandledCrawlOnConnection(foxhound, job);
    engine.send({ id: await crawlStart(engine, job), ...reply });

    assertEmptyFailure(await trial, true);
    assert.deepEqual(
      engine.written.map(({ method }) => method),
      ["hello", "crawl.start"],
    );
  });
}

for (const { cause, interrupt } of [
  { cause: "engine exit", interrupt: (engine) => engine.end() },
  { cause: "invalid output", interrupt: (engine) => engine.sendLine("{") },
]) {
  void test(`cold handled start with ${cause} reports crawl_dispatched=false`, async (t) => {
    const { engine, foxhound } = await openHandledEngine(t);
    const job = coldJob();

    const trial = runHandledCrawlOnConnection(foxhound, job);
    await crawlStart(engine, job);
    interrupt(engine);

    assertEmptyFailure(await trial, false);
    assert.deepEqual(
      engine.written.map(({ method }) => method),
      ["hello", "crawl.start"],
    );
  });
}

void test("an engine exit during cold finish preserves the confirmed start", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();

  const trial = runHandledCrawlOnConnection(foxhound, job);
  await beginRun(engine, job);
  engine.end();

  assertEmptyFailure(await trial, true);
  assert.deepEqual(
    engine.written.map(({ method }) => method),
    ["hello", "crawl.start", "run.finish"],
  );
});

void test("an engine exit stops the warm reader without reporting a completed job", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);

  const { outputs, done } = startWarmLoop(foxhound);
  await crawlStart(engine, warmJob("warm-1"));
  engine.end();

  await assert.rejects(done, { code: "engine_exited" });
  assert.deepEqual(outputs, []);
});

void test("an engine exit during warm finish preserves only the previous completed job", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);

  const { outputs, done } = startWarmLoop(foxhound);
  await completeWarmJob(engine, warmJob("warm-1"), "First");
  await beginRun(engine, warmJob("warm-2"));
  engine.end();

  await assert.rejects(done, { code: "engine_exited" });
  assert.equal(outputs.length, 1);
  assert.equal(outputs[0].ok, true);
  assert.equal(outputs[0].crawl_dispatched, true);
  assert.equal(outputs[0].handler_calls, 1);
  assert.equal(outputs[0].pages_fetched, 1);
  assert.equal(outputs[0].items[0].title, "First");
});

void test("an unsuccessful handler invocation still counts", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();

  const pending = runHandledCrawlOnConnection(foxhound, job);
  const finish = await beginRun(engine, job);
  const { callback, read } = await readPage(engine, job, { tier: "browser" });
  engine.send({ id: read, ...deadlineReply });
  const reply = await engine.next();
  engine.send({
    id: finish,
    result: {
      ...finishedReport(job),
      completeness: "incomplete",
      requests: { succeeded: 0, failed: 1, skipped: 0, blocked: 0, pending: 0 },
    },
  });
  const trial = await pending;

  assert.equal(reply.id, callback);
  assert.equal(reply.error.data.code, "deadline_exceeded");
  assert.equal(trial.crawl_dispatched, true);
  assert.equal(trial.ok, false);
  assert.equal(trial.handler_calls, 1);
  assert.equal(trial.pages_fetched, 0);
  assert.equal(trial.browser_launched, true);
});

void test("Default's HTTP and browser callbacks count even when browser time is zero", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();

  const pending = runHandledCrawlOnConnection(foxhound, job);
  const finish = await beginRun(engine, job);
  await deliverRecord(engine, job, "HTTP");
  const record = await deliverRecord(engine, job, "Rendered", { tier: "browser", attempt: 2 });
  await finishWithRecord(engine, job, finish, record);
  const trial = await pending;

  assert.equal(trial.crawl_dispatched, true);
  assert.equal(trial.ok, false);
  assert.equal(trial.handler_calls, 2);
  assert.equal(trial.pages_fetched, 1);
  assert.equal(trial.browser_launched, true);
  assert.equal(trial.items[0].title, "Rendered");
});

void test("the delivered item carries the observed status and the pre-connection clock", async (t) => {
  const started = performance.now() - 500;
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();

  const pending = runHandledCrawlOnConnection(foxhound, job, started);
  const finish = await beginRun(engine, job);
  const record = await deliverRecord(engine, job, "Unavailable", { status: 503 });
  await finishWithRecord(engine, job, finish, record);
  const trial = await pending;

  assert.equal(trial.crawl_dispatched, true);
  assert.equal(trial.handler_calls, 1);
  assert.equal(trial.pages_fetched, 1);
  assert.equal(trial.items[0].status, 503);
  assert.equal(trial.items[0].bytes, 0);
  assert.equal(trial.ok, false);
  assert.ok(trial.delivery_timing.first_result_ms >= 500);
  assert.equal(trial.delivery_timing.last_consumed_ms, trial.delivery_timing.first_result_ms);
  assert.ok(trial.delivery_timing.close_completed_ms >= trial.delivery_timing.last_consumed_ms);
});

void test("a handled trial without request counts fails but still accounts for browser use", async (t) => {
  const { engine, foxhound } = await openHandledEngine(t);
  const job = coldJob();

  const pending = runHandledCrawlOnConnection(foxhound, job);
  const finish = await beginRun(engine, job);
  engine.send({ id: finish, result: { ...finishedReport(job, 50), requests: null } });
  const trial = await pending;

  assert.deepEqual(
    engine.written.map(({ method }) => method),
    ["hello", "crawl.start", "run.finish"],
  );
  assert.equal(trial.crawl_dispatched, true);
  assert.equal(trial.ok, false);
  assert.equal(typeof trial.error, "string");
  assert.ok(trial.error.length > 0);
  assert.equal(trial.browser_launched, true);
  assert.equal(trial.handler_calls, 0);
  assert.equal(trial.pages_fetched, 0);
  assert.deepEqual(trial.items, []);
});
