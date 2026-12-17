// Passage citations, selection, refusal (`passage_invalid`), and cancellation
// over the TypeScript Collie client `Page.formats` projection (#4864, #4866).
import { describe, expect, test } from "vitest";
import { playedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import {
  PassageInvalidError,
  type PassageRef,
  type PassageSelection,
  type Passages,
  type ResolvedPassage,
} from "./index.ts";
import { collieErrorClasses, collieOperationNames } from "./generated/index.ts";

const SAMPLE_DIGEST = "a".repeat(64);
const SAMPLE_EXTRACTION = "dom_smoothie@0.18|main|retry|rules:1|clean:none";

const SAMPLE_REF: PassageRef = {
  sourceSha256: SAMPLE_DIGEST,
  extraction: SAMPLE_EXTRACTION,
  start: 12,
  end: 42,
  unit: "utf8_bytes",
  page: 2,
  excerpt: "Café resonance stayed steady.",
};

const SAMPLE_SELECTION: PassageSelection = {
  query: "café resonance",
  rank: "similarity",
  maxTokens: 64,
  tokenCount: "exact",
  numberedLinks: true,
};

async function openPage() {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  const hello = await engine.next();
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "01J0000000000000000000000",
      resolved_settings: [],
    },
  });
  const connection = await opening;

  const startRun = connection.start();
  const runReq = await engine.next();
  engine.send({
    id: runReq["id"],
    result: {
      run_id: "run-passages",
      started_as: "new",
      lifecycle: "running",
      needs: "collie",
    },
  });
  const run = await startRun;

  const newSession = run.newSession();
  const sessReq = await engine.next();
  engine.send({ id: sessReq["id"], result: { session_id: "sess-1" } });
  const session = await newSession;

  const newPage = session.newPage();
  const pageReq = await engine.next();
  engine.send({ id: pageReq["id"], result: { page_id: "page-1" } });
  const page = await newPage;

  return { engine, connection, page };
}

async function closePage(
  engine: ReturnType<typeof playedEngine>,
  connection: ClientConnection,
): Promise<void> {
  const closing = connection.close();
  const abortReq = await engine.next();
  engine.send({
    id: abortReq["id"],
    result: {
      run_id: "run-passages",
      lifecycle: "stopped",
      verdict: "verified",
      completeness: "complete",
      started_at: "2026-01-01T00:00:00Z",
      ended_at: "2026-01-01T00:00:00Z",
      usage: {},
    },
  });
  await closing;
}

