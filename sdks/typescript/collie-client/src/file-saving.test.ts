// The program's side of file saving (ADR 0116) against the real
// filesystem: a file lands whole or not at all, and a failure is
// `path_not_writable` or `file_write_failed` with side `program`, its OS
// error chained as the cause. The save helper over a Connection whose
// engine the test plays: the engine writes the path, or streams the bytes
// for the SDK to write.
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ClientConnection } from "./client-connection.ts";
import {
  ChunkQueue,
  decodeBase64Chunk,
  FileSaving,
  saveFile,
  writeFileWhole,
} from "./file-saving.ts";
import {
  collieErrorClasses,
  FileWriteFailedError,
  PathNotWritableError,
} from "./generated/errors.ts";
import { collieOperationNames } from "./generated/operations.ts";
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
async function connected(engine: PlayedEngine): Promise<ClientConnection> {
  const opening = ClientConnection.open({
    transport: engine.transport,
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
});
