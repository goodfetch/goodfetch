// Whole-folder saving from streamed `GFSE` bundles (ADR 0116; spec #4758,
// #4867): stages every file inside a hidden sibling `.<name>.<random>.partial/`
// folder, switches into place as a unit, preserves external symlink/hardlink
// targets of prior output, refuses bad paths/bundles before switch, reports
// post-switch `0o300` parent `EACCES` as nonretryable `FileWriteFailedError`
// with `replaced: true` and `durability: "uncertain"`, and treats `/dev/null`
// unsupported dir-sync `EINVAL` as a documented control.
import {
  chmod,
  link,
  lstat,
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ClientConnection } from "./client-connection.ts";
import { FolderSaving, saveFolder, syncFolder } from "./file-saving.ts";
import {
  collieErrorClasses,
  FileWriteFailedError,
  PathNotWritableError,
} from "./generated/errors.ts";
import { collieOperationNames } from "./generated/operations.ts";
import { playedEngine } from "../tests/helpers/played-engine.ts";

let folder: string;
const runsAsRoot = process.getuid?.() === 0;
const saveAs = { call: "saveAs" } as const;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "folder-saving-"));
});

afterEach(async () => {
  await chmod(folder, 0o700).catch(() => undefined);
  await rm(folder, { recursive: true, force: true });
});

/** Encodes `(relativePath, bodyBytes)` entries into a framed `GFSE` v1 bundle. */
function encodeBundle(entries: readonly (readonly [string, Uint8Array])[]): Uint8Array {
  const encoder = new TextEncoder();
  const parts: Uint8Array[] = [new Uint8Array([0x47, 0x46, 0x53, 0x45, 0x00, 0x01])];
  for (const [relPath, body] of entries) {
    const pathBytes = encoder.encode(relPath);
    const pathLen = new Uint8Array(4);
    new DataView(pathLen.buffer).setUint32(0, pathBytes.byteLength, false);
    const bodyLen = new Uint8Array(8);
    new DataView(bodyLen.buffer).setBigUint64(0, BigInt(body.byteLength), false);
    parts.push(pathLen, pathBytes, bodyLen, body);
  }
  parts.push(new Uint8Array(4)); // 0-length terminator
  const total = parts.reduce((acc, part) => acc + part.byteLength, 0);
  const out = new Uint8Array(total);
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.byteLength;
  }
  return out;
}

const utf8 = (text: string): Uint8Array => new TextEncoder().encode(text);

async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected folder save to fail");
}

async function namesIn(dir: string): Promise<string[]> {
  return (await readdir(dir)).toSorted();
}

