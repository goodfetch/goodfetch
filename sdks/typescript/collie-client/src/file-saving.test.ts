// The program's side of file saving (ADR 0116) against the real
// filesystem: a file lands whole or not at all, and a failure is
// `path_not_writable` or `file_write_failed` with side `program`, its OS
// error chained as the cause. The save helper over a Connection whose
// engine the test plays: the engine writes the path, or streams the bytes
// for the SDK to write.
import { spawn, type ChildProcess } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ClientConnection, type Reached } from "./client-connection.ts";
import {
  ChunkQueue,
  decodeBase64Chunk,
  FileSaving,
  isUnsupportedDirSyncCode,
  saveFile,
  syncFolder,
  writeFileWhole,
} from "./file-saving.ts";
import { Checkpoint, RunTrace } from "./run-copies.ts";
import {
  collieErrorClasses,
  ConnectionLostError,
  FileWriteFailedError,
  GoodfetchError,
  PathNotWritableError,
  RunNotFoundError,
} from "./generated/errors.ts";
import { collieOperationClasses, collieOperationNames } from "./generated/operations.ts";
import {
  APPLE_OS_CODES,
  CALL_PLACEHOLDER,
  FILE_CALL_PATH_FIX_DEFAULT,
  FILE_CALL_PATH_FIX_TEMPLATES,
  FILE_PATH_FIX_DEFAULT,
  FILE_PATH_FIX_MESSAGES,
  FOLDER_CALL_PATH_FIX_DEFAULT,
  FOLDER_CALL_PATH_FIX_TEMPLATES,
  FOLDER_PATH_FIX_DEFAULT,
  FOLDER_PATH_FIX_MESSAGES,
  FORBIDDEN_CHARS,
  LINUX_OS_CODES,
  NAME_MAX_BYTES,
  PATH_REASONS,
  POSIX_COMMON_OS_CODES,
  POSIX_ERROR_REASONS,
  UNSUPPORTED_DIR_SYNC_APPLE_CODES,
  UNSUPPORTED_DIR_SYNC_POSIX_CODES,
  WINDOWS_ERROR_NAMES,
  WINDOWS_ERROR_REASONS,
  WINDOWS_RESERVED_DEVICE_NAMES,
} from "./generated/saved-file.ts";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";

let folder: string;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "file-saving-"));
});

afterEach(async () => {
  await chmod(folder, 0o700).catch(() => undefined);
  await rm(folder, { recursive: true, force: true });
});

const bytes = (text: string): Uint8Array => new TextEncoder().encode(text);

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("the write succeeded");
}

/** The names in `at`, the temporary files among them. */
async function namesIn(at: string): Promise<string[]> {
  return (await readdir(at)).toSorted();
}

const saveAs = { call: "saveAs" } as const;

/** A small CSV file in two parts. */
async function* csvParts(): AsyncIterable<Uint8Array> {
  yield bytes("a,b\n");
  yield bytes("1,2\n");
}
const runsAsRoot = process.getuid?.() === 0;

function asRecord(value: unknown): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("expected object record");
  }
  return Object.fromEntries(Object.entries(value));
}

function runStarted(runId: string): Record<string, unknown> {
  return {
    run_id: runId,
    started_as: "new",
    lifecycle: "running",
    run_epoch: 1,
  };
}

function runReport(
  runId: string,
  lifecycle: string,
  error?: Record<string, unknown>,
  warnings: unknown[] = [],
): Record<string, unknown> {
  return {
    run_id: runId,
    lifecycle,
    verdict: lifecycle === "failed" ? "needs_review" : "verified",
    completeness: lifecycle === "finished" ? "complete" : "incomplete",
    started_at: "2026-12-16T00:00:00Z",
    ended_at: "2026-12-16T00:00:01Z",
    usage: {},
    warnings,
    ...(error !== undefined ? { error } : {}),
  };
}

