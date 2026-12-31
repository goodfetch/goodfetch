// Hooks in code (ADR 0104; stories 11-1041, 11-1042, 11-1045): declaration
// checks with no I/O, default naming (`fn.name` / `stage#position`), and
// `crawl_hook.handle` dispatch across all six stages.
import { describe, expect, test } from "vitest";
import { z } from "zod";
import { HookFailedError, type HookFailedDetails } from "@goodfetch/collie-client";
import { idOfSession } from "@goodfetch/collie-client/generated";
import { connectOver as connectCollieOver } from "@goodfetch/collie/testing";
import { protocolCounts } from "@goodfetch/test-support";
import type { Transport } from "@goodfetch/collie-client/runtime";
import { createFakeFoxhoundEngine, isRecord } from "../tests/helpers/fake-engine.ts";
import { crawlDeclaration, runHookDeclaration } from "./crawl.ts";
import {
  Crawl,
  DatasetUnknownError,
  HookDuplicateError,
  HookIneffectiveError,
  LabelUnknownError,
  NavigationFailedError,
  SettingInvalidError,
  seed,
} from "./index.ts";
import { connectOver } from "./testing.ts";

function addToken(): void {}

function makeBeforeRequestHookFrame(
  id: string,
  runId: string,
  hook: string,
): Record<string, unknown> {
  return {
    jsonrpc: "2.0",
    id,
    method: "crawl_hook.handle",
    params: {
      run_id: runId,
      hook,
      stage: "before_request",
      crawl_request: {
        id: "r1",
        url: "https://shop.test/1",
        label: "page",
        method: "GET",
      },
      attempt: 1,
      lease_epoch: 1,
    },
  };
}

async function runHookScenario(
  crawl: Crawl,
  page: ReturnType<Crawl["label"]>,
  transport: Transport,
  done: Promise<void>,
): Promise<void> {
  const fh = await connectOver(transport);
  const run = await fh.startCrawl(crawl, { seeds: [seed("https://shop.test/1", page)] });
  await done;
  await run.close();
  await fh.close();
}

function makeLifecycleFailTransport(): Transport {
  return createFakeFoxhoundEngine({
    onRequest: ({ method }, ctx) => {
      if (method === "run.start") {
        return {
          error: {
            code: -32004,
            message: "The `run_started` Hook `audit` failed with Error: boom",
            data: {
              code: "hook_failed",
              retryable: true,
              stage: "run_started",
              hook: "audit",
              label: null,
              exception_type: "Error",
              exception_message: "boom",
              exception_stack: "at audit",
              wrapped_code: null,
            },
          },
          after: () => ctx.close(),
        };
      }
      return undefined;
    },
  }).transport;
}

