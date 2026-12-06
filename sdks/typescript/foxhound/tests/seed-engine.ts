// Shared in-memory Scripted engine test double for Foxhound TS SDK tests
// (`protocol-counts.test.ts` and `crawl.test.ts`), speaking `hello`,
// `crawl.start`, `run.add_seeds` (`$/credit` -> `$/seeds` -> `$/enqueued`),
// `run.export`, `export.save_as`, `run.outcomes`, `run.retry_failed`,
// `run.abort`, and `shutdown`/`close`.
import type { Transport } from "@goodfetch/collie-client/runtime";
import type { PlayedMessage } from "@goodfetch/test-support";

const INITIAL_CREDITS = 256;
const RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const EXPORT_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

export function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function staticResult(method: unknown): Record<string, unknown> | undefined {
  switch (method) {
    case "hello":
      return {
        protocol_version: "0.1",
        product: "foxhound",
        product_version: "0.0.0",
        engine_instance: "0123456789abcdef",
      };
    case "crawl.start":
      return {
        run_id: RUN_ID,
        lifecycle: "running",
        started_as: "new",
        needs: "foxhound",
        seeds: [{ kind: "added", id: "r-0", url: "https://shop.test/0" }],
      };
    case "run.export":
      return {
        export_id: "exp-1",
        format: "jsonl",
        compression: "none",
        records: 1,
        last_number: 1,
        size: 12,
        sha256: EXPORT_SHA256,
        run_epoch: 1,
      };
    case "export.save_as":
      return {
        size: 12,
        sha256: EXPORT_SHA256,
        run_epoch: 1,
        written: true,
      };
    case "run.outcomes":
      return {
        outcomes: [
          {
            position: 1,
            kind: "failed",
            request: {
              id: "r-0",
              url: "https://shop.test/0",
              label: "page",
              method: "GET",
              depth: 0,
            },
            attempts: 1,
            errors: [
              {
                attempt: 1,
                code: "handler_failed",
                message: "boom",
                retryable: true,
              },
            ],
          },
        ],
        next: 1,
        ended: true,
      };
    case "run.retry_failed":
      return { readmitted: 1 };
    case "run.abort":
      return {
        run_id: RUN_ID,
        lifecycle: "stopped",
        stop_reason: { kind: "abort", by: "client" },
        started_at: "2026-01-01T00:00:00Z",
        ended_at: "2026-01-01T00:00:00Z",
        needs: "foxhound",
        completeness: "incomplete",
      };
    case "shutdown":
    case "close":
      return {};
    default:
      return undefined;
  }
}

interface SeedStreamState {
  maxInFlight: number;
  currentCredits: number;
  totalAdded: number;
}

function handleSeedsBatch(
  rawParams: unknown,
  state: SeedStreamState,
  emit: (message: Record<string, unknown>) => void,
): void {
  if (!isObjectRecord(rawParams)) return;
  const paramId = rawParams["id"];
  const rawSeeds = rawParams["seeds"];
  if (typeof paramId !== "number" || !Array.isArray(rawSeeds)) return;

  const batchLen = rawSeeds.length;
  state.currentCredits -= batchLen;
  const inFlight = INITIAL_CREDITS - state.currentCredits;
  if (inFlight > state.maxInFlight) state.maxInFlight = inFlight;

  if (batchLen > 0) {
    const answers = rawSeeds.map((entry) => {
      state.totalAdded += 1;
      const url = isObjectRecord(entry) && typeof entry["url"] === "string" ? entry["url"] : "";
      return {
        kind: "added",
        id: `r-${String(state.totalAdded)}`,
        url,
      };
    });
    emit({ jsonrpc: "2.0", method: "$/enqueued", params: { id: paramId, answers } });
    state.currentCredits += batchLen;
    emit({ jsonrpc: "2.0", method: "$/credit", params: { id: paramId, credits: batchLen } });
  }
  if (rawParams["end"] === true) {
    emit({
      jsonrpc: "2.0",
      id: paramId,
      result: { added: state.totalAdded, not_added: 0 },
    });
  }
}

export interface SeedScriptedEngine {
  readonly transport: Transport;
  readonly messages: readonly PlayedMessage[];
  getMaxInFlight(): number;
}

/**
 * Minimal in-memory engine speaking `hello`, `crawl.start`, `run.add_seeds`
 * (`$/credit` -> `$/seeds` -> `$/enqueued`), `run.export`, `export.save_as`,
 * `run.outcomes`, `run.retry_failed`, and `run.abort`.
 */
export function createSeedScriptedEngine(recordMessages = true): SeedScriptedEngine {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const messages: PlayedMessage[] = [];
  const state: SeedStreamState = { maxInFlight: 0, currentCredits: 0, totalAdded: 0 };
  let buffered = "";
  let engineController: ReadableStreamDefaultController<Uint8Array> | undefined;

  const emit = (message: Record<string, unknown>): void => {
    if (recordMessages) messages.push({ from: "engine", message });
    engineController?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
  };

  const closeEngine = (): void => {
    try {
      engineController?.close();
    } catch {
      // Stream already closed.
    }
  };

  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      engineController = controller;
    },
  });

  const handleLine = (line: string): void => {
    if (line.trim() === "") return;
    const parsed: unknown = JSON.parse(line);
    if (!isObjectRecord(parsed)) return;
    if (recordMessages) messages.push({ from: "client", message: parsed });

    const method = parsed["method"];
    const id = parsed["id"];
    if (method === "run.add_seeds" && typeof id === "number") {
      state.currentCredits = INITIAL_CREDITS;
      state.totalAdded = 0;
      emit({ jsonrpc: "2.0", method: "$/credit", params: { id, credits: INITIAL_CREDITS } });
      return;
    }
    if (method === "$/seeds") {
      handleSeedsBatch(parsed["params"], state, emit);
      return;
    }
    const result = staticResult(method);
    if (result !== undefined) {
      emit({ jsonrpc: "2.0", id, result });
    }
  };

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffered += decoder.decode(chunk, { stream: true });
      let newline = buffered.indexOf("\n");
      while (newline !== -1) {
        const line = buffered.slice(0, newline);
        buffered = buffered.slice(newline + 1);
        handleLine(line);
        newline = buffered.indexOf("\n");
      }
    },
    close: closeEngine,
  });

  return {
    transport: { readable, writable },
    messages,
    getMaxInFlight: () => state.maxInFlight,
  };
}