describe("writeFileWhole", () => {
  test("makes the missing folders and leaves only the file", async () => {
    const path = join(folder, "a", "b", "report.pdf");

    await writeFileWhole(path, bytes("%PDF"), saveAs);

    expect(await readFile(path, "utf8")).toBe("%PDF");
    expect(await namesIn(join(folder, "a", "b"))).toEqual(["report.pdf"]);
  });

  test("resolves a relative path against the working directory", async () => {
    const before = process.cwd();
    process.chdir(folder);
    try {
      await writeFileWhole(join("out", "page.html"), bytes("<html>"), saveAs);
    } finally {
      process.chdir(before);
    }

    expect(await readFile(join(folder, "out", "page.html"), "utf8")).toBe("<html>");
  });

  test("replaces a file at the path whole, from parts", async () => {
    const path = join(folder, "data.csv");
    await writeFile(path, "what it held, and longer than the new file");

    await writeFileWhole(path, csvParts(), saveAs);

    expect(await readFile(path, "utf8")).toBe("a,b\n1,2\n");
    expect(await namesIn(folder)).toEqual(["data.csv"]);
  });

  test("bounds the partial sibling name to <= 255 bytes for a 245-byte filename", async () => {
    const longName = `${"a".repeat(245)}.bin`;
    const path = join(folder, longName);

    await writeFileWhole(path, bytes("long-name-bytes"), saveAs);

    expect(await readFile(path, "utf8")).toBe("long-name-bytes");
    expect(await namesIn(folder)).toEqual([longName]);
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "raises path_not_writable in a folder the user cannot write, its OS error the cause",
    async () => {
      const locked = join(folder, "locked");
      await mkdir(locked);
      await chmod(locked, 0o500);
      const path = join(locked, "report.pdf");

      const error = await failure(writeFileWhole(path, bytes("%PDF"), saveAs));

      expect(error).toBeInstanceOf(PathNotWritableError);
      expect(error).toMatchObject({
        code: "path_not_writable",
        retryable: false,
        fix: "Give `saveAs` a path in a folder this user can write.",
        details: { reason: "permission_denied", os_code: "EACCES", path },
        cause: { code: "EACCES" },
      });
      await chmod(locked, 0o700);
      expect(await namesIn(locked)).toEqual([]);
    },
  );

  test("raises path_not_writable naming a folder at the path", async () => {
    const path = join(folder, "taken");
    await mkdir(path);

    const error = await failure(writeFileWhole(path, bytes("x"), saveAs));

    expect(error).toBeInstanceOf(PathNotWritableError);
    expect(error).toMatchObject({
      fix: "Give `saveAs` a file name, not a folder.",
      details: { reason: "is_a_directory", path },
    });
  });

  test("raises path_not_writable when a parent folder is a file", async () => {
    await writeFile(join(folder, "plain"), "a file");
    const path = join(folder, "plain", "inner", "report.pdf");

    const error = await failure(writeFileWhole(path, bytes("x"), saveAs));

    expect(error).toBeInstanceOf(PathNotWritableError);
    expect(error).toMatchObject({
      fix: "Give `saveAs` a path whose parent folders are folders, not files.",
      details: { reason: "not_a_directory", path },
    });
    expect(error).toHaveProperty("cause.code");
  });

  test("raises path_not_writable for a path that names no file", async () => {
    const error = await failure(writeFileWhole(`${folder}/`, bytes("x"), saveAs));

    expect(error).toBeInstanceOf(PathNotWritableError);
    expect(error).toMatchObject({ details: { reason: "invalid_filename", os_code: null } });
  });

  test("leaves the path as it was when the signal aborts mid-write", async () => {
    const path = join(folder, "data.csv");
    await writeFile(path, "what it held");
    const controller = new AbortController();

    async function* parts(): AsyncIterable<Uint8Array> {
      yield bytes("first part\n");
      controller.abort(new Error("deadline"));
      yield bytes("second part\n");
    }
    const error = await failure(
      writeFileWhole(path, parts(), { ...saveAs, signal: controller.signal }),
    );

    expect(error).toEqual(new Error("deadline"));
    expect(await readFile(path, "utf8")).toBe("what it held");
    expect(await namesIn(folder)).toEqual(["data.csv"]);
  });

  test("names the call given in the fix", async () => {
    const path = join(folder, "taken");
    await mkdir(path);

    const error = await failure(writeFileWhole(path, bytes("x"), { call: "screenshot()" }));

    expect(error).toMatchObject({ fix: "Give `screenshot()` a file name, not a folder." });
  });
});

describe("FileSaving", () => {
  test("abort removes the temporary file and leaves the path as it was", async () => {
    const path = join(folder, "data.csv");
    await writeFile(path, "what it held");

    const saving = await FileSaving.create(path, saveAs);
    await saving.write(bytes("half a file"));
    expect((await namesIn(folder)).filter((name) => name.endsWith(".partial"))).toHaveLength(1);
    await saving.abort();

    expect(await readFile(path, "utf8")).toBe("what it held");
    expect(await namesIn(folder)).toEqual(["data.csv"]);
  });
});

/** A tmpfs of `size` bytes over a folder, mounted in a user and mount namespace of a `sleep` the test kills. */
interface SmallFilesystem {
  /** The folder as this process reaches it, through the sleeper's root. */
  readonly inside: string;
  readonly sleeper: ChildProcess;
}

/** The test-only `unshare` that `ci/os-services.sh setup` installs. */
const TEST_UNSHARE = "/usr/local/libexec/goodfetch-test-tools/unshare";

async function smallFilesystem(size: number): Promise<SmallFilesystem> {
  const small = join(folder, "small");
  await mkdir(small);
  const sleeper = spawn(
    existsSync(TEST_UNSHARE) ? TEST_UNSHARE : "unshare",
    [
      "--user",
      "--map-root-user",
      "--mount",
      "sh",
      "-c",
      'mount -t tmpfs -o size="$2" tmpfs "$1" && touch "$1/.mounted" && exec sleep 600',
      "sh",
      small,
      String(size),
    ],
    { stdio: "ignore" },
  );
  const inside = join("/proc", String(sleeper.pid), "root", small);
  for (let tries = 0; tries < 500; tries += 1) {
    if (existsSync(join(inside, ".mounted"))) {
      await unlink(join(inside, ".mounted"));
      return { inside, sleeper };
    }
    await new Promise((settle) => setTimeout(settle, 10));
  }
  sleeper.kill();
  throw new Error(
    `\`${TEST_UNSHARE}\` mounted no tmpfs over ${small}: run \`ci/os-services.sh setup\``,
  );
}

describe.runIf(process.platform === "linux")("on a full filesystem", () => {
  let mounted: SmallFilesystem | undefined;

  afterEach(() => {
    mounted?.sleeper.kill();
    mounted = undefined;
  });

  test("raises file_write_failed with side program, and keeps the file it replaced", async () => {
    mounted = await smallFilesystem(64 * 1024);
    const path = join(mounted.inside, "data.bin");
    await writeFile(path, "what it held");

    const error = await failure(writeFileWhole(path, new Uint8Array(256 * 1024), saveAs));

    expect(error).toBeInstanceOf(FileWriteFailedError);
    expect(error).toMatchObject({
      code: "file_write_failed",
      retryable: false,
      details: { reason: "storage_full", os_code: "ENOSPC", path, side: "program" },
      cause: { code: "ENOSPC" },
    });
    expect(await readFile(path, "utf8")).toBe("what it held");
    expect(await namesIn(mounted.inside)).toEqual(["data.bin"]);
  });
});

/** A Connection to `engine`, past its hello. */
async function connected(engine: PlayedEngine, reached?: Reached): Promise<ClientConnection> {
  const opening = ClientConnection.open({
    transport: engine.transport,
    reached,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  const hello = await engine.next();
  engine.send({
    jsonrpc: "2.0",
    id: hello.id,
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.1.0",
      engine_instance: "0123456789abcdef",
    },
  });
  return opening;
}

const LOCAL_DAEMON: Reached = {
  kind: "daemon",
  home: "/tmp/goodfetch-home",
  url: "/tmp/goodfetch.sock",
};

const REMOTE_DAEMON: Reached = {
  kind: "remote",
  home: null,
  url: "https://daemon.example/rpc",
};

describe("saveFile", () => {
  test("gives a local engine the absolute path, and writes nothing when it wrote the file", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    const path = join(folder, "report.pdf");

    const saving = saveFile(connection, "download.save_as", { download_id: "d1" }, path, saveAs);
    const call = await engine.next();
    engine.send({ jsonrpc: "2.0", id: call.id, result: { written: true } });

    expect(await saving).toEqual({ written: true });
    expect(call).toMatchObject({
      method: "download.save_as",
      params: { download_id: "d1", path },
    });
    expect(await namesIn(folder)).toEqual([]);
    await connection.close();
  });

  test("writes the chunks the engine streams when it did not write the file, granting credits", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    const path = join(folder, "out", "data.csv");

    const saving = saveFile(connection, "download.save_as", { download_id: "d1" }, path, saveAs);
    const call = await engine.next();
    const credit = await engine.next();
    for (const [offset, part] of [
      [0, "a,b\n"],
      [4, "1,2\n"],
    ] as const) {
      engine.send({
        jsonrpc: "2.0",
        method: "$/chunk",
        params: { id: call.id, offset, data: Buffer.from(part).toString("base64") },
      });
    }
    engine.send({ jsonrpc: "2.0", id: call.id, result: { written: false } });

    expect(await saving).toEqual({ written: false });
    expect(credit).toMatchObject({ method: "$/credit", params: { id: call.id, credits: 16 } });
    expect(await readFile(path, "utf8")).toBe("a,b\n1,2\n");
    expect(await namesIn(join(folder, "out"))).toEqual(["data.csv"]);
    await connection.close();
  });

  test("writes an empty file when the engine streams none and did not write it", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    const path = join(folder, "empty.txt");

    const saving = saveFile(connection, "download.save_as", { download_id: "d1" }, path, saveAs);
    const call = await engine.next();
    engine.send({ jsonrpc: "2.0", id: call.id, result: { written: false } });

    await saving;
    expect(await readFile(path, "utf8")).toBe("");
    await connection.close();
  });

  test("leaves the path as it was when the engine fails the call mid-stream", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    const path = join(folder, "data.csv");
    await writeFile(path, "what it held");

    const saving = saveFile(connection, "download.save_as", { download_id: "d1" }, path, saveAs);
    const call = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call.id, offset: 0, data: Buffer.from("half").toString("base64") },
    });
    engine.send({
      jsonrpc: "2.0",
      id: call.id,
      error: {
        code: -32000,
        message: "the page crashed",
        data: { code: "page_crashed", retryable: true },
      },
    });

    const error = await failure(saving);

    expect(error).toMatchObject({ code: "page_crashed" });
    expect(await readFile(path, "utf8")).toBe("what it held");
    expect(await namesIn(folder)).toEqual(["data.csv"]);
    await connection.close();
  });

  test("fails with its own write's error and cancels the call when a streamed chunk cannot be written", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    await writeFile(join(folder, "a-file"), "a file");
    const path = join(folder, "a-file", "data.csv");

    const saving = saveFile(connection, "download.save_as", { download_id: "d1" }, path, saveAs);
    const call = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call.id, offset: 0, data: Buffer.from("half").toString("base64") },
    });

    const error = await failure(saving);

    expect(error).toMatchObject({ code: "path_not_writable" });
    expect(engine.written).toContainEqual(
      expect.objectContaining({ method: "$/cancel", params: { id: call.id } }),
    );
    expect(await namesIn(folder)).toEqual(["a-file"]);
    await connection.close();
  });

  test("rejects hostile paths locally before resolving or calling an attached engine", async () => {
    const engine = playedEngine();
    const connection = await connected(engine);
    const hostilePaths = [
      "../escape.json",
      `${folder}/../escape.json`,
      join(folder, "CON"),
      join(folder, "aux.txt"),
      join(folder, "trailing."),
      join(folder, "trailing "),
      join(folder, "bad\u0000name.json"),
      join(folder, "bad\u0007name.json"),
      "\\\\?\\C:\\evil.json",
      "\\\\.\\pipe\\evil",
      "\\\\host\\share\\evil.json",
      join(folder, "file.json:stream"),
      join(folder, "bad<name>.json"),
      join(folder, `${"a".repeat(256)}.json`),
      join(folder, "cafe\u0301.json"),
      ".",
      `${folder}/.`,
    ];

    for (const hostile of hostilePaths) {
      const error = await failure(
        saveFile(connection, "export.save_as", { export_id: "e1" }, hostile, saveAs),
      );
      expect(error).toBeInstanceOf(PathNotWritableError);
      expect(error).toMatchObject({
        code: "path_not_writable",
        details: { reason: "invalid_filename", path: hostile },
      });
    }
    // None of the hostile paths reached the attached engine (no `resolve(path)` bypass).
    expect(engine.written).toHaveLength(1);
    await connection.close();
  });

  test("allows leading and intermediate current-directory segments in writeFileWhole", async () => {
    const before = process.cwd();
    process.chdir(folder);
    try {
      await writeFileWhole("./out.json", bytes("{}"), saveAs);
      await writeFileWhole("dir/./nested.json", bytes("[]"), saveAs);
    } finally {
      process.chdir(before);
    }

    expect(await readFile(join(folder, "out.json"), "utf8")).toBe("{}");
    expect(await readFile(join(folder, "dir", "nested.json"), "utf8")).toBe("[]");
  });

  test("decodes base64 chunks in a single copy and streams multi-megabyte files accurately", async () => {
    const raw = Buffer.alloc(64 * 1024);
    for (let i = 0; i < raw.length; i += 1) {
      raw[i] = i & 0xff;
    }
    const decoded = decodeBase64Chunk(raw.toString("base64"));
    expect(decoded).toBeInstanceOf(Uint8Array);
    expect(decoded.byteLength).toBe(raw.byteLength);
    expect(Buffer.compare(decoded, raw)).toBe(0);

    const engine = playedEngine();
    const connection = await connected(engine);
    const path = join(folder, "multi-mb.bin");
    const chunkCount = 32; // 32 * 64 KiB = 2 MiB
    const encodedChunk = raw.toString("base64");

    const saving = saveFile(connection, "download.save_as", { download_id: "d-big" }, path, saveAs);
    const call = await engine.next();
    for (let i = 0; i < chunkCount; i += 1) {
      engine.send({
        jsonrpc: "2.0",
        method: "$/chunk",
        params: { id: call.id, offset: i * raw.byteLength, data: encodedChunk },
      });
    }
    engine.send({ jsonrpc: "2.0", id: call.id, result: { written: false } });

    expect(await saving).toEqual({ written: false });
    const written = await readFile(path);
    expect(written.byteLength).toBe(chunkCount * raw.byteLength);
    expect(Buffer.compare(written.subarray(0, raw.byteLength), raw)).toBe(0);
    expect(Buffer.compare(written.subarray(written.byteLength - raw.byteLength), raw)).toBe(0);
    await connection.close();
  });

  test("ChunkQueue stays O(CHUNKS_AHEAD) under sustained pipelined streaming and grows safely on bursts", () => {
    const queue = new ChunkQueue(16);
    for (let i = 0; i < 8; i += 1) {
      queue.push(Uint8Array.of(i));
    }
    // Sustained pipelining where the queue never drains to empty.
    for (let i = 8; i < 512; i += 1) {
      const popped = queue.shift();
      expect(popped?.[0]).toBe((i - 8) & 0xff);
      queue.push(Uint8Array.of(i & 0xff));
      expect(queue.capacity).toBe(16);
      expect(queue.length).toBe(8);
    }
    // Burst past initial capacity preserves strict FIFO order across wrap-around.
    for (let i = 512; i < 540; i += 1) {
      queue.push(Uint8Array.of(i & 0xff));
    }
    expect(queue.capacity).toBeGreaterThanOrEqual(36);
    for (let i = 504; i < 540; i += 1) {
      expect(queue.shift()?.[0]).toBe(i & 0xff);
    }
    expect(queue.shift()).toBeUndefined();
    expect(queue.length).toBe(0);
  });

  test.for([
    ["local daemon", LOCAL_DAEMON],
    ["remote daemon", REMOTE_DAEMON],
  ] as const)(
    "omits path for %s and streams credited chunks via public Checkpoint and RunTrace",
    async ([, reached]) => {
      const engine = playedEngine();
      const connection = await connected(engine, reached);
      const cpPath = join(folder, reached.kind, "cp.sqlite");
      const tracePath = join(folder, reached.kind, "trace.zip");

      const checkpoint = new Checkpoint(connection, {
        runId: "run-1",
        location: "/engine/cp.sqlite",
        size: 8,
        digest: "0".repeat(64),
        runEpoch: 1,
        journalPosition: 2,
        time: new Date("2026-12-15T00:00:00Z"),
      });
      const savingCp = checkpoint.saveAs(cpPath);
      const cpCall = await engine.next();
      const cpCredit = await engine.next();
      expect(cpCall).toMatchObject({
        method: "checkpoint.save_as",
        params: { run_id: "run-1", location: "/engine/cp.sqlite" },
      });
      expect(cpCall.params).not.toHaveProperty("path");
      expect(cpCredit).toMatchObject({
        method: "$/credit",
        params: { id: cpCall.id, credits: 16 },
      });
      engine.send({
        jsonrpc: "2.0",
        method: "$/chunk",
        params: { id: cpCall.id, offset: 0, data: Buffer.from("cp-bytes").toString("base64") },
      });
      const cpRegrant = await engine.next();
      expect(cpRegrant).toMatchObject({
        method: "$/credit",
        params: { id: cpCall.id, credits: 1 },
      });
      engine.send({
        jsonrpc: "2.0",
        id: cpCall.id,
        result: { size: 8, digest: "0".repeat(64), run_epoch: 1, written: false },
      });
      const cpSaved = await savingCp;
      expect(cpSaved.written).toBe(false);
      expect(await readFile(cpPath, "utf8")).toBe("cp-bytes");

      const trace = new RunTrace(connection, {
        runId: "run-1",
        location: "/engine/trace.zip",
        size: 11,
        digest: "1".repeat(64),
      });
      const savingTrace = trace.saveAs(tracePath);
      const traceCall = await engine.next();
      const traceCredit = await engine.next();
      expect(traceCall).toMatchObject({
        method: "trace.save_as",
        params: { run_id: "run-1", location: "/engine/trace.zip" },
      });
      expect(traceCall.params).not.toHaveProperty("path");
      expect(traceCredit).toMatchObject({
        method: "$/credit",
        params: { id: traceCall.id, credits: 16 },
      });
      engine.send({
        jsonrpc: "2.0",
        method: "$/chunk",
        params: {
          id: traceCall.id,
          offset: 0,
          data: Buffer.from("trace-bytes").toString("base64"),
        },
      });
      await engine.next();
      engine.send({
        jsonrpc: "2.0",
        id: traceCall.id,
        result: { size: 11, digest: "1".repeat(64), written: false },
      });
      const traceSaved = await savingTrace;
      expect(traceSaved.written).toBe(false);
      expect(await readFile(tracePath, "utf8")).toBe("trace-bytes");
      expect(await namesIn(join(folder, reached.kind))).toEqual(["cp.sqlite", "trace.zip"]);
      await connection.close();
    },
  );

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "reports replaced=true and durability=uncertain as nonretryable file_write_failed on post-install dir-open EACCES",
    async () => {
      const writeOnly = join(folder, "write-only");
      await mkdir(writeOnly);
      const target = join(writeOnly, "checkpoint.sqlite");
      await writeFile(target, "prior-bytes");
      await chmod(writeOnly, 0o300);

      try {
        const engine = playedEngine();
        const connection = await connected(engine, LOCAL_DAEMON);
        const checkpoint = new Checkpoint(connection, {
          runId: "run-1",
          location: "/engine/cp.sqlite",
          size: 9,
          digest: "0".repeat(64),
          runEpoch: 1,
          journalPosition: 2,
          time: new Date("2026-12-15T00:00:00Z"),
        });

        const saving = checkpoint.saveAs(target);
        const call = await engine.next();
        await engine.next(); // initial credits
        engine.send({
          jsonrpc: "2.0",
          method: "$/chunk",
          params: { id: call.id, offset: 0, data: Buffer.from("new-bytes").toString("base64") },
        });
        await engine.next(); // re-granted credit
        engine.send({
          jsonrpc: "2.0",
          id: call.id,
          result: { size: 9, digest: "0".repeat(64), run_epoch: 1, written: false },
        });

        const error = await failure(saving);
        expect(error).toBeInstanceOf(FileWriteFailedError);
        expect(error).not.toBeInstanceOf(PathNotWritableError);
        expect(error).toMatchObject({
          code: "file_write_failed",
          retryable: false,
          details: {
            reason: "permission_denied",
            os_code: "EACCES",
            path: target,
            side: "program",
            replaced: true,
            durability: "uncertain",
          },
          typedDetails: {
            reason: "permission_denied",
            osCode: "EACCES",
            path: target,
            side: "program",
            replaced: true,
            durability: "uncertain",
          },
          cause: { code: "EACCES" },
        });
        if (!(error instanceof FileWriteFailedError)) {
          throw new Error("expected FileWriteFailedError");
        }
        expect(error.message).not.toContain("holds what it held before");
        expect(error.message).not.toContain("nothing was written there");
        expect(error.fix).toContain("saveAs");
        // Independent reader sees the newly installed bytes, and zero partial files remain.
        expect(await readFile(target, "utf8")).toBe("new-bytes");
        await chmod(writeOnly, 0o700);
        expect(await namesIn(writeOnly)).toEqual(["checkpoint.sqlite"]);
        await connection.close();
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "does not roll back or clobber an intervening writer after post-install sync failure or abort()",
    async () => {
      const writeOnly = join(folder, "intervening");
      await mkdir(writeOnly);
      const target = join(writeOnly, "data.bin");
      await writeFile(target, "prior");
      await chmod(writeOnly, 0o300);

      try {
        const saving = await FileSaving.create(target, saveAs);
        await saving.write(bytes("writer-A"));
        const error = await failure(saving.finish());
        expect(error).toBeInstanceOf(FileWriteFailedError);
        expect(error).toMatchObject({
          details: { replaced: true, durability: "uncertain", os_code: "EACCES" },
        });

        // Writer B atomically replaces the destination after Writer A installed.
        await writeFile(target, "writer-B");
        // Calling abort() after installation must be a no-op and leave Writer B untouched.
        await saving.abort();
        expect(await readFile(target, "utf8")).toBe("writer-B");
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );

  test("preserves prior file and removes partial on pre-install rename failure and AbortSignal before rename", async () => {
    const dirAtTarget = join(folder, "becomes-dir");
    const savingDir = await FileSaving.create(dirAtTarget, saveAs);
    await savingDir.write(bytes("payload"));
    // Race: a directory appears at the target before rename.
    await mkdir(dirAtTarget);
    const renameErr = await failure(savingDir.finish());
    expect(renameErr).toBeInstanceOf(PathNotWritableError);
    expect(await namesIn(folder)).toEqual(["becomes-dir"]);

    // AbortSignal already aborted right as finish() is called (before rename).
    const path = join(folder, "aborted-before-rename.txt");
    await writeFile(path, "keep-me");
    const savingAbort = await FileSaving.create(path, saveAs);
    await savingAbort.write(bytes("discard-me"));
    const controller = new AbortController();
    controller.abort(new Error("cancelled-before-rename"));
    const abortErr = await failure(savingAbort.finish(controller.signal));
    expect(abortErr).toEqual(new Error("cancelled-before-rename"));
    expect(await readFile(path, "utf8")).toBe("keep-me");
    expect(await namesIn(folder)).toEqual(["aborted-before-rename.txt", "becomes-dir"]);
  });

  test("preserves prior file and cancels call when AbortSignal fires mid-stream over Daemon", async () => {
    const engine = playedEngine();
    const connection = await connected(engine, LOCAL_DAEMON);
    const path = join(folder, "mid-stream.bin");
    await writeFile(path, "original");
    const controller = new AbortController();

    const saving = saveFile(
      connection,
      "checkpoint.save_as",
      { run_id: "run-1", location: "/engine/cp.sqlite" },
      path,
      { call: "saveAs", signal: controller.signal },
    );
    const call = await engine.next();
    await engine.next(); // initial credits
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call.id, offset: 0, data: Buffer.from("partial-data").toString("base64") },
    });
    await engine.next(); // re-granted credit after first chunk written to .partial
    controller.abort(new Error("user-cancelled"));

    const error = await failure(saving);
    expect(error).toEqual(new Error("user-cancelled"));
    expect(engine.written).toContainEqual(
      expect.objectContaining({ method: "$/cancel", params: { id: call.id } }),
    );
    expect(await readFile(path, "utf8")).toBe("original");
    expect(await namesIn(folder)).toEqual(["mid-stream.bin"]);
    await connection.close();
  });

  test.for([
    ["EINVAL", true],
    ["ENOTSUP", true],
    ["EOPNOTSUPP", true],
    ["ENOSYS", true],
    ["EIO", false],
    ["ENOSPC", false],
    ["EDQUOT", false],
    ["EROFS", false],
    ["EACCES", false],
    ["EPERM", false],
    ["EBADF", false],
    ["ENOENT", false],
    [undefined, false],
  ] as const)("classifies dir-sync code %s as unsupported=%s", ([code, expected]) => {
    expect(isUnsupportedDirSyncCode(code)).toBe(expected);
  });

  test.for([
    ["ENODEV", "darwin", true],
    ["ENODEV", "linux", false],
    ["ENODEV", "freebsd", false],
    ["EINVAL", "darwin", true],
    ["EINVAL", "linux", true],
    ["ENOTSUP", "darwin", true],
    ["ENOTSUP", "linux", true],
    ["EOPNOTSUPP", "darwin", true],
    ["EOPNOTSUPP", "linux", true],
    ["ENOSYS", "darwin", true],
    ["ENOSYS", "linux", true],
    ["EIO", "darwin", false],
    ["EIO", "linux", false],
    ["ENOSPC", "darwin", false],
    ["ENOSPC", "linux", false],
    ["EACCES", "darwin", false],
    ["EACCES", "linux", false],
    ["EBADF", "darwin", false],
    ["EBADF", "linux", false],
    ["EROFS", "darwin", false],
    ["EROFS", "linux", false],
  ] as const)(
    "classifies dir-sync code %s on platform %s as unsupported=%s (ADR 0116)",
    ([code, platform, expected]) => {
      expect(isUnsupportedDirSyncCode(code, platform)).toBe(expected);
    },
  );

  test("imports canonical ADR 0116 generated Saved-file tables with full cross-language parity", () => {
    expect([...PATH_REASONS]).toEqual([
      "permission_denied",
      "read_only_filesystem",
      "is_a_directory",
      "not_a_directory",
      "invalid_filename",
      "file_too_large",
      "not_found",
    ]);
    expect(NAME_MAX_BYTES).toBe(255);
    expect([...FORBIDDEN_CHARS]).toEqual(["<", ">", '"', "|", "?", "*"]);
    expect(WINDOWS_RESERVED_DEVICE_NAMES.size).toBe(32);
    expect(WINDOWS_RESERVED_DEVICE_NAMES.has("COM\u00b9")).toBe(true);
    expect(WINDOWS_RESERVED_DEVICE_NAMES.has("LPT\u00b3")).toBe(true);
    expect(WINDOWS_RESERVED_DEVICE_NAMES.has("CONIN$")).toBe(true);
    expect(WINDOWS_RESERVED_DEVICE_NAMES.has("CONOUT$")).toBe(true);
    expect(POSIX_ERROR_REASONS["ENOSPC"]).toBe("storage_full");
    expect(POSIX_ERROR_REASONS["EDQUOT"]).toBe("quota_exceeded");
    expect(POSIX_COMMON_OS_CODES[9]).toBe("EBADF");
    expect(LINUX_OS_CODES[36]).toBe("ENAMETOOLONG");
    expect(APPLE_OS_CODES[63]).toBe("ENAMETOOLONG");
    expect(WINDOWS_ERROR_REASONS[112]).toBe("storage_full");
    expect(WINDOWS_ERROR_NAMES[112]).toBe("ERROR_DISK_FULL");
    expect([...UNSUPPORTED_DIR_SYNC_POSIX_CODES]).toEqual([
      "EINVAL",
      "ENOTSUP",
      "EOPNOTSUPP",
      "ENOSYS",
    ]);
    expect([...UNSUPPORTED_DIR_SYNC_APPLE_CODES]).toEqual(["ENODEV"]);
    expect(CALL_PLACEHOLDER).toBe("{call}");
    expect(FILE_CALL_PATH_FIX_TEMPLATES["is_a_directory"]).toBe(
      "Give `{call}` a file name, not a folder.",
    );
    expect(FILE_CALL_PATH_FIX_DEFAULT).toBe(
      "Give `{call}` a path in a folder this user can write.",
    );
    expect(FOLDER_CALL_PATH_FIX_TEMPLATES["invalid_filename"]).toBe(
      "Give `{call}` a folder name this filesystem accepts.",
    );
    expect(FOLDER_CALL_PATH_FIX_DEFAULT).toBe(
      "Give `{call}` a folder path in a parent folder this user can write.",
    );
    expect(FILE_PATH_FIX_MESSAGES["invalid_filename"]).toBe(
      "Give a file name this filesystem accepts.",
    );
    expect(FILE_PATH_FIX_DEFAULT).toBe("Give a path in a folder this user can write.");
    expect(FOLDER_PATH_FIX_MESSAGES["invalid_filename"]).toBe(
      "Give a folder path this filesystem accepts.",
    );
    expect(FOLDER_PATH_FIX_DEFAULT).toBe(
      "Give a folder path in a parent folder this user can write.",
    );
  });

  test.skipIf(process.platform === "win32")(
    "treats EINVAL on /dev/null fsync as unsupported no-op and propagates real open errors",
    async () => {
      await expect(syncFolder("/dev/null")).resolves.toBeUndefined();
      const missingErr = await failure(syncFolder(join(folder, "does-not-exist")));
      expect(missingErr).toMatchObject({ code: "ENOENT" });
    },
  );

  test("keeps wire message and credit counts bounded across 3 credited Daemon saves and a disabled control", async () => {
    const engine = playedEngine();
    const connection = await connected(engine, LOCAL_DAEMON);
    const beforeSaves = engine.written.length;

    for (let index = 0; index < 3; index += 1) {
      const target = join(folder, `credited-${index}.bin`);
      const saving = saveFile(
        connection,
        "checkpoint.save_as",
        { run_id: "run-e1", location: `/engine/cp-${index}.sqlite` },
        target,
        saveAs,
      );
      const call = await engine.next();
      const initCredit = await engine.next();
      expect(call.params).not.toHaveProperty("path");
      expect(initCredit).toMatchObject({
        method: "$/credit",
        params: { id: call.id, credits: 16 },
      });
      for (let chunk = 0; chunk < 2; chunk += 1) {
        engine.send({
          jsonrpc: "2.0",
          method: "$/chunk",
          params: {
            id: call.id,
            offset: chunk * 4,
            data: Buffer.from(`p${index}-${chunk}`).toString("base64"),
          },
        });
        const regrant = await engine.next();
        expect(regrant).toMatchObject({ method: "$/credit", params: { id: call.id, credits: 1 } });
      }
      engine.send({
        jsonrpc: "2.0",
        id: call.id,
        result: { size: 8, digest: "0".repeat(64), run_epoch: 1, written: false },
      });
      await saving;
      expect(await readFile(target, "utf8")).toBe(`p${index}-0p${index}-1`);
    }
    // Exactly 1 request + 1 initial credit + 2 per-chunk credits = 4 wire messages per save.
    expect(engine.written.length - beforeSaves).toBe(3 * 4);

    // Disabled control: 3 non-save RPCs emit zero $/credit messages.
    const beforeControl = engine.written.length;
    for (let index = 0; index < 3; index += 1) {
      const info = connection.call("engine.info", {});
      const call = await engine.next();
      engine.send({ jsonrpc: "2.0", id: call.id, result: { product: "collie" } });
      await info;
    }
    expect(engine.written.length - beforeControl).toBe(3);
    await connection.close();
  });

  test("interrupting a remote Daemon credited transfer raises connection_lost without auto-resend and requires explicit re-request", async () => {
    const first = playedEngine();
    const second = playedEngine();
    const reopening = ClientConnection.open({
      transport: first.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      reached: REMOTE_DAEMON,
      reconnect: {
        operationClasses: collieOperationClasses,
        reopen: async () => second.transport,
      },
    });
    const hello1 = await first.next();
    first.send({
      jsonrpc: "2.0",
      id: hello1.id,
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.1.0",
        engine_instance: "0123456789abcdef",
      },
    });
    const connection = await reopening;

    const cpBytes = Buffer.from("cp-bytes!!");
    const cpDigest = createHash("sha256").update(cpBytes).digest("hex");
    const checkpoint = new Checkpoint(connection, {
      runId: "run-4921",
      location: "/engine/cp.sqlite",
      size: cpBytes.length,
      digest: cpDigest,
      runEpoch: 1,
      journalPosition: 2,
      time: new Date("2026-12-16T00:00:00Z"),
    });

    const target = join(folder, "cp.sqlite");
    await writeFile(target, "prior-bytes");

    // 1. Mid-transfer link drop fails with connection_lost, leaves prior bytes & zero .partial.
    const interrupted = checkpoint.saveAs(target);
    const call1 = await first.next();
    await first.next(); // initial credits
    first.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call1.id, offset: 0, data: Buffer.from("partial-").toString("base64") },
    });
    await first.next(); // re-granted credit
    first.end();

    const dropErr = await failure(interrupted);
    expect(dropErr).toBeInstanceOf(ConnectionLostError);
    expect(dropErr).toMatchObject({ code: "connection_lost" });
    expect(dropErr).not.toBeInstanceOf(FileWriteFailedError);
    expect(await readFile(target, "utf8")).toBe("prior-bytes");
    expect(await namesIn(folder)).toEqual(["cp.sqlite"]);

    // 2. Client reconnects on `second`, greeting with hello and NEVER auto-resending checkpoint.save_as.
    const hello2 = await second.next();
    expect(hello2.method).toBe("hello");
    second.send({
      jsonrpc: "2.0",
      id: hello2.id,
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.1.0",
        engine_instance: "0123456789abcdef",
      },
    });

    // 3. Explicit authorized re-request succeeds with matching bytes & SHA-256 digest.
    const explicitSave = checkpoint.saveAs(target);
    const call2 = await second.next();
    expect(call2.method).toBe("checkpoint.save_as");
    expect(call2.params).not.toHaveProperty("path");
    await second.next(); // initial credits
    second.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call2.id, offset: 0, data: cpBytes.toString("base64") },
    });
    await second.next(); // re-granted credit
    second.send({
      jsonrpc: "2.0",
      id: call2.id,
      result: { size: cpBytes.length, digest: cpDigest, run_epoch: 1, written: false },
    });
    const saved = await explicitSave;
    expect(saved.written).toBe(false);
    expect(saved.digest).toBe(cpDigest);
    expect(
      createHash("sha256")
        .update(await readFile(target))
        .digest("hex"),
    ).toBe(cpDigest);

    // 4. Explicit request after source removal/revocation is refused without touching target.
    const revokedSave = checkpoint.saveAs(target);
    const call3 = await second.next();
    await second.next(); // initial credits
    second.send({
      jsonrpc: "2.0",
      id: call3.id,
      error: {
        code: -32001,
        message: "No Run has ID `run-4921`.",
        data: { code: "run_not_found", retryable: false, run_id: "run-4921" },
      },
    });
    const revokedErr = await failure(revokedSave);
    expect(revokedErr).toBeInstanceOf(RunNotFoundError);
    expect(await readFile(target, "utf8")).toBe("cp-bytes!!");
    expect(await namesIn(folder)).toEqual(["cp.sqlite"]);
    // Exactly hello + 2 explicit checkpoint.save_as calls on second link (zero auto-resend).
    expect(second.written.filter((m) => m.method === "checkpoint.save_as")).toHaveLength(2);
    await connection.close();
  });

  test("preserves simulated browser download_failed verbatim separately from connection_lost and file_write_failed", async () => {
    const engine = playedEngine();
    const connection = await connected(engine, LOCAL_DAEMON);
    const target = join(folder, "report.pdf");
    await writeFile(target, "prior-pdf");

    const saving = saveFile(
      connection,
      "download.save_as",
      { download_id: "run-1.download-1" },
      target,
      saveAs,
    );
    const call = await engine.next();
    await engine.next();
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call.id, offset: 0, data: Buffer.from("partial").toString("base64") },
    });
    await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: call.id,
      error: {
        code: -32000,
        message: "The browser download failed before completion.",
        data: {
          code: "download_failed",
          group: "unavailable",
          retryable: false,
          reason: "browser_aborted",
        },
      },
    });

    const err = await failure(saving);
    expect(err).toBeInstanceOf(GoodfetchError);
    expect(err).not.toBeInstanceOf(ConnectionLostError);
    expect(err).not.toBeInstanceOf(FileWriteFailedError);
    expect(err).toMatchObject({ code: "download_failed", retryable: false });
    expect(await readFile(target, "utf8")).toBe("prior-pdf");
    expect(await namesIn(folder)).toEqual(["report.pdf"]);
    await connection.close();
  });

  test("keeps lost acknowledgement after possible Attached replacement unknown, distinct from post-install dir-sync failure", async () => {
    const engine = playedEngine();
    const connection = await connected(engine, { kind: "attached", home: null, url: null });
    const target = join(folder, "attached-cp.sqlite");
    await writeFile(target, "before-attached");

    const saving = saveFile(
      connection,
      "checkpoint.save_as",
      { run_id: "run-1", location: "/engine/cp.sqlite" },
      target,
      saveAs,
    );
    const call = await engine.next();
    await engine.next();
    expect(call.params).toMatchObject({ path: target });
    // Attached engine replaces destination, then drops link before acknowledging.
    await writeFile(target, "installed-before-ack-lost");
    engine.end();

    const err = await failure(saving);
    expect(err).not.toBeInstanceOf(FileWriteFailedError);
    expect(err).not.toBeInstanceOf(PathNotWritableError);
    if (!(err instanceof GoodfetchError)) {
      throw new Error("expected GoodfetchError");
    }
    expect(err.message).not.toContain("holds what it held before");
    expect(err.message).not.toContain("nothing was written there");
    // Independent inspection observes the installed bytes.
    expect(await readFile(target, "utf8")).toBe("installed-before-ack-lost");
  });

  test("capture bytes with path writer returns no bytes on pre-replacement failure", async () => {
    const png = bytes("\x89PNG\r\n\x1a\ncapture-payload");
    const captureToPath = async (targetPath: string): Promise<void> => {
      await writeFileWhole(targetPath, png, { call: "page.screenshot" });
    };

    // 1. Success writes whole bytes.
    const okPath = join(folder, "shot.png");
    await captureToPath(okPath);
    expect(new Uint8Array(await readFile(okPath))).toEqual(png);

    // 2. Pre-replacement failure returns no bytes and keeps recovery advice.
    const dirTarget = join(folder, "shot-dir");
    await mkdir(dirTarget);
    const preErr = await failure(captureToPath(dirTarget));
    if (!(preErr instanceof PathNotWritableError)) {
      throw new Error("expected PathNotWritableError");
    }
    expect(preErr).toMatchObject({
      code: "path_not_writable",
      details: { reason: "is_a_directory", path: dirTarget },
    });
    expect(preErr.fix).toContain("page.screenshot");
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "capture bytes with path writer returns no bytes on post-install dir-open EACCES",
    async () => {
      const png = bytes("\x89PNG\r\n\x1a\ncapture-payload");
      const writeOnly = join(folder, "capture-write-only");
      await mkdir(writeOnly);
      const postPath = join(writeOnly, "shot.png");
      await writeFile(postPath, "prior-shot");
      await chmod(writeOnly, 0o300);
      try {
        const postErr = await failure(writeFileWhole(postPath, png, { call: "page.screenshot" }));
        if (!(postErr instanceof FileWriteFailedError)) {
          throw new Error("expected FileWriteFailedError");
        }
        expect(postErr).toMatchObject({
          code: "file_write_failed",
          retryable: false,
          details: {
            reason: "permission_denied",
            os_code: "EACCES",
            path: postPath,
            side: "program",
            replaced: true,
            durability: "uncertain",
          },
        });
        expect(postErr.fix).toContain("page.screenshot");
        expect(new Uint8Array(await readFile(postPath))).toEqual(png);
        await chmod(writeOnly, 0o700);
        expect(await namesIn(writeOnly)).toEqual(["shot.png"]);
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );

  test("reports Daemon recording write failures as RunWarning and stays silent on healthy Runs", async () => {
    const warcB64 = Buffer.from("WARC/1.1\r\n").toString("base64");

    const engine = playedEngine();
    const connection = await connected(engine, LOCAL_DAEMON);

    // 1. Clean Daemon recording Run with pre-replacement failure (directory at target)
    const dirTarget = join(folder, "rec-dir");
    await mkdir(dirTarget);
    const startClean = connection.start({
      recording: { mode: "record", path: dirTarget },
    });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall.id, result: runStarted("ts-clean-pre") });
    const cleanRun = await startClean;

    const finishingClean = failure(cleanRun.finish());
    const finishCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: finishCall.id,
      result: runReport("ts-clean-pre", "finished"),
    });
    const saveCall = await engine.next();
    expect(saveCall.method).toBe("recording.save_as");
    await engine.next(); // initial credits
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: saveCall.id, offset: 0, data: warcB64 },
    });
    engine.send({
      jsonrpc: "2.0",
      id: saveCall.id,
      result: { size: 10, digest: "0".repeat(64), written: false },
    });
    // Wait for recording.report_write_failure (skipping $/cancel or $/credit)
    let warnCall = await engine.next();
    while (warnCall.method === "$/cancel" || warnCall.method === "$/credit") {
      warnCall = await engine.next();
    }
    expect(warnCall.method).toBe("recording.report_write_failure");
    expect(warnCall.params).toMatchObject({
      run_id: "ts-clean-pre",
      code: "path_not_writable",
      path: dirTarget,
      details: { reason: "is_a_directory", path: dirTarget },
    });
    expect(asRecord(asRecord(warnCall.params)["details"])["replaced"]).toBeUndefined();
    engine.send({ jsonrpc: "2.0", id: warnCall.id, result: { run_id: "ts-clean-pre" } });
    const cleanErr = await finishingClean;
    expect(cleanErr).toBeInstanceOf(PathNotWritableError);

    // 2. Healthy ordinary + healthy recording Runs send ZERO recording.report_write_failure calls
    const okPath = join(folder, "healthy.warc");
    const startOk = connection.start({ recording: { mode: "record", path: okPath } });
    const startOkCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startOkCall.id, result: runStarted("ts-ok") });
    const okRun = await startOk;
    const finishingOk = okRun.finish();
    const finishOkCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: finishOkCall.id, result: runReport("ts-ok", "finished") });
    const saveOkCall = await engine.next();
    await engine.next();
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: saveOkCall.id, offset: 0, data: warcB64 },
    });
    await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: saveOkCall.id,
      result: { size: 10, digest: "0".repeat(64), written: false },
    });
    await finishingOk;
    expect(await readFile(okPath, "utf8")).toBe("WARC/1.1\r\n");

    const startOrd = connection.start();
    const startOrdCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startOrdCall.id, result: runStarted("ts-ord") });
    const ordRun = await startOrd;
    const finishingOrd = ordRun.finish();
    const finishOrdCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: finishOrdCall.id, result: runReport("ts-ord", "finished") });
    await finishingOrd;
    expect(
      engine.written.filter((m) => m.method === "recording.report_write_failure"),
    ).toHaveLength(1);

    await connection.close();
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "reports failed Daemon Run post-install EACCES without masking the Run error",
    async () => {
      const warcB64 = Buffer.from("WARC/1.1\r\n").toString("base64");
      const engine = playedEngine();
      const connection = await connected(engine, LOCAL_DAEMON);
      const writeOnly = join(folder, "ts-failed-post");
      await mkdir(writeOnly);
      const postTarget = join(writeOnly, "failed.warc");
      await writeFile(postTarget, "prior-warc");
      await chmod(writeOnly, 0o300);
      try {
        const startFail = connection.start({ recording: { mode: "record", path: postTarget } });
        const startFailCall = await engine.next();
        engine.send({ jsonrpc: "2.0", id: startFailCall.id, result: runStarted("ts-fail-post") });
        const failRun = await startFail;

        const finishingFail = failure(failRun.finish());
        const finishFailCall = await engine.next();
        engine.send({
          jsonrpc: "2.0",
          id: finishFailCall.id,
          error: {
            code: -32000,
            message: "the Run hit its limit",
            data: { code: "limit_reached", group: "limit", retryable: false },
          },
        });
        const saveFailCall = await engine.next();
        expect(saveFailCall.method).toBe("recording.save_as");
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          method: "$/chunk",
          params: { id: saveFailCall.id, offset: 0, data: warcB64 },
        });
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          id: saveFailCall.id,
          result: { size: 10, digest: "0".repeat(64), written: false },
        });
        const failWarnCall = await engine.next();
        expect(failWarnCall.method).toBe("recording.report_write_failure");
        expect(failWarnCall.params).toMatchObject({
          run_id: "ts-fail-post",
          code: "file_write_failed",
          path: postTarget,
          details: {
            reason: "permission_denied",
            os_code: "EACCES",
            path: postTarget,
            side: "program",
            replaced: true,
            durability: "uncertain",
          },
        });
        engine.send({ jsonrpc: "2.0", id: failWarnCall.id, result: { run_id: "ts-fail-post" } });

        const primaryErr = await finishingFail;
        if (!(primaryErr instanceof GoodfetchError)) {
          throw new Error("expected GoodfetchError");
        }
        expect(primaryErr.code).toBe("limit_reached");
        expect(await readFile(postTarget, "utf8")).toBe("WARC/1.1\r\n");

        // openRun(id).report() carries both the Run's own error and the typed RunWarning.
        const view = await connection.openRun("ts-fail-post");
        const repPromise = view.report();
        const repCall = await engine.next();
        const p = asRecord(failWarnCall.params);
        engine.send({
          jsonrpc: "2.0",
          id: repCall.id,
          result: runReport(
            "ts-fail-post",
            "failed",
            { code: "limit_reached", message: "the Run hit its limit" },
            [{ code: p["code"], message: p["message"], path: p["path"], details: p["details"] }],
          ),
        });
        const rep = await repPromise;
        expect(rep.error?.code).toBe("limit_reached");
        expect(rep.warnings).toHaveLength(1);
        expect(rep.warnings?.[0]).toMatchObject({
          code: "file_write_failed",
          path: postTarget,
          details: { replaced: true, durability: "uncertain", os_code: "EACCES" },
        });

        const closing = connection.close();
        const abortCall = await engine.next();
        expect(abortCall.method).toBe("run.abort");
        engine.send({
          jsonrpc: "2.0",
          id: abortCall.id,
          result: runReport("ts-fail-post", "failed", {
            code: "limit_reached",
            message: "the Run hit its limit",
          }),
        });
        await closing;
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
        engine.end();
        await connection.close().catch(() => undefined);
      }
    },
  );

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "publishes Plan JSON bytes through the common writer without disturbing an intervening writer",
    async () => {
      const writeOnly = join(folder, "plan-write-only");
      await mkdir(writeOnly);
      const planPath = join(writeOnly, "site.plan.json");
      const planA = JSON.stringify({ version: 2, steps: ["open"] });
      const planB = JSON.stringify({ version: 3, steps: ["submit"] });
      await writeFile(planPath, JSON.stringify({ version: 1 }));
      await chmod(writeOnly, 0o300);
      try {
        const err = await failure(writeFileWhole(planPath, bytes(planA), { call: "plan.save" }));
        expect(err).toBeInstanceOf(FileWriteFailedError);
        expect(err).toMatchObject({
          details: { replaced: true, durability: "uncertain", os_code: "EACCES" },
        });
        expect(await readFile(planPath, "utf8")).toBe(planA);
        await writeFile(planPath, planB);
        expect(await readFile(planPath, "utf8")).toBe(planB);
        await chmod(writeOnly, 0o700);
        expect(await namesIn(writeOnly)).toEqual(["site.plan.json"]);
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );
});
