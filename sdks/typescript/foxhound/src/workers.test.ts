// Unit tests for multi-process Crawl worker IPC teardown (`workers.ts` and
// `worker-entry.ts`, ADR 0024): verifies async EPIPE suppression on stop,
// listener cleanup on synchronous send throw, non-hanging teardown when spawn
// leaves `pid === undefined`, and error-message flushing before worker exit.
import { fork, type ChildProcess } from "node:child_process";
import { EventEmitter } from "node:events";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  stopChildren,
  waitForSignal,
  type ParentToWorkerMessage,
  type WorkerChild,
} from "./workers.ts";

const WORKER_ENTRY_PATH = fileURLToPath(new URL("./worker-entry.ts", import.meta.url));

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
});
