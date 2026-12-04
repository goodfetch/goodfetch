// Hooks in code (ADR 0104; stories 11-1041, 11-1042, 11-1045): declaration
// checks with no I/O, default naming (`fn.name` / `stage#position`), and
// `crawl_hook.handle` dispatch across all six stages.
import { describe, expect, test } from "vitest";
import { z } from "zod";
import type { Transport } from "@goodfetch/collie-client/runtime";
import { crawlDeclaration } from "./crawl.ts";
import {
  Crawl,
  DatasetUnknownError,
  HookDuplicateError,
  HookIneffectiveError,
  LabelUnknownError,
  seed,
} from "./index.ts";
import { connectOver } from "./testing.ts";

function addToken(): void {}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

describe("Crawl Hooks in code", () => {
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
          seen.push(`before_navigation:${ctx.stage}:${String(ctx.request.payload.shelf)}`);
        },
        { labels: [book], name: "bn" },
      );
      crawl.afterNavigation(
        (ctx) => {
          seen.push(`after_navigation:${ctx.stage}`);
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
          seen.push(`page_ready:${ctx.stage}`);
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
              const base = {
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
              const calls = [
                { id: "h1", hook: "br", stage: "before_request" },
                { id: "h2", hook: "bn", stage: "before_navigation", page_id: "p1" },
                { id: "h3", hook: "an", stage: "after_navigation", page_id: "p1" },
                {
                  id: "h4",
                  hook: "ar",
                  stage: "after_response",
                  page_id: "p1",
                  response: {
                    url: "https://shop.test/book/1",
                    status: 200,
                    status_text: "OK",
                    headers: {},
                    request_id: "r1",
                    from_service_worker: false,
                  },
                },
                { id: "h5", hook: "pr", stage: "page_ready", page_id: "p1" },
                {
                  id: "h6",
                  hook: "brc",
                  stage: "before_record_commit",
                  record: { dataset: "titles", data: { title: "Dune" } },
                },
              ];
              for (const { id, ...extra } of calls) {
                send({
                  jsonrpc: "2.0",
                  id,
                  method: "crawl_hook.handle",
                  params: { ...base, ...extra },
                });
              }
            } else if (method === "run.abort") {
              send({
                jsonrpc: "2.0",
                id: msgId,
                result: { run_id: "run-hooks", lifecycle: "stopped" },
              });
              closeReadable?.();
            } else if (typeof msgId === "string" && msgId.startsWith("h")) {
              hookReplies.set(msgId, parsed["result"]);
              if (hookReplies.size === 6) resolveAll?.();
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
        "before_navigation:before_navigation:4",
        "after_navigation:after_navigation",
        "after_response:200",
        "page_ready:page_ready",
        "before_record_commit:titles:Dune",
      ]);
    },
  );
});
