// Expanded table grids (`page.formats` `tables.expandGrid`), `page.locateText`,
// `page.suggestRelated`, typed error mapping (`SnapshotStaleError`,
// `TextPatternInvalidError`, `SuggestionExampleInvalidError`), and cancellation
// over the TypeScript Collie client (Spec #4756: #4861, #4862, #4863).
import { describe, expect, test } from "vitest";
import { playedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import {
  SnapshotStaleError,
  SuggestionExampleInvalidError,
  TextPatternInvalidError,
  type LocateTextResult,
  type SuggestRelatedResult,
  type Table,
  type TextLocationMatch,
  type TextMatch,
} from "./index.ts";
import { collieErrorClasses, collieOperationNames } from "./generated/index.ts";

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
      run_id: "run-4756",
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
      run_id: "run-4756",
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

describe("Page expanded table grids, locateText, suggestRelated, errors, and cancellation", () => {
  test("frames snake_case wire params and decodes expanded/refused grids and selector reports", async () => {
    const { engine, connection, page } = await openPage();
    try {
      // 1. page.formats with tables.expandGrid options
      const pendingFormats = page.formats({
        tables: {
          expandGrid: true,
          maxRows: 64,
          maxCols: 16,
          maxArea: 1024,
          maxHeaderRefs: 256,
          maxOverlaps: 32,
          overflowPolicy: "truncate",
        },
      });
      const formatsCall = await engine.next();
      expect(formatsCall["method"]).toBe("page.formats");
      expect(formatsCall["params"]).toEqual({
        page_id: "page-1",
        formats: {
          tables: {
            expand_grid: true,
            max_rows: 64,
            max_cols: 16,
            max_area: 1024,
            max_header_refs: 256,
            max_overlaps: 32,
            overflow_policy: "truncate",
          },
        },
      });
      engine.send({
        id: formatsCall["id"],
        result: {
          url: "https://example.test/prices",
          base_url: "https://example.test/prices",
          tables: [
            {
              caption: "European Prices",
              header_rows: [["Country", "Price"]],
              body_rows: [["France", "100 EUR"]],
              table_index: 0,
              grid: {
                status: "expanded",
                grid: {
                  row_count: 2,
                  col_count: 2,
                  sections: [
                    { kind: "head", start_row: 0, row_count: 1 },
                    { kind: "body", start_row: 1, row_count: 1 },
                  ],
                  cells: [
                    {
                      id: 0,
                      section: "head",
                      section_row_index: 0,
                      source_row_index: 0,
                      source_cell_index: 0,
                      kind: "header",
                      text: "Country",
                      colspan: 1,
                      rowspan: 1,
                      scope: "col",
                      origin: { row: 0, col: 0 },
                    },
                  ],
                  rows: [
                    [
                      {
                        kind: "occupied",
                        cell_id: 0,
                        is_origin: true,
                        row_offset: 0,
                        col_offset: 0,
                        headers: [{ cell_id: 0, text: "Country" }],
                        column_headers: [{ cell_id: 0, text: "Country" }],
                      },
                      { kind: "hole" },
                    ],
                  ],
                  anomalies: [{ kind: "hole", row: 0, col: 1 }],
                },
              },
            },
            {
              caption: "Huge",
              header_rows: [],
              body_rows: [],
              table_index: 1,
              grid: {
                status: "refused",
                refusal: {
                  kind: "excessive_area",
                  required_rows: 500,
                  required_cols: 50,
                  required_area: 25_000,
                  max_rows: 64,
                  max_cols: 16,
                  max_area: 1024,
                },
              },
            },
          ],
        },
      });

      const formats = await pendingFormats;
      const tables: readonly Table[] | undefined = formats.tables;
      expect(tables).toHaveLength(2);
      expect(tables?.[0]?.tableIndex).toBe(0);
      const firstGrid = tables?.[0]?.grid;
      if (firstGrid?.status !== "expanded") {
        throw new Error(`expected expanded grid, got ${JSON.stringify(firstGrid)}`);
      }
      expect(firstGrid.grid.rowCount).toBe(2);
      expect(firstGrid.grid.cells[0]?.sourceRowIndex).toBe(0);
      expect(firstGrid.grid.rows[0]?.[0]).toMatchObject({
        kind: "occupied",
        cellId: 0,
        isOrigin: true,
        rowOffset: 0,
        colOffset: 0,
        columnHeaders: [{ cellId: 0, text: "Country" }],
      });
      expect(tables?.[1]?.grid).toEqual({
        status: "refused",
        refusal: {
          kind: "excessive_area",
          requiredRows: 500,
          requiredCols: 50,
          requiredArea: 25_000,
          maxRows: 64,
          maxCols: 16,
          maxArea: 1024,
        },
      });

      // 2. page.locateText
      const pendingLocate = page.locateText(
        { kind: "regex", pattern: "\\$[0-9]+\\.[0-9]{2}" },
        {
          scope: "#catalog",
          expectedRevision: "rev-1",
          maxMatches: 5,
          allowPositionalSelectors: false,
        },
      );
      const locateCall = await engine.next();
      expect(locateCall["method"]).toBe("page.locate_text");
      expect(locateCall["params"]).toEqual({
        page_id: "page-1",
        query: { kind: "regex", pattern: "\\$[0-9]+\\.[0-9]{2}" },
        scope: "#catalog",
        expected_revision: "rev-1",
        max_matches: 5,
        allow_positional_selectors: false,
      });
      engine.send({
        id: locateCall["id"],
        result: {
          revision: "rev-1",
          matches: [
            {
              element_index: 7,
              tag: "span",
              text: "$19.99",
              matched_text: "$19.99",
              selector: {
                kind: "unique",
                selector: "#catalog > article:nth-of-type(1) > span.price",
              },
            },
            {
              element_index: 12,
              tag: "span",
              text: "$29.50",
              matched_text: "$29.50",
              selector: {
                kind: "not_unique",
                reason: "ambiguous_within_bounds",
                smallest_match_count: 2,
                candidates_tried: 4,
              },
            },
          ],
          nodes_visited: 42,
          truncation: { kind: "max_matches", limit: 2 },
          limits: {
            max_nodes_visited: 20_000,
            max_depth: 64,
            max_matches: 5,
            max_node_text_bytes: 16_384,
            max_selector_depth: 8,
            max_selector_candidates: 32,
            allow_positional_selectors: false,
          },
        },
      });
      const located: LocateTextResult = await pendingLocate;
      const firstMatch: TextLocationMatch | undefined = located.matches[0];
      const locatorMatcher: TextMatch = "$19.99";
      expect(located.revision).toBe("rev-1");
      expect(located.nodesVisited).toBe(42);
      expect(firstMatch?.elementIndex).toBe(7);
      expect(firstMatch?.matchedText).toBe(locatorMatcher);
      expect(located.matches[1]?.selector).toEqual({
        kind: "not_unique",
        reason: "ambiguous_within_bounds",
        smallestMatchCount: 2,
        candidatesTried: 4,
      });
      expect(located.limits.allowPositionalSelectors).toBe(false);

      // 3. page.suggestRelated
      const pendingSuggest = page.suggestRelated(
        {
          revision: "rev-1",
          locator: {
            kind: "selector",
            selector: "#catalog > article:nth-of-type(1) > span.price",
          },
        },
        {
          subtreeScope: "#catalog",
          maxSuggestions: 3,
          maxMembersPerSuggestion: 2,
          includeSingleton: false,
        },
      );
      const suggestCall = await engine.next();
      expect(suggestCall["method"]).toBe("page.suggest_related");
      expect(suggestCall["params"]).toEqual({
        page_id: "page-1",
        example: {
          revision: "rev-1",
          locator: {
            kind: "selector",
            selector: "#catalog > article:nth-of-type(1) > span.price",
          },
        },
        subtree_scope: "#catalog",
        max_suggestions: 3,
        max_members_per_suggestion: 2,
        include_singleton: false,
      });
      engine.send({
        id: suggestCall["id"],
        result: {
          revision: "rev-1",
          example: {
            element_index: 7,
            tag: "span",
            text: "$19.99",
            is_example: true,
          },
          suggestions: [
            {
              selector: "#catalog > article.card > span.price",
              total_matched: 3,
              members: [
                {
                  element_index: 7,
                  tag: "span",
                  text: "$19.99",
                  is_example: true,
                },
                {
                  element_index: 11,
                  tag: "span",
                  text: "$29.50",
                  is_example: false,
                },
              ],
              members_truncated: true,
              heterogeneous_parents: false,
              container_signatures: ["article.card"],
            },
          ],
          ambiguity: {
            is_ambiguous: false,
            distinct_group_count: 1,
          },
          candidates_evaluated: 9,
          omitted_unreproducible: 1,
          limits: {
            max_nodes_visited: 20_000,
            max_suggestions: 3,
            max_members_per_suggestion: 2,
            max_candidates_evaluated: 64,
            max_ancestor_depth: 8,
            max_node_text_bytes: 16_384,
            include_singleton: false,
          },
        },
      });
      const suggested: SuggestRelatedResult = await pendingSuggest;
      expect(suggested.example.isExample).toBe(true);
      expect(suggested.suggestions[0]?.totalMatched).toBe(3);
      expect(suggested.suggestions[0]?.membersTruncated).toBe(true);
      expect(suggested.suggestions[0]?.containerSignatures).toEqual(["article.card"]);
      expect(suggested.ambiguity.distinctGroupCount).toBe(1);
      expect(suggested.omittedUnreproducible).toBe(1);
    } finally {
      await closePage(engine, connection);
    }
  });

  test("maps snapshot_stale, text_pattern_invalid, and suggestion_example_invalid to typed errors", async () => {
    const { engine, connection, page } = await openPage();
    try {
      // 1. snapshot_stale
      const stalePending = page.locateText(
        { kind: "literal", needle: "Alpha" },
        { expectedRevision: "rev-old" },
      );
      const staleCall = await engine.next();
      engine.send({
        id: staleCall["id"],
        error: {
          code: -32003,
          message: "snapshot revision changed",
          data: {
            code: "snapshot_stale",
            retryable: true,
            operation: "page.locate_text",
            expected: "rev-old",
            actual: "rev-new",
            fix: "Re-run page.locateText to obtain the current revision.",
          },
        },
      });
      const staleErr = await stalePending.then(
        () => {
          throw new Error("expected snapshot_stale");
        },
        (caught: unknown) => caught,
      );
      if (!(staleErr instanceof SnapshotStaleError)) {
        throw new Error(`expected SnapshotStaleError, got ${String(staleErr)}`);
      }
      expect(staleErr.code).toBe("snapshot_stale");
      expect(staleErr.retryable).toBe(true);
      expect(staleErr.fix).toBe("Re-run page.locateText to obtain the current revision.");
      expect(staleErr.typedDetails).toEqual({
        expected: "rev-old",
        actual: "rev-new",
      });

      // 2. text_pattern_invalid
      const patternPending = page.locateText({
        kind: "regex",
        pattern: "[unterminated",
      });
      const patternCall = await engine.next();
      engine.send({
        id: patternCall["id"],
        error: {
          code: -32001,
          message: "invalid regex",
          data: {
            code: "text_pattern_invalid",
            retryable: false,
            operation: "page.locate_text",
            pattern: "[unterminated",
            reason: "unclosed character class",
            fix: "Supply a valid regular expression.",
          },
        },
      });
      const patternErr = await patternPending.then(
        () => {
          throw new Error("expected text_pattern_invalid");
        },
        (caught: unknown) => caught,
      );
      if (!(patternErr instanceof TextPatternInvalidError)) {
        throw new Error(`expected TextPatternInvalidError, got ${String(patternErr)}`);
      }
      expect(patternErr.code).toBe("text_pattern_invalid");
      expect(patternErr.retryable).toBe(false);
      expect(patternErr.typedDetails).toEqual({
        pattern: "[unterminated",
        reason: "unclosed character class",
      });

      // 3. suggestion_example_invalid
      const examplePending = page.suggestRelated(
        {
          revision: "rev-new",
          locator: { kind: "selector", selector: "span.price" },
        },
        { subtreeScope: "#catalog" },
      );
      const exampleCall = await engine.next();
      engine.send({
        id: exampleCall["id"],
        error: {
          code: -32003,
          message: "ambiguous example selector",
          data: {
            code: "suggestion_example_invalid",
            retryable: false,
            operation: "page.suggest_related",
            reason: "ambiguous_example",
            selector: "span.price",
            scope: "#catalog",
            match_count: 4,
            fix: "Pin a unique example from page.locateText.",
          },
        },
      });
      const exampleErr = await examplePending.then(
        () => {
          throw new Error("expected suggestion_example_invalid");
        },
        (caught: unknown) => caught,
      );
      if (!(exampleErr instanceof SuggestionExampleInvalidError)) {
        throw new Error(`expected SuggestionExampleInvalidError, got ${String(exampleErr)}`);
      }
      expect(exampleErr.code).toBe("suggestion_example_invalid");
      expect(exampleErr.retryable).toBe(false);
      expect(exampleErr.typedDetails).toEqual({
        reason: "ambiguous_example",
        selector: "span.price",
        scope: "#catalog",
        matchCount: 4,
      });
    } finally {
      await closePage(engine, connection);
    }
  });

  test("cancels in-flight page.locateText and page.suggestRelated via AbortSignal", async () => {
    const { engine, connection, page } = await openPage();
    try {
      const locateController = new AbortController();
      const pendingLocate = page.locateText(
        { kind: "literal", needle: "Alpha" },
        { signal: locateController.signal },
      );
      const locateCall = await engine.next();
      expect(locateCall["method"]).toBe("page.locate_text");
      locateController.abort(new Error("stop locate"));
      await expect(pendingLocate).rejects.toThrow("stop locate");
      expect(await engine.next()).toEqual({
        jsonrpc: "2.0",
        method: "$/cancel",
        params: { id: locateCall["id"] },
      });

      const suggestController = new AbortController();
      const pendingSuggest = page.suggestRelated(
        {
          revision: "rev-1",
          locator: { kind: "element", elementIndex: 7 },
        },
        { signal: suggestController.signal },
      );
      const suggestCall = await engine.next();
      expect(suggestCall["method"]).toBe("page.suggest_related");
      suggestController.abort(new Error("stop suggest"));
      await expect(pendingSuggest).rejects.toThrow("stop suggest");
      expect(await engine.next()).toEqual({
        jsonrpc: "2.0",
        method: "$/cancel",
        params: { id: suggestCall["id"] },
      });
    } finally {
      await closePage(engine, connection);
    }
  });
});
