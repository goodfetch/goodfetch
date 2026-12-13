// On-demand TypeScript SDK and shared adapter microbenchmarks using `mitata`
// and Node's Event Loop Utilization (`performance.eventLoopUtilization`)
// (Spec #4664 / #4711). Runs strictly outside fast PR merge gates:
//   pnpm run bench:ts
import { performance } from "node:perf_hooks";
import { bench, group, run } from "mitata";
import { toJsonValue } from "../../adapters/collie/shared/index.ts";
import { decodeBase64Chunk } from "../../sdks/typescript/collie-client/src/file-saving.ts";
import { LineDecoder } from "../../sdks/typescript/collie-client/src/framing.ts";

const samplePayload = {
  run_id: "r-bench-001",
  page_id: "p-bench-001",
  metadata: {
    url: "https://example.test/products/widget-42",
    status: 200,
    headers: { "content-type": "text/html; charset=utf-8", "cache-control": "public" },
    nested: {
      tags: ["bench", "collie", "adapter"],
      metrics: { bytes: 65536, depth: 3, omitted: undefined },
    },
  },
  items: Array.from({ length: 16 }, (_, idx) => ({
    id: idx,
    title: `Item ${idx}`,
    active: idx % 2 === 0,
    optional: idx % 3 === 0 ? undefined : `v-${idx}`,
  })),
};

const rawChunk = Buffer.alloc(64 * 1024, 0xab);
const base64Chunk = rawChunk.toString("base64");

const encodedLine = Buffer.from(
  `${JSON.stringify({ jsonrpc: "2.0", id: 1, result: samplePayload })}\n`,
);
const splitChunkA = encodedLine.subarray(0, Math.floor(encodedLine.byteLength / 2));
const splitChunkB = encodedLine.subarray(Math.floor(encodedLine.byteLength / 2));

const eluBefore = performance.eventLoopUtilization();

group("TS SDK & shared adapter hot paths", () => {
  bench("LineDecoder: single-chunk newline frame", () => {
    const decoder = new LineDecoder();
    let count = 0;
    decoder.push(encodedLine, () => {
      count += 1;
      return true;
    });
    return count;
  });

  bench("LineDecoder: split two-chunk frame", () => {
    const decoder = new LineDecoder();
    let count = 0;
    const onLine = (): boolean => {
      count += 1;
      return true;
    };
    decoder.push(splitChunkA, onLine);
    decoder.push(splitChunkB, onLine);
    return count;
  });

  bench("file-saving: single-copy decodeBase64Chunk (64 KiB)", () => {
    return decodeBase64Chunk(base64Chunk);
  });

  bench("adapters/shared: toJsonValue nested payload", () => {
    return toJsonValue(samplePayload);
  });
});

await run();
await new Promise<void>((resolveTick) => {
  setImmediate(resolveTick);
});

const eluDelta = performance.eventLoopUtilization(eluBefore);
process.stdout.write(
  `\nEvent Loop Utilization (ELU): utilization=${(eluDelta.utilization * 100).toFixed(2)}% active=${eluDelta.active.toFixed(2)}ms idle=${eluDelta.idle.toFixed(2)}ms\n`,
);
