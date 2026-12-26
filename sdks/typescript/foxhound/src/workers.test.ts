// Unit tests for multi-process Crawl worker IPC teardown (`workers.ts` and
// `worker-entry.ts`, ADR 0024): verifies async EPIPE suppression on stop,
// listener cleanup on synchronous send throw, non-hanging teardown when spawn
// leaves `pid === undefined`, and error-message flushing before worker exit.
import { fork, type ChildProcess } from "node:child_process";
import { EventEmitter } from "node:events";
import { createServer } from "node:net";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  stopChildren,
  waitForSignal,
  type ParentToWorkerMessage,
  type WorkerChild,
} from "./workers.ts";

const WORKER_ENTRY_PATH = fileURLToPath(new URL("./worker-entry.ts", import.meta.url));
const FIXTURE_CRAWL_URL = new URL("../tests/programs/two-page-types.ts", import.meta.url).href;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

class FakeWorkerChild extends EventEmitter implements WorkerChild {
  pid: number | undefined;
  connected: boolean;
  exitCode: number | null = null;
  signalCode: ChildProcess["signalCode"] = null;
  readonly stderr = new EventEmitter();
  readonly killSignals: (number | string)[] = [];
  readonly sendImpl: (
    message: ParentToWorkerMessage,
    callback?: (error: Error | null) => void,
  ) => boolean;

  constructor(options: {
    readonly pid: number | undefined;
    readonly connected: boolean;
    readonly sendImpl: (
      message: ParentToWorkerMessage,
      callback?: (error: Error | null) => void,
    ) => boolean;
  }) {
    super();
    this.pid = options.pid;
    this.connected = options.connected;
    this.sendImpl = options.sendImpl;
  }

  send(message: ParentToWorkerMessage, callback?: (error: Error | null) => void): boolean {
    return this.sendImpl(message, callback);
  }

  kill(signal: number | string = "SIGTERM"): boolean {
    this.killSignals.push(signal);
    return true;
  }
}

function errnoError(code: string, message: string): Error & { code?: string } {
  const error: Error & { code?: string } = new Error(message);
  error.code = code;
  return error;
}

