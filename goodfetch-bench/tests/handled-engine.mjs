import assert from "node:assert/strict";

import { playedEngine } from "../../sdks/typescript/collie-client/tests/helpers/played-engine.ts";
import { connectOver } from "../../sdks/typescript/foxhound/src/testing.ts";
import pageCrawl from "../../test-support/fixtures/engine-scripts/run/foxhound-crawl-enqueue-links.json" with { type: "json" };
import crawl from "../../test-support/fixtures/engine-scripts/run/foxhound-crawl-two-page-types.json" with { type: "json" };
import failed from "../../test-support/fixtures/engine-scripts/run/foxhound-handled-finish-close-failed.json" with { type: "json" };

export const deadlineReply = failed.steps[5].reply;
export const refusedReply = failed.steps[7].reply;

export async function request(engine, method) {
  const message = await engine.next();
  assert.equal(message.method, method);
  assert.notEqual(message.id, undefined);
  return message;
}

export async function openHandledEngine(t, settings) {
  const engine = playedEngine();
  const opening = connectOver(engine.transport, { settings });
  const hello = await request(engine, "hello");
  assert.equal(hello.params.needs, "foxhound");
  engine.send({ id: hello.id, ...crawl.steps[1].reply });
  const foxhound = await opening;
  t.after(() => foxhound.close());
  return { engine, foxhound };
}

export async function crawlStart(engine, job) {
  const { id, params } = await request(engine, "crawl.start");
  assert.equal(params.run_id, job.runId);
  assert.deepEqual(params.seeds, [{ url: job.url, label: "page" }]);
  assert.deepEqual(params.datasets, [{ name: job.datasetName }]);
  return id;
}

// Keep run.finish outstanding while the engine leases requests to the real handler.
export async function beginRun(engine, job) {
  const id = await crawlStart(engine, job);
  engine.send({ id, result: { ...crawl.steps[3].reply.result, run_id: job.runId } });
  const finish = await request(engine, "run.finish");
  assert.equal(finish.params.run_id, job.runId);
  return finish.id;
}

export async function abortRun(engine, job) {
  const abort = await request(engine, "run.abort");
  assert.equal(abort.params.run_id, job.runId);
  engine.send({ id: abort.id, result: { ...pageCrawl.steps[13].reply.result, run_id: job.runId } });
}

export async function readPage(engine, job, { tier = "http", status = 200, attempt = 1 } = {}) {
  const { method, params } = pageCrawl.steps[4].send.request;
  const id = "handle-" + attempt;
  engine.send({
    id,
    method,
    params: {
      ...params,
      run_id: job.runId,
      crawl_request: { ...params.crawl_request, url: job.url },
      attempt,
      lease_epoch: attempt,
      tier,
      response: {
        url: job.url,
        status,
        status_text: "",
        headers: {},
        request_id: "request-" + attempt,
        from_service_worker: false,
      },
    },
  });
  const read = await request(engine, "page.read");
  assert.equal(read.params.page_id, params.page_id);
  return { callback: id, read: read.id };
}

export async function deliverRecord(engine, job, title, options) {
  const { callback, read } = await readPage(engine, job, options);
  engine.send({ id: read, result: { values: { title } } });
  const push = await request(engine, "crawl_request.push");
  assert.equal(push.params.run_id, job.runId);
  assert.equal(push.params.dataset, job.datasetName);
  assert.deepEqual(push.params.records, [{ title }]);
  engine.send({ id: push.id, result: {} });
  const links = await request(engine, "crawl_request.enqueue_links");
  engine.send({ id: links.id, result: { links: [] } });
  assert.deepEqual(await engine.next(), { jsonrpc: "2.0", id: callback, result: {} });
  return { number: 1, url: job.url, value: push.params.records[0] };
}

export function finishedReport(job, browserTime = 0) {
  const report = crawl.steps[17].reply.result;
  return {
    ...report,
    run_id: job.runId,
    usage: { ...report.usage, browser_time: browserTime, requests: 1 },
  };
}

export async function datasetRequest(engine, job, finish) {
  engine.send({
    id: finish,
    result: {
      ...finishedReport(job),
      requests: { succeeded: 1, failed: 0, skipped: 0, blocked: 0, pending: 0 },
    },
  });
  const page = await request(engine, "dataset.page");
  assert.equal(page.params.run_id, job.runId);
  assert.equal(page.params.dataset, job.datasetName);
  return page.id;
}

export async function finishWithRecord(engine, job, finish, record) {
  const id = await datasetRequest(engine, job, finish);
  engine.send({ id, result: { through: 1, next: null, records: [record] } });
}