describe("Page.formats passages, resolve, selection, refusal, and cancellation", () => {
  test("frames snake_case wire params and decodes passages, chunks, budget, and resolved", async () => {
    const { engine, connection, page } = await openPage();
    try {
      const pending = page.formats(
        {
          markdown: { content: "main", numberedLinks: true },
          passages: true,
        },
        {
          resolve: SAMPLE_REF,
          selection: SAMPLE_SELECTION,
        },
      );
      const call = await engine.next();
      expect(call["method"]).toBe("page.formats");
      expect(call["params"]).toEqual({
        page_id: "page-1",
        formats: {
          markdown: { content: "main", numbered_links: true },
          passages: true,
        },
        resolve: {
          source_sha256: SAMPLE_DIGEST,
          extraction: SAMPLE_EXTRACTION,
          start: 12,
          end: 42,
          unit: "utf8_bytes",
          page: 2,
          excerpt: "Café resonance stayed steady.",
        },
        selection: {
          query: "café resonance",
          rank: "similarity",
          max_tokens: 64,
          token_count: "exact",
          numbered_links: true,
        },
      });

      engine.send({
        id: call["id"],
        result: {
          url: "https://kites.test/article",
          base_url: "https://kites.test/article",
          main_content: "found",
          markdown:
            "# Notes\n\nCafé resonance stayed steady. [Alpha][1]\n\n[1]: https://kites.test/a\n",
          passages: {
            source_sha256: SAMPLE_DIGEST,
            extraction: {
              id: SAMPLE_EXTRACTION,
              extractor: "dom_smoothie",
              extractor_version: "0.18",
              content: "main",
              readability: "retry",
              rules_version: "1",
              main_content_source: "extractor",
            },
            passages: [
              {
                citation: {
                  source_sha256: SAMPLE_DIGEST,
                  extraction: SAMPLE_EXTRACTION,
                  start: 12,
                  end: 42,
                  unit: "utf8_bytes",
                  page: 2,
                  excerpt: "Café resonance stayed steady.",
                },
                kind: "paragraph",
                heading_path: ["Notes"],
                page: 2,
                excerpt: "Café resonance stayed steady.",
                score: 9500,
              },
            ],
            unavailable_ranges: [],
            chunks: [
              {
                text: "# Notes\n\nCafé resonance stayed steady.",
                citations: [
                  {
                    source_sha256: SAMPLE_DIGEST,
                    extraction: SAMPLE_EXTRACTION,
                    start: 12,
                    end: 42,
                    unit: "utf8_bytes",
                    page: 2,
                    excerpt: "Café resonance stayed steady.",
                  },
                ],
                token_count: { tokens: 10, mode: "exact", counter: "o200k_base" },
              },
            ],
            budget: {
              max_tokens: 64,
              used: { tokens: 10, mode: "exact", counter: "o200k_base" },
              truncated: false,
              omitted_passages: 0,
              oversized_units: [],
            },
          },
          resolved: {
            source_sha256: SAMPLE_DIGEST,
            extraction: {
              id: SAMPLE_EXTRACTION,
              extractor: "dom_smoothie",
              extractor_version: "0.18",
              content: "main",
              readability: "retry",
              rules_version: "1",
              main_content_source: "extractor",
            },
            heading_path: ["Notes"],
            page: 2,
            unit: "utf8_bytes",
            start: 12,
            end: 42,
            excerpt: "Café resonance stayed steady.",
          },
        },
      });

      const result = await pending;
      const passages: Passages | undefined = result.passages;
      const resolved: ResolvedPassage | undefined = result.resolved;
      expect(passages?.sourceSha256).toBe(SAMPLE_DIGEST);
      expect(passages?.extraction.mainContentSource).toBe("extractor");
      expect(passages?.passages[0]?.headingPath).toEqual(["Notes"]);
      expect(passages?.chunks?.[0]?.tokenCount).toEqual({
        tokens: 10,
        mode: "exact",
        counter: "o200k_base",
      });
      expect(passages?.budget?.maxTokens).toBe(64);
      expect(passages?.budget?.omittedPassages).toBe(0);
      expect(resolved?.sourceSha256).toBe(SAMPLE_DIGEST);
      expect(resolved?.headingPath).toEqual(["Notes"]);
    } finally {
      await closePage(engine, connection);
    }
  });

  test("maps passage_invalid engine refusal to PassageInvalidError with typed details", async () => {
    const { engine, connection, page } = await openPage();
    try {
      const pending = page.formats({}, { resolve: SAMPLE_REF });
      const call = await engine.next();
      engine.send({
        id: call["id"],
        error: {
          code: -32001,
          message: "source digest changed",
          data: {
            code: "passage_invalid",
            retryable: false,
            reason: "source_changed",
            message: "source digest changed",
          },
        },
      });

      const err = await pending.then(
        () => {
          throw new Error("expected passage_invalid rejection");
        },
        (caught: unknown) => caught,
      );
      if (!(err instanceof PassageInvalidError)) {
        throw new Error(`expected PassageInvalidError, got ${String(err)}`);
      }
      expect(err.code).toBe("passage_invalid");
      expect(err.retryable).toBe(false);
      expect(err.details?.reason).toBe("source_changed");
    } finally {
      await closePage(engine, connection);
    }
  });

  test("cancels in-flight page.formats via AbortSignal and sends $/cancel", async () => {
    const { engine, connection, page } = await openPage();
    try {
      const controller = new AbortController();
      const pending = page.formats(
        { passages: true },
        { selection: SAMPLE_SELECTION, signal: controller.signal },
      );
      const call = await engine.next();
      expect(call["method"]).toBe("page.formats");

      controller.abort(new Error("stop passages"));
      await expect(pending).rejects.toThrow("stop passages");

      const cancel = await engine.next();
      expect(cancel).toEqual({
        jsonrpc: "2.0",
        method: "$/cancel",
        params: { id: call["id"] },
      });
    } finally {
      await closePage(engine, connection);
    }
  });
});