describe("FolderSaving", () => {
  test("stages GFSE bundle at 1-byte chunk boundaries and switches cleanly into absent destination", async () => {
    const target = join(folder, "nested", "site");
    const bundle = encodeBundle([
      ["index.html", utf8("<h1>Hello</h1>")],
      ["assets/app.css", utf8("body{color:black}")],
      ["assets/empty.bin", new Uint8Array()],
    ]);

    const saving = await FolderSaving.create(target, saveAs);
    for (let i = 0; i < bundle.byteLength; i += 1) {
      await saving.write(bundle.subarray(i, i + 1));
    }
    await saving.finish();

    expect(await namesIn(join(folder, "nested"))).toEqual(["site"]);
    expect(await readFile(join(target, "index.html"), "utf8")).toBe("<h1>Hello</h1>");
    expect(await readFile(join(target, "assets", "app.css"), "utf8")).toBe("body{color:black}");
    expect((await readFile(join(target, "assets", "empty.bin"))).byteLength).toBe(0);
  });

  test.skipIf(process.platform === "win32")(
    "switches over cross-linked prior output without modifying external symlink or hardlink targets",
    async () => {
      const outside = join(folder, "outside");
      await mkdir(outside);
      const precious = join(outside, "precious.txt");
      const shared = join(outside, "shared.txt");
      await writeFile(precious, "keep-me");
      await writeFile(shared, "original-hardlink");

      const target = join(folder, "export");
      await mkdir(target);
      await symlink(outside, join(target, "linked-dir"));
      await link(shared, join(target, "shared.txt"));
      await writeFile(join(target, "index.html"), "old-index");

      const bundle = encodeBundle([
        ["index.html", utf8("new-index")],
        ["shared.txt", utf8("new-shared")],
      ]);
      const saving = await FolderSaving.create(target, saveAs);
      await saving.write(bundle);
      await saving.finish();

      expect(await namesIn(folder)).toEqual(["export", "outside"]);
      expect(await readFile(join(target, "index.html"), "utf8")).toBe("new-index");
      expect(await readFile(join(target, "shared.txt"), "utf8")).toBe("new-shared");
      expect(await namesIn(target)).toEqual(["index.html", "shared.txt"]);
      // External symlink directory and external hardlink target stay 100% untouched.
      expect(await readFile(precious, "utf8")).toBe("keep-me");
      expect(await readFile(shared, "utf8")).toBe("original-hardlink");
    },
  );

  test.skipIf(process.platform === "win32")(
    "refuses a symlink at destination before switch without touching its target",
    async () => {
      const realDir = join(folder, "real-dir");
      await mkdir(realDir);
      await writeFile(join(realDir, "index.html"), "real-content");
      const linkDest = join(folder, "link-dest");
      await symlink(realDir, linkDest);

      const linkError = await failure(FolderSaving.create(linkDest, saveAs));
      expect(linkError).toBeInstanceOf(PathNotWritableError);
      expect(linkError).toMatchObject({
        code: "path_not_writable",
        details: { reason: "not_a_directory", path: linkDest },
      });
      expect((await lstat(linkDest)).isSymbolicLink()).toBe(true);
      expect(await readFile(join(realDir, "index.html"), "utf8")).toBe("real-content");
    },
  );

  test("refuses file target, traversal paths, and truncated/invalid bundles before switch", async () => {
    // 1. Regular file at destination.
    const fileTarget = join(folder, "plain-file");
    await writeFile(fileTarget, "existing-file");
    const fileError = await failure(FolderSaving.create(fileTarget, saveAs));
    expect(fileError).toBeInstanceOf(PathNotWritableError);
    expect(fileError).toMatchObject({
      code: "path_not_writable",
      details: { reason: "not_a_directory", path: fileTarget },
    });
    expect(await readFile(fileTarget, "utf8")).toBe("existing-file");

    // 2. Traversal destination path (unnormalized so `..` reaches validation).
    const traversalError = await failure(FolderSaving.create(`${folder}/../escape-dir`, saveAs));
    expect(traversalError).toBeInstanceOf(PathNotWritableError);
    expect(traversalError).toMatchObject({ details: { reason: "invalid_filename" } });

    // 4. Unsafe relative entry path, truncated bundle, bad magic, and abort leave prior output completely intact.
    const existing = join(folder, "existing");
    await mkdir(existing);
    await writeFile(join(existing, "index.html"), "prior-v1");

    const badEntry = await FolderSaving.create(existing, saveAs);
    const badEntryErr = await failure(
      badEntry.write(encodeBundle([["../escape.html", utf8("bad")]])),
    );
    expect(badEntryErr).toBeInstanceOf(PathNotWritableError);
    expect(badEntryErr).toMatchObject({ details: { reason: "invalid_filename" } });
    expect(await readFile(join(existing, "index.html"), "utf8")).toBe("prior-v1");

    // Backslash in GFSE relative entry path is rejected on all platforms.
    const backslashEntry = await FolderSaving.create(existing, saveAs);
    const backslashErr = await failure(
      backslashEntry.write(encodeBundle([["assets\\escape.html", utf8("bad")]])),
    );
    expect(backslashErr).toBeInstanceOf(PathNotWritableError);
    expect(backslashErr).toMatchObject({ details: { reason: "invalid_filename" } });
    expect(await readFile(join(existing, "index.html"), "utf8")).toBe("prior-v1");

    const badMagic = await FolderSaving.create(existing, saveAs);
    const magicErr = await failure(badMagic.write(utf8("NOTGFSE!")));
    expect(magicErr).toBeInstanceOf(FileWriteFailedError);
    expect(await readFile(join(existing, "index.html"), "utf8")).toBe("prior-v1");

    const full = encodeBundle([["index.html", utf8("v2")]]);
    const trunc = await FolderSaving.create(existing, saveAs);
    await trunc.write(full.subarray(0, full.byteLength - 2));
    const truncErr = await failure(trunc.finish());
    expect(truncErr).toBeInstanceOf(FileWriteFailedError);
    expect(await readFile(join(existing, "index.html"), "utf8")).toBe("prior-v1");

    // 5. Aborted signal right before switch removes staging folder and preserves prior output.
    const controller = new AbortController();
    controller.abort(new Error("cancelled-before-switch"));
    const cancelled = await FolderSaving.create(existing, saveAs);
    await cancelled.write(full);
    const cancelErr = await failure(cancelled.finish(controller.signal));
    expect(cancelErr).toEqual(new Error("cancelled-before-switch"));
    expect(await readFile(join(existing, "index.html"), "utf8")).toBe("prior-v1");
    expect((await namesIn(folder)).filter((name) => name.endsWith(".partial"))).toEqual([]);
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "reports nonretryable file_write_failed with replaced=true and durability=uncertain on 0o300 parent EACCES",
    async () => {
      const writeOnly = join(folder, "write-only");
      await mkdir(writeOnly);
      const target = join(writeOnly, "export");
      await mkdir(target);
      await writeFile(join(target, "index.html"), "v1-old");
      await chmod(writeOnly, 0o300);

      try {
        const bundle = encodeBundle([["index.html", utf8("v2-new")]]);
        const saving = await FolderSaving.create(target, saveAs);
        await saving.write(bundle);
        const caught = await failure(saving.finish());

        expect(caught).toBeInstanceOf(FileWriteFailedError);
        expect(caught).not.toBeInstanceOf(PathNotWritableError);
        expect(caught).toMatchObject({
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
        });
        // Publication already happened: no rollback, new content stays on disk.
        expect(await readFile(join(target, "index.html"), "utf8")).toBe("v2-new");
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
      expect(await namesIn(writeOnly)).toEqual(["export"]);
    },
  );

  test("saveFolder refuses invalid destination path with folder-worded PathNotWritableError", async () => {
    const engine = playedEngine();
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
    const connection = await opening;
    try {
      const err = await failure(
        saveFolder(
          connection,
          "static_export.save_as",
          { export_id: "exp-1" },
          `${folder}/../escape`,
          saveAs,
        ),
      );
      expect(err).toBeInstanceOf(PathNotWritableError);
      expect(err).toMatchObject({
        code: "path_not_writable",
        fix: "Give `saveAs` a folder name this filesystem accepts.",
        details: { reason: "invalid_filename" },
      });
    } finally {
      await connection.close();
    }
  });

  test.skipIf(process.platform === "win32")(
    "accepts /dev/null unsupported-sync EINVAL as documented control",
    async () => {
      await expect(syncFolder("/dev/null")).resolves.toBeUndefined();
    },
  );
});
