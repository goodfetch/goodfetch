// Hooks in code (ADR 0104; stories 11-1041, 11-1042, 11-1045): declaration
// checks with no I/O, default naming (`fn.name` / `stage#position`), and
// `crawl_hook.handle` dispatch across all six stages.
import { describe, expect, test } from "vitest";
import { z } from "zod";
import { HookFailedError, type HookFailedDetails } from "@goodfetch/collie-client";
import { idOfSession } from "@goodfetch/collie-client/generated";
import { connectOver as connectCollieOver } from "@goodfetch/collie/testing";
import { protocolCounts, type PlayedMessage } from "@goodfetch/test-support";
import type { Transport } from "@goodfetch/collie-client/runtime";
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

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function makeLifecycleFailTransport(): Transport {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
  let buffer = "";
  const send = (msg: unknown): void => {
    ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
  };
  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      ctrl = controller;
    },
  });
  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line.trim() === "") continue;
        const parsed: unknown = JSON.parse(line);
        if (!isRecord(parsed)) continue;
        const method = parsed["method"];
        const id = parsed["id"];
        if (method === "hello") {
          send({
            jsonrpc: "2.0",
            id,
            result: {
              protocol_version: "0.1",
              product: "foxhound",
              product_version: "0.0.0",
              engine_instance: "01J0000000000000000000000",
              resolved_settings: [],
            },
          });
        } else if (method === "run.start") {
          send({
            jsonrpc: "2.0",
            id,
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
          });
          ctrl?.close();
        }
      }
    },
  });
  return { readable, writable };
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

      // Empty labels -> hook_ineffective with no I/O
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

      // Empty datasets -> hook_ineffective with no I/O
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

      // Foreign Label -> label_unknown immediately
      expect(() => {
        crawl.beforeRequest(() => undefined, { labels: [foreignLabel] });
      }).toThrow(LabelUnknownError);

      // Foreign Dataset -> dataset_unknown immediately
      expect(() => {
        crawl.beforeRecordCommit(() => undefined, { datasets: [foreignDataset] });
      }).toThrow(DatasetUnknownError);

      // Named function defaults to function name
      crawl.beforeRequest(addToken, { labels: [book] });

      // Duplicate name across stages -> hook_duplicate immediately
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

      // Anonymous arrow gets `stage#position` (position 2 at before_request)
      crawl.beforeRequest(() => undefined, { labels: [book] });
      expect(() => {
        crawl.afterResponse(() => undefined, { name: "before_request#2" });
      }).toThrow(HookDuplicateError);

      // All six stages appear in declaration in order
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

      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let emit: ((chunk: Uint8Array) => void) | undefined;
      let closeReadable: (() => void) | undefined;
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          emit = (chunk) => {
            controller.enqueue(chunk);
          };
          closeReadable = () => {
            controller.close();
          };
        },
      });
      const send = (message: Record<string, unknown>): void => {
        emit?.(encoder.encode(`${JSON.stringify(message)}\n`));
      };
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
      const sendNextHook = (): void => {
        const next = hookCalls[nextHookIndex];
        if (next === undefined) {
          resolveAll?.();
          return;
        }
        nextHookIndex += 1;
        const { id, ...extra } = next;
        send({
          jsonrpc: "2.0",
          id,
          method: "crawl_hook.handle",
          params: { ...hookBase, ...extra },
        });
      };
      let buffer = "";
      const writable = new WritableStream<Uint8Array>({
        write(chunk) {
          buffer += decoder.decode(chunk, { stream: true });
          for (;;) {
            const newline = buffer.indexOf("\n");
            if (newline < 0) break;
            const line = buffer.slice(0, newline);
            buffer = buffer.slice(newline + 1);
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            const method = parsed["method"];
            const msgId = parsed["id"];
            if (method === "hello") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: {
                  protocol_version: "0.1",
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "01J0000000000000000000000",
                  resolved_settings: [],
                },
              });
            } else if (method === "crawl.start") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: {
                  run_id: "run-hooks",
                  lifecycle: "running",
                  started_as: "new",
                  needs: "foxhound",
                  seeds: [],
                },
              });
              // Dispatch each stage after the previous stage replies, matching
              // the engine's sequential attempt lifecycle rather than relying
              // on reader microtask timing across `#crawlRuns` registration.
              sendNextHook();
            } else if (method === "run.abort") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: { run_id: "run-hooks", lifecycle: "stopped" },
              });
              closeReadable?.();
            } else if (typeof msgId === "string" && msgId.startsWith("h")) {
              hookReplies.set(msgId, parsed["result"]);
              sendNextHook();
            }
          }
        },
      });
      const transport: Transport = { readable, writable };

      const foxhound = await connectOver(transport);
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
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let closeReadable: (() => void) | undefined;
      let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
      let resolveAll: (() => void) | undefined;
      const allReplied = new Promise<void>((resolve) => {
        resolveAll = resolve;
      });
      const send = (msg: unknown): void => {
        ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
      };
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          ctrl = controller;
          closeReadable = () => controller.close();
        },
      });
      let buffer = "";
      const writable = new WritableStream<Uint8Array>({
        write(chunk) {
          buffer += decoder.decode(chunk, { stream: true });
          const lines = buffer.split("\n");
          buffer = lines.pop() ?? "";
          for (const line of lines) {
            if (line.trim() === "") continue;
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            const method = parsed["method"];
            const msgId = parsed["id"];
            if (method === "hello") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: {
                  protocol_version: "0.1",
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "01J0000000000000000000000",
                  resolved_settings: [],
                },
              });
            } else if (method === "crawl.start") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: {
                  run_id: "run-err",
                  lifecycle: "running",
                  started_as: "new",
                  needs: "foxhound",
                  seeds: [],
                },
              });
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
                send({
                  jsonrpc: "2.0",
                  id,
                  method: "crawl_hook.handle",
                  params: { ...base, hook },
                });
              }
            } else if (method === "run.abort") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: { run_id: "run-err", lifecycle: "stopped" },
              });
              closeReadable?.();
            } else if (typeof msgId === "string" && msgId.startsWith("e")) {
              const errObj = parsed["error"];
              if (isRecord(errObj) && isRecord(errObj["data"])) {
                errorReplies.set(msgId, errObj["data"]);
              }
              if (errorReplies.size === 3) resolveAll?.();
            }
          }
        },
      });
      const fh = await connectOver({ readable, writable });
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

      const messages: PlayedMessage[] = [];
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
      let resolveDone: (() => void) | undefined;
      const done = new Promise<void>((resolve) => {
        resolveDone = resolve;
      });
      const send = (msg: Record<string, unknown>): void => {
        messages.push({ from: "engine", message: msg });
        ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
      };
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          ctrl = controller;
        },
      });
      let buffer = "";
      const writable = new WritableStream<Uint8Array>({
        write(chunk) {
          buffer += decoder.decode(chunk, { stream: true });
          const lines = buffer.split("\n");
          buffer = lines.pop() ?? "";
          for (const line of lines) {
            if (line.trim() === "") continue;
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            messages.push({ from: "client", message: parsed });
            const method = parsed["method"];
            const id = parsed["id"];
            if (method === "hello") {
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  protocol_version: "0.1",
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "01J0000000000000000000000",
                  resolved_settings: [],
                },
              });
            } else if (method === "crawl.start") {
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  run_id: "run-cnt",
                  lifecycle: "running",
                  started_as: "new",
                  needs: "foxhound",
                  seeds: [],
                },
              });
              send({
                jsonrpc: "2.0",
                id: "h1",
                method: "crawl_hook.handle",
                params: {
                  run_id: "run-cnt",
                  hook: "stamp",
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
              });
            } else if (id === "h1") {
              send({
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
            } else if (id === "req1") {
              resolveDone?.();
            } else if (method === "run.abort") {
              send({
                jsonrpc: "2.0",
                id,
                result: { run_id: "run-cnt", lifecycle: "stopped" },
              });
              ctrl?.close();
            }
          }
        },
      });

      const fh = await connectOver({ readable, writable });
      const run = await fh.startCrawl(crawl, { seeds: [seed("https://shop.test/1", page)] });
      await done;
      await run.close();
      await fh.close();

      expect(protocolCounts(messages)).toMatchInlineSnapshot(`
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

    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
    let buffer = "";
    const wireReplies = new Map<string, unknown>();
    let resolveDone: (() => void) | undefined;
    const done = new Promise<void>((r) => {
      resolveDone = r;
    });
    const send = (msg: unknown): void => {
      ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
    };
    const readable = new ReadableStream<Uint8Array>({
      start(controller) {
        ctrl = controller;
      },
    });
    const writable = new WritableStream<Uint8Array>({
      write(chunk) {
        buffer += decoder.decode(chunk, { stream: true });
        const lines = buffer.split("\n");
        buffer = lines.pop() ?? "";
        for (const line of lines) {
          if (line.trim() === "") continue;
          const parsed: unknown = JSON.parse(line);
          if (!isRecord(parsed)) continue;
          const id = parsed.id;
          const method = parsed.method;
          if (method === "hello") {
            send({
              jsonrpc: "2.0",
              id,
              result: { product: "foxhound", version: "0.1.0", protocol_version: "0.1" },
            });
          } else if (method === "crawl.start") {
            send({ jsonrpc: "2.0", id, result: { run_id: "run-sec", lifecycle: "running" } });
            send({
              jsonrpc: "2.0",
              id: "h-sec",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-sec",
                hook: "inject_secrets",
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
            });
          } else if (id === "h-sec") {
            wireReplies.set("h-sec", parsed.result);
            resolveDone?.();
          } else if (method === "run.abort") {
            send({ jsonrpc: "2.0", id, result: { run_id: "run-sec", lifecycle: "stopped" } });
            ctrl?.close();
          }
        }
      },
    });

    const fh = await connectOver({ readable, writable });
    const run = await fh.startCrawl(crawl, { seeds: [seed("https://shop.test/1", page)] });
    await done;
    await run.close();
    await fh.close();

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

    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
    let buffer = "";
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
    const send = (msg: unknown): void => {
      ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
    };
    const readable = new ReadableStream<Uint8Array>({
      start(controller) {
        ctrl = controller;
      },
    });
    const writable = new WritableStream<Uint8Array>({
      write(chunk) {
        buffer += decoder.decode(chunk, { stream: true });
        const lines = buffer.split("\n");
        buffer = lines.pop() ?? "";
        for (const line of lines) {
          if (line.trim() === "") continue;
          const parsed: unknown = JSON.parse(line);
          if (!isRecord(parsed)) continue;
          const id = parsed.id;
          const method = parsed.method;
          if (method === "hello") {
            send({
              jsonrpc: "2.0",
              id,
              result: { product: "foxhound", version: "0.1.0", protocol_version: "0.1" },
            });
          } else if (method === "crawl.start") {
            send({ jsonrpc: "2.0", id, result: { run_id: "run-reg", lifecycle: "running" } });
            const baseReq = {
              id: "r1",
              url: "https://shop.test/1",
              label: "page",
              method: "GET",
            };
            send({
              jsonrpc: "2.0",
              id: "r-mut",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "curate",
                stage: "before_record_commit",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
                record: { dataset: "items", data: { sku: "mutate", price: 10 } },
              },
            });
            send({
              jsonrpc: "2.0",
              id: "r-same",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "curate",
                stage: "before_record_commit",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
                record: { dataset: "items", data: { sku: "keep", price: 10 } },
              },
            });
            send({
              jsonrpc: "2.0",
              id: "r-bad",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "curate",
                stage: "before_record_commit",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
                record: { dataset: "items", data: { sku: "non_object", price: 10 } },
              },
            });
            send({
              jsonrpc: "2.0",
              id: "h-nest",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "rethrow_nested",
                stage: "before_request",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
              },
            });
            send({
              jsonrpc: "2.0",
              id: "h-plain",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "rethrow_plain",
                stage: "before_request",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
              },
            });
            send({
              jsonrpc: "2.0",
              id: "h-unk",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "rethrow_plain",
                stage: "future_stage",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
              },
            });
            send({
              jsonrpc: "2.0",
              id: "h-nopage-ar",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "ar_nopage",
                stage: "after_response",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
              },
            });
            send({
              jsonrpc: "2.0",
              id: "h-nopage-pr",
              method: "crawl_hook.handle",
              params: {
                run_id: "run-reg",
                hook: "pr_nopage",
                stage: "page_ready",
                crawl_request: baseReq,
                attempt: 1,
                lease_epoch: 1,
              },
            });
          } else if (typeof id === "string" && pending.has(id)) {
            results.set(id, parsed);
            pending.delete(id);
            if (pending.size === 0) resolveDone?.();
          } else if (method === "run.abort") {
            send({ jsonrpc: "2.0", id, result: { run_id: "run-reg", lifecycle: "stopped" } });
            ctrl?.close();
          }
        }
      },
    });

    const fh = await connectOver({ readable, writable });
    const run = await fh.startCrawl(crawl, { seeds: [seed("https://shop.test/1", page)] });
    await done;
    await run.close();
    await fh.close();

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