describe("Crawl Hooks in code", () => {
  test.for([
    { asked: "🌍", candidates: ["ab", "z"], closest: "z" },
    { asked: "x", candidates: ["b", "a"], closest: "a" },
    { asked: "unrelated", candidates: ["z"], closest: "z" },
    { asked: "absent", candidates: [], closest: null },
  ])(
    "an unknown Hook $asked names the closest by code point without a threshold",
    ({ asked, candidates, closest }) => {
      const crawl = new Crawl();
      for (const name of candidates) crawl.beforeRequest(() => undefined, { name });

      expect(() => runHookDeclaration(crawl, asked, undefined, undefined)).toThrow(
        expect.objectContaining({ code: "hook_unknown", details: { hook: asked, closest } }),
      );
    },
  );

  test(
    "checks empty scopes, foreign handles, duplicate names and default names immediately with no I/O",
    { tags: ["story:11-1041", "story:11-1045"] },
    () => {
      const crawl = new Crawl();
      const other = new Crawl();
      const book = crawl.label("book", { payload: z.object({ shelf: z.number() }) });
      const foreignLabel = other.label("foreign");
      const titles = crawl.dataset("titles", { schema: z.object({ title: z.string() }) });
      const foreignDataset = other.dataset("other_titles");

      let caught: unknown;
      try {
        crawl.beforeRequest(() => undefined, { labels: [] });
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(HookIneffectiveError);
      expect(caught instanceof HookIneffectiveError ? caught.details : undefined).toMatchObject({
        hook: "before_request#1",
        stage: "before_request",
      });

      caught = undefined;
      try {
        crawl.beforeRecordCommit(() => undefined, { datasets: [] });
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(HookIneffectiveError);
      expect(caught instanceof HookIneffectiveError ? caught.details : undefined).toMatchObject({
        hook: "before_record_commit#1",
        stage: "before_record_commit",
      });

      expect(() => {
        crawl.beforeRequest(() => undefined, { labels: [foreignLabel] });
      }).toThrow(LabelUnknownError);

      expect(() => {
        crawl.beforeRecordCommit(() => undefined, { datasets: [foreignDataset] });
      }).toThrow(DatasetUnknownError);

      crawl.beforeRequest(addToken, { labels: [book] });

      caught = undefined;
      try {
        crawl.afterResponse(() => undefined, { labels: [book], name: "addToken" });
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(HookDuplicateError);
      expect(caught instanceof HookDuplicateError ? caught.details : undefined).toMatchObject({
        hook: "addToken",
        stage: "after_response",
      });

      crawl.beforeRequest(() => undefined, { labels: [book] });
      expect(() => {
        crawl.afterResponse(() => undefined, { name: "before_request#2" });
      }).toThrow(HookDuplicateError);

      crawl.afterResponse(() => undefined, { name: "after_r" });
      crawl.beforeNavigation(() => undefined, { labels: [book], name: "before_nav" });
      crawl.afterNavigation(() => undefined, { labels: [book], name: "after_nav" });
      crawl.pageReady(() => undefined, { name: "ready" });
      crawl.beforeRecordCommit(() => undefined, {
        datasets: [titles],
        labels: [book],
        name: "check_rec",
      });

      expect(crawlDeclaration(crawl).hooks).toEqual([
        { name: "addToken", stage: "before_request", labels: ["book"] },
        { name: "before_request#2", stage: "before_request", labels: ["book"] },
        { name: "after_r", stage: "after_response" },
        { name: "before_nav", stage: "before_navigation", labels: ["book"] },
        { name: "after_nav", stage: "after_navigation", labels: ["book"] },
        { name: "ready", stage: "page_ready" },
        {
          name: "check_rec",
          stage: "before_record_commit",
          labels: ["book"],
          datasets: ["titles"],
        },
      ]);
    },
  );

  test(
    "dispatches crawl_hook.handle calls across all six stages with typed contexts",
    { tags: ["story:11-1041", "story:11-1042"] },
    async () => {
      const seen: string[] = [];
      const crawl = new Crawl();
      const book = crawl.label("book", { payload: z.object({ shelf: z.number() }) });
      const titles = crawl.dataset("titles", { schema: z.object({ title: z.string() }) });

      crawl.beforeRequest(
        (ctx) => {
          const prev = ctx.previousError === null ? "null" : ctx.previousError.code;
          seen.push(
            `before_request:${String(ctx.request.payload.shelf)}:${String(ctx.tier())}:${prev}`,
          );
        },
        { labels: [book], name: "br" },
      );
      crawl.beforeNavigation(
        (ctx) => {
          seen.push(
            `before_navigation:${ctx.stage}:${String(ctx.request.payload.shelf)}:${idOfSession(ctx.page.session())}`,
          );
        },
        { labels: [book], name: "bn" },
      );
      crawl.afterNavigation(
        (ctx) => {
          seen.push(`after_navigation:${ctx.stage}:${idOfSession(ctx.page.session())}`);
        },
        { labels: [book], name: "an" },
      );
      crawl.afterResponse(
        (ctx) => {
          seen.push(`after_response:${String(ctx.response.status())}`);
        },
        { labels: [book], name: "ar" },
      );
      crawl.pageReady(
        (ctx) => {
          seen.push(`page_ready:${ctx.stage}:${idOfSession(ctx.page.session())}`);
        },
        { labels: [book], name: "pr" },
      );
      crawl.beforeRecordCommit(
        (ctx) => {
          seen.push(`before_record_commit:${ctx.dataset}:${ctx.record.title}`);
        },
        { datasets: [titles], labels: [book], name: "brc" },
      );
      crawl.handle(book, () => undefined);

      const hookReplies = new Map<string, unknown>();
      let resolveAll: (() => void) | undefined;
      const allReplied = new Promise<void>((resolve) => {
        resolveAll = resolve;
      });
      const hookBase = {
        run_id: "run-hooks",
        crawl_request: {
          id: "req-1",
          url: "https://shop.test/book/1",
          label: "book",
          method: "GET",
          payload: { shelf: 4 },
          depth: 0,
        },
        attempt: 1,
        lease_epoch: 1,
        tier: "browser",
      };
      const hookCalls = [
        { id: "h1", hook: "br", stage: "before_request" },
        {
          id: "h2",
          hook: "bn",
          stage: "before_navigation",
          page: { page_id: "p1", session_id: "s1" },
        },
        {
          id: "h3",
          hook: "an",
          stage: "after_navigation",
          page: { page_id: "p1", session_id: "s1" },
        },
        {
          id: "h4",
          hook: "ar",
          stage: "after_response",
          page: { page_id: "p1", session_id: "s1" },
          response: {
            url: "https://shop.test/book/1",
            status: 200,
            status_text: "OK",
            headers: {},
            request_id: "r1",
            from_service_worker: false,
          },
        },
        {
          id: "h5",
          hook: "pr",
          stage: "page_ready",
          page: { page_id: "p1", session_id: "s1" },
        },
        {
          id: "h6",
          hook: "brc",
          stage: "before_record_commit",
          record: { dataset: "titles", data: { title: "Dune" } },
        },
      ];
      let nextHookIndex = 0;
      const fake = createFakeFoxhoundEngine({
        onRequest: ({ method }, ctx) => {
          if (method === "crawl.start") {
            return {
              result: {
                run_id: "run-hooks",
                lifecycle: "running",
                started_as: "new",
                needs: "foxhound",
                seeds: [],
              },
              after: () => {
                // Dispatch each stage after the previous stage replies, matching
                // the engine's sequential attempt lifecycle rather than relying
                // on reader microtask timing across `#crawlRuns` registration.
                const first = hookCalls[nextHookIndex];
                if (first === undefined) {
                  resolveAll?.();
                  return;
                }
                nextHookIndex += 1;
                const { id, ...extra } = first;
                ctx.send({
                  jsonrpc: "2.0",
                  id,
                  method: "crawl_hook.handle",
                  params: { ...hookBase, ...extra },
                });
              },
            };
          }
          if (method === "run.abort") {
            return {
              result: { run_id: "run-hooks", lifecycle: "stopped" },
              after: () => ctx.close(),
            };
          }
          return undefined;
        },
        onReply: (reply, ctx) => {
          const msgId = reply["id"];
          if (typeof msgId !== "string" || !msgId.startsWith("h")) return;
          hookReplies.set(msgId, reply["result"]);
          const next = hookCalls[nextHookIndex];
          if (next === undefined) {
            resolveAll?.();
            return;
          }
          nextHookIndex += 1;
          const { id, ...extra } = next;
          ctx.send({
            jsonrpc: "2.0",
            id,
            method: "crawl_hook.handle",
            params: { ...hookBase, ...extra },
          });
        },
      });

      const foxhound = await connectOver(fake.transport);
      await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/book/1", book, { shelf: 4 })],
      });
      await allReplied;
      await foxhound.close();

      expect(hookReplies.size).toBe(6);
      expect(seen).toEqual([
        "before_request:4:browser:null",
        "before_navigation:before_navigation:4:s1",
        "after_navigation:after_navigation:s1",
        "after_response:200",
        "page_ready:page_ready:s1",
        "before_record_commit:titles:Dune",
      ]);
    },
  );

  test(
    "catches HookFailedError from @goodfetch/collie-client on both Collie and Foxhound connections and sends wrapped retryable flags",
    { tags: ["story:11-1046"] },
    async () => {
      const collie = await connectCollieOver(makeLifecycleFailTransport());
      try {
        await expect(collie.start()).rejects.toSatisfy((err: unknown) => {
          if (!(err instanceof HookFailedError)) return false;
          const details: Readonly<HookFailedDetails> | undefined = err.typedDetails;
          return (
            details?.stage === "run_started" &&
            details.hook === "audit" &&
            details.label === null &&
            details.exceptionType === "Error" &&
            details.exceptionMessage === "boom" &&
            details.wrappedCode === null
          );
        });
      } finally {
        await collie.close();
      }

      const foxhound = await connectOver(makeLifecycleFailTransport());
      try {
        await expect(foxhound.start()).rejects.toBeInstanceOf(HookFailedError);
      } finally {
        await foxhound.close();
      }

      // Hook throwing program error vs retryable GoodfetchError vs non-retryable GoodfetchError.
      const crawl = new Crawl();
      const page = crawl.label("page");
      crawl.beforeRequest(
        () => {
          throw new TypeError("bad input");
        },
        { labels: [page], name: "prog" },
      );
      crawl.beforeRequest(
        () => {
          throw new NavigationFailedError("net hiccup");
        },
        { labels: [page], name: "retryable_gf" },
      );
      crawl.beforeRequest(
        () => {
          throw new SettingInvalidError("bad key");
        },
        { labels: [page], name: "nonretryable_gf" },
      );
      crawl.handle(page, () => undefined);

      const errorReplies = new Map<string, Record<string, unknown>>();
      let resolveAll: (() => void) | undefined;
      const allReplied = new Promise<void>((resolve) => {
        resolveAll = resolve;
      });
      const fake = createFakeFoxhoundEngine({
        onRequest: ({ method }, ctx) => {
          if (method === "crawl.start") {
            return {
              result: {
                run_id: "run-err",
                lifecycle: "running",
                started_as: "new",
                needs: "foxhound",
                seeds: [],
              },
              after: () => {
                const base = {
                  run_id: "run-err",
                  stage: "before_request",
                  crawl_request: {
                    id: "r1",
                    url: "https://shop.test/1",
                    label: "page",
                    method: "GET",
                  },
                  attempt: 1,
                  lease_epoch: 1,
                };
                for (const [id, hook] of [
                  ["e1", "prog"],
                  ["e2", "retryable_gf"],
                  ["e3", "nonretryable_gf"],
                ] as const) {
                  ctx.send({
                    jsonrpc: "2.0",
                    id,
                    method: "crawl_hook.handle",
                    params: { ...base, hook },
                  });
                }
              },
            };
          }
          if (method === "run.abort") {
            return {
              result: { run_id: "run-err", lifecycle: "stopped" },
              after: () => ctx.close(),
            };
          }
          return undefined;
        },
        onReply: (reply) => {
          const msgId = reply["id"];
          if (typeof msgId !== "string" || !msgId.startsWith("e")) return;
          const errObj = reply["error"];
          if (isRecord(errObj) && isRecord(errObj["data"])) {
            errorReplies.set(msgId, errObj["data"]);
          }
          if (errorReplies.size === 3) resolveAll?.();
        },
      });
      const fh = await connectOver(fake.transport);
      await fh.startCrawl(crawl, { seeds: [seed("https://shop.test/1", page)] });
      await allReplied;
      await fh.close();

      expect(errorReplies.get("e1")).toMatchObject({
        code: "hook_failed",
        stage: "before_request",
        hook: "prog",
        label: "page",
        exception_type: "TypeError",
        exception_message: "bad input",
        wrapped_code: null,
      });
      expect(errorReplies.get("e2")).toMatchObject({
        code: "hook_failed",
        retryable: true,
        wrapped_code: "navigation_failed",
      });
      expect(errorReplies.get("e3")).toMatchObject({
        code: "hook_failed",
        retryable: false,
        wrapped_code: "setting_invalid",
      });
    },
  );

  test(
    "protocol-count snapshot for a request through a beforeRequest Hook (ADR 0071)",
    { tags: ["story:11-1048"] },
    async () => {
      const crawl = new Crawl();
      const page = crawl.label("page");
      crawl.beforeRequest(() => ({ headers: { "X-Hook": "1" } }), {
        labels: [page],
        name: "stamp",
      });
      crawl.handle(page, () => undefined);

      let resolveDone: (() => void) | undefined;
      const done = new Promise<void>((resolve) => {
        resolveDone = resolve;
      });
      const fake = createFakeFoxhoundEngine({
        recordMessages: true,
        onRequest: ({ method }, ctx) => {
          if (method === "crawl.start") {
            return {
              result: {
                run_id: "run-cnt",
                lifecycle: "running",
                started_as: "new",
                needs: "foxhound",
                seeds: [],
              },
              after: () => {
                ctx.send(makeBeforeRequestHookFrame("h1", "run-cnt", "stamp"));
              },
            };
          }
          if (method === "run.abort") {
            return {
              result: { run_id: "run-cnt", lifecycle: "stopped" },
              after: () => ctx.close(),
            };
          }
          return undefined;
        },
        onReply: (reply, ctx) => {
          if (reply["id"] === "h1") {
            ctx.send({
              jsonrpc: "2.0",
              id: "req1",
              method: "crawl_request.handle",
              params: {
                run_id: "run-cnt",
                crawl_request: {
                  id: "r1",
                  url: "https://shop.test/1",
                  label: "page",
                  method: "GET",
                },
                attempt: 1,
                lease_epoch: 1,
                tier: "http",
                response: {
                  url: "https://shop.test/1",
                  status: 200,
                  status_text: "OK",
                  headers: {},
                  request_id: "net1",
                  from_service_worker: false,
                },
              },
            });
          } else if (reply["id"] === "req1") {
            resolveDone?.();
          }
        },
      });

      await runHookScenario(crawl, page, fake.transport, done);

      expect(protocolCounts(fake.messages)).toMatchInlineSnapshot(`
        {
          "answers": 3,
          "events": 0,
          "replies": 2,
          "requests": [
            "hello",
            "crawl.start",
            "run.abort",
          ],
          "served": [
            "crawl_hook.handle",
            "crawl_request.handle",
          ],
        }
      `);
    },
  );

  test("beforeRequest sends secret_headers in snake_case on the wire", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.beforeRequest(
      () => ({
        headers: {
          "X-Plain": "ok",
          "X-Secret-In-Headers": { form: "value", placeholder: "secret:hdr_tok" },
        },
        secretHeaders: {
          "X-Api-Key": { form: "value", placeholder: "secret:api_key" },
        },
      }),
      { labels: [page], name: "inject_secrets" },
    );
    crawl.handle(page, () => undefined);

    const wireReplies = new Map<string, unknown>();
    let resolveDone: (() => void) | undefined;
    const done = new Promise<void>((r) => {
      resolveDone = r;
    });
    const fake = createFakeFoxhoundEngine({
      onRequest: ({ method }, ctx) => {
        if (method === "crawl.start") {
          return {
            result: { run_id: "run-sec", lifecycle: "running" },
            after: () => {
              ctx.send(makeBeforeRequestHookFrame("h-sec", "run-sec", "inject_secrets"));
            },
          };
        }
        if (method === "run.abort") {
          return {
            result: { run_id: "run-sec", lifecycle: "stopped" },
            after: () => ctx.close(),
          };
        }
        return undefined;
      },
      onReply: (reply) => {
        if (reply["id"] === "h-sec") {
          wireReplies.set("h-sec", reply["result"]);
          resolveDone?.();
        }
      },
    });

    await runHookScenario(crawl, page, fake.transport, done);

    expect(wireReplies.get("h-sec")).toEqual({
      headers: { "X-Plain": "ok" },
      secret_headers: {
        "X-Secret-In-Headers": { form: "value", placeholder: "secret:hdr_tok" },
        "X-Api-Key": { form: "value", placeholder: "secret:api_key" },
      },
    });
  });

  test("beforeRecordCommit preserves in-place mutations, omits unchanged, rejects non-objects, and hookFailed/unknown stage preserve error contract", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    const items = crawl.dataset("items", {
      schema: z.object({ sku: z.string(), price: z.number() }),
    });
    expect(items.name).toBe("items");

    crawl.beforeRecordCommit(
      (ctx) => {
        if (!isRecord(ctx.record)) return ctx.record;
        if (ctx.record.sku === "mutate") {
          ctx.record.price = 99;
          return ctx.record;
        }
        if (ctx.record.sku === "non_object") {
          return 42;
        }
        return ctx.record;
      },
      { name: "curate" },
    );
    crawl.beforeRequest(
      () => {
        throw new HookFailedError("nested hook boom", {
          details: {
            stage: "before_navigation",
            hook: "inner",
            label: "page",
            exception_type: "NavigationFailedError",
            exception_message: "inner nav",
            exception_stack: "",
            wrapped_code: "navigation_failed",
          },
        });
      },
      { labels: [page], name: "rethrow_nested" },
    );
    crawl.beforeRequest(
      () => {
        throw new HookFailedError("plain nested boom", {
          details: {
            stage: "before_navigation",
            hook: "inner_plain",
            label: "page",
            exception_type: "Error",
            exception_message: "boom",
            exception_stack: "",
            wrapped_code: null,
          },
        });
      },
      { labels: [page], name: "rethrow_plain" },
    );
    crawl.afterResponse(() => undefined, { labels: [page], name: "ar_nopage" });
    crawl.pageReady(() => undefined, { labels: [page], name: "pr_nopage" });
    crawl.handle(page, () => undefined);

    const results = new Map<string, Record<string, unknown>>();
    const pending = new Set([
      "r-mut",
      "r-same",
      "r-bad",
      "h-nest",
      "h-plain",
      "h-unk",
      "h-nopage-ar",
      "h-nopage-pr",
    ]);
    let resolveDone: (() => void) | undefined;
    const done = new Promise<void>((r) => {
      resolveDone = r;
    });
    const baseReq = {
      id: "r1",
      url: "https://shop.test/1",
      label: "page",
      method: "GET",
    };
    const hookDispatches: readonly Record<string, unknown>[] = [
      {
        id: "r-mut",
        hook: "curate",
        stage: "before_record_commit",
        record: { dataset: "items", data: { sku: "mutate", price: 10 } },
      },
      {
        id: "r-same",
        hook: "curate",
        stage: "before_record_commit",
        record: { dataset: "items", data: { sku: "keep", price: 10 } },
      },
      {
        id: "r-bad",
        hook: "curate",
        stage: "before_record_commit",
        record: { dataset: "items", data: { sku: "non_object", price: 10 } },
      },
      { id: "h-nest", hook: "rethrow_nested", stage: "before_request" },
      { id: "h-plain", hook: "rethrow_plain", stage: "before_request" },
      { id: "h-unk", hook: "rethrow_plain", stage: "future_stage" },
      { id: "h-nopage-ar", hook: "ar_nopage", stage: "after_response" },
      { id: "h-nopage-pr", hook: "pr_nopage", stage: "page_ready" },
    ];
    const fake = createFakeFoxhoundEngine({
      onRequest: ({ method }, ctx) => {
        if (method === "crawl.start") {
          return {
            result: { run_id: "run-reg", lifecycle: "running" },
            after: () => {
              for (const { id, ...extra } of hookDispatches) {
                ctx.send({
                  jsonrpc: "2.0",
                  id,
                  method: "crawl_hook.handle",
                  params: {
                    run_id: "run-reg",
                    crawl_request: baseReq,
                    attempt: 1,
                    lease_epoch: 1,
                    ...extra,
                  },
                });
              }
            },
          };
        }
        if (method === "run.abort") {
          return {
            result: { run_id: "run-reg", lifecycle: "stopped" },
            after: () => ctx.close(),
          };
        }
        return undefined;
      },
      onReply: (reply) => {
        const id = reply["id"];
        if (typeof id === "string" && pending.has(id)) {
          results.set(id, reply);
          pending.delete(id);
          if (pending.size === 0) resolveDone?.();
        }
      },
    });

    await runHookScenario(crawl, page, fake.transport, done);

    const errorDataOf = (id: string): Record<string, unknown> | undefined => {
      const err = results.get(id)?.error;
      if (!isRecord(err) || !isRecord(err.data)) return undefined;
      return err.data;
    };

    expect(results.get("r-mut")?.result).toEqual({ record: { sku: "mutate", price: 99 } });
    expect(results.get("r-same")?.result).toEqual({});
    expect(errorDataOf("r-bad")?.code).toBe("hook_failed");
    expect(errorDataOf("h-nest")?.code).toBe("hook_failed");
    expect(errorDataOf("h-nest")?.wrapped_code).toBe("navigation_failed");
    expect(errorDataOf("h-plain")?.code).toBe("hook_failed");
    expect(errorDataOf("h-plain")?.wrapped_code).toBeNull();
    expect(errorDataOf("h-unk")?.code).toBe("hook_failed");
    expect(errorDataOf("h-unk")?.wrapped_code).toBe("invalid_params");
    expect(errorDataOf("h-unk")?.retryable).toBe(false);
    expect(errorDataOf("h-nopage-ar")?.code).toBe("hook_failed");
    expect(errorDataOf("h-nopage-ar")?.wrapped_code).toBe("invalid_params");
    expect(errorDataOf("h-nopage-ar")?.retryable).toBe(false);
    expect(errorDataOf("h-nopage-pr")?.code).toBe("hook_failed");
    expect(errorDataOf("h-nopage-pr")?.wrapped_code).toBe("invalid_params");
    expect(errorDataOf("h-nopage-pr")?.retryable).toBe(false);
  });
});