describe("workers IPC teardown", () => {
  it("passes an error callback on stopChildren send and suppresses async EPIPE without leaving error listeners", async () => {
    let sawCallback = false;
    const child = new FakeWorkerChild({
      pid: 4242,
      connected: true,
      sendImpl: (_message, callback) => {
        const epipe = errnoError("EPIPE", "write EPIPE");
        queueMicrotask(() => {
          if (typeof callback === "function") {
            sawCallback = true;
            callback(epipe);
          } else {
            // Mirrors Node.js ChildProcess.send: without a callback, async send
            // errors are emitted as an `'error'` event on the child.
            child.emit("error", epipe);
          }
          // Also emit an async channel disconnect error during teardown.
          child.emit("error", errnoError("EPIPE", "write EPIPE"));
          child.exitCode = 0;
          child.emit("exit", 0, null);
        });
        return false;
      },
    });

    await stopChildren([child]);

    expect(sawCallback).toBe(true);
    // No permanent empty `'error'` listener left behind after teardown.
    expect(child.listenerCount("error")).toBe(0);
  });

  it("cleans up all listeners and timer when waitForSignal child.send throws synchronously", async () => {
    const child = new FakeWorkerChild({
      pid: 4243,
      connected: true,
      sendImpl: () => {
        throw errnoError("ERR_IPC_CHANNEL_CLOSED", "Channel closed");
      },
    });

    await expect(waitForSignal(child, { type: "serve", runId: "run-1" }, "ready")).rejects.toThrow(
      "Channel closed",
    );

    expect(child.listenerCount("message")).toBe(0);
    expect(child.listenerCount("exit")).toBe(0);
    expect(child.listenerCount("error")).toBe(0);
    expect(child.stderr.listenerCount("data")).toBe(0);
  });

  it("does not hang in stopChildren when spawn failed and child.pid is undefined", async () => {
    const child = new FakeWorkerChild({
      pid: undefined,
      connected: false,
      sendImpl: () => false,
    });

    const startedAt = Date.now();
    await stopChildren([child]);
    const elapsedMs = Date.now() - startedAt;

    expect(child.killSignals).toEqual([]);
    expect(child.listenerCount("exit")).toBe(0);
    expect(elapsedMs).toBeLessThan(500);
  });

  it("flushes worker-entry error messages over IPC before exiting", async () => {
    const child = fork(WORKER_ENTRY_PATH, [], {
      stdio: ["ignore", "ignore", "ignore", "ipc"],
    });
    const messages: unknown[] = [];
    child.on("message", (raw: unknown) => {
      messages.push(raw);
    });

    const exited = new Promise<number | null>((resolveExit) => {
      child.once("exit", (code) => resolveExit(code));
    });

    const init: ParentToWorkerMessage = {
      type: "init",
      module: "./nonexistent-crawl-module.ts",
      moduleUrl: "file:///nonexistent-crawl-module.ts",
      exportName: "default",
      target: { kind: "remote", url: "http://127.0.0.1:1", token: "unused" },
    };
    child.send(init);

    const exitCode = await exited;
    expect(exitCode).toBe(1);
    expect(messages).toContainEqual(
      expect.objectContaining({
        type: "error",
        kind: "not_importable",
        module: "./nonexistent-crawl-module.ts",
        exportName: "default",
      }),
    );
  });

  it("rethrows non-IPC errors emitted during stopChildren teardown", async () => {
    const child = new FakeWorkerChild({
      pid: 4244,
      connected: true,
      sendImpl: () => true,
    });

    const stopping = stopChildren([child]);
    expect(() => child.emit("error", errnoError("EACCES", "permission denied"))).toThrow(
      "permission denied",
    );

    child.exitCode = 0;
    child.emit("exit", 0, null);
    await stopping;
    expect(child.listenerCount("error")).toBe(0);
  });

  it("does not crash with ERR_UNHANDLED_REJECTION when crawl.serve rejects before ready IPC resolves", async () => {
    let closeClientSocket: (() => Promise<void>) | undefined;
    const { promise: serveReceived, resolve: markServeReceived } = Promise.withResolvers<void>();
    const server = createServer((socket) => {
      closeClientSocket = () =>
        new Promise<void>((resolveClosed) => {
          if (socket.destroyed) {
            resolveClosed();
            return;
          }
          socket.once("close", () => resolveClosed());
          socket.destroy();
        });
      let buffer = "";
      socket.setEncoding("utf8");
      socket.on("data", (chunk: string) => {
        buffer += chunk;
        for (;;) {
          const newline = buffer.indexOf("\n");
          if (newline === -1) break;
          const line = buffer.slice(0, newline);
          buffer = buffer.slice(newline + 1);
          if (line.trim() === "") continue;
          const parsed: unknown = JSON.parse(line);
          if (!isRecord(parsed)) continue;
          if (parsed.method === "hello") {
            const params = isRecord(parsed.params) ? parsed.params : {};
            const protocolVersion =
              typeof params.protocol_version === "string" ? params.protocol_version : "1";
            socket.write(
              `${JSON.stringify({
                jsonrpc: "2.0",
                id: parsed.id,
                result: {
                  protocol_version: protocolVersion,
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "test-engine",
                },
              })}\n`,
            );
          } else if (parsed.method === "crawl.serve") {
            markServeReceived();
          }
        }
      });
    });

    await new Promise<void>((resolveListen, rejectListen) => {
      server.once("error", rejectListen);
      server.listen(0, "127.0.0.1", () => resolveListen());
    });
    const address = server.address();
    if (address === null || typeof address === "string") {
      server.close();
      throw new Error("expected TCP server address");
    }

    // Hold the `"ready"` IPC completion callback until the worker's engine socket has
    // closed and yielded two event-loop turns, deterministically keeping `await sendToParent`
    // suspended while `calls.call("crawl.serve", ...)` rejects.
    const gateReadySendPreload = `data:text/javascript,${encodeURIComponent(
      `import net from "node:net";
       const origSend = process.send?.bind(process);
       const origConnect = net.Socket.prototype.connect;
       let releaseReady;
       let socketClosed = false;
       const tryRelease = () => {
         if (releaseReady && socketClosed) {
           const fn = releaseReady;
           releaseReady = undefined;
           setImmediate(() => setImmediate(fn));
         }
       };
       net.Socket.prototype.connect = function (...args) {
         this.once("close", () => {
           socketClosed = true;
           tryRelease();
         });
         return origConnect.apply(this, args);
       };
       if (origSend) {
         process.send = (msg, ...rest) => {
           if (msg && typeof msg === "object" && msg.type === "ready" && typeof rest.at(-1) === "function") {
             const cb = rest.pop();
             return origSend(msg, ...rest, (err) => {
               releaseReady = () => cb(err);
               tryRelease();
             });
           }
           return origSend(msg, ...rest);
         };
       }`,
    )}`;
    const child = fork(WORKER_ENTRY_PATH, [], {
      execArgv: [...process.execArgv, "--import", gateReadySendPreload],
      stdio: ["ignore", "ignore", "pipe", "ipc"],
    });
    const stderrChunks: string[] = [];
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (chunk: string) => {
      stderrChunks.push(chunk);
    });

    try {
      const {
        promise: connected,
        resolve: markConnected,
        reject: rejectConnected,
      } = Promise.withResolvers<void>();
      const { promise: readyReceived, resolve: markReadyReceived } = Promise.withResolvers<void>();
      const onMessage = (raw: unknown) => {
        if (!isRecord(raw)) return;
        if (raw.type === "connected") {
          markConnected();
        } else if (raw.type === "ready") {
          markReadyReceived();
        } else if (raw.type === "error") {
          rejectConnected(new Error(String(raw.message)));
        }
      };
      child.on("message", onMessage);
      const closed = new Promise<number | null>((resolveClosed) => {
        child.once("close", (code) => {
          child.off("message", onMessage);
          resolveClosed(code);
        });
      });

      const init: ParentToWorkerMessage = {
        type: "init",
        module: "../tests/programs/two-page-types.ts",
        moduleUrl: FIXTURE_CRAWL_URL,
        exportName: "crawl",
        target: {
          kind: "daemon",
          address: { tcp: `127.0.0.1:${String(address.port)}` },
          token: "test-token",
        },
      };
      child.send(init);
      await connected;

      child.send({ type: "serve", runId: "run-early-reject" } satisfies ParentToWorkerMessage);
      await Promise.all([serveReceived, readyReceived]);

      // Close the engine socket while `await sendToParent({ type: "ready" })` is held
      // in the child so `calls.call("crawl.serve", ...)` rejects before `await serving`.
      if (closeClientSocket !== undefined) {
        await closeClientSocket();
      }

      const exitCode = await closed;
      const stderr = stderrChunks.join("");
      expect(stderr).not.toContain("ERR_UNHANDLED_REJECTION");
      expect(stderr).not.toContain("UnhandledPromiseRejection");
      expect(exitCode).toBe(0);
    } finally {
      if (child.exitCode === null) {
        child.kill("SIGKILL");
      }
      if (closeClientSocket !== undefined) {
        await closeClientSocket();
      }
      await new Promise<void>((resolveClose) => server.close(() => resolveClose()));
    }
  });
});
