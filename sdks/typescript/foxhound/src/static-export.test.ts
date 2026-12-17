// Foxhound `StaticExport.saveAs` over Attached and Daemon connections
// (ADR 0116; spec #4758, #4867): Attached sends absolute `path` for direct
// engine switch; Daemon omits `path`, streams credited `GFSE` bundle chunks
// for `FolderSaving` to unpack and switch whole, leaves prior output intact
// on pre-switch cancellation/failure, and reports post-switch `0o300` parent
// `EACCES` as nonretryable `FileWriteFailedError` with `replaced: true` and
// `durability: "uncertain"`.
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { FileWriteFailedError, PathNotWritableError } from "@goodfetch/collie-client";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ClientConnection, type Reached } from "../../collie-client/src/client-connection.ts";
import { collieErrorClasses } from "../../collie-client/src/generated/errors.ts";
import { collieOperationNames } from "../../collie-client/src/generated/operations.ts";
import {
  playedEngine,
  type PlayedEngine,
} from "../../collie-client/tests/helpers/played-engine.ts";
import { makeStaticExport } from "./export.ts";

let folder: string;
const runsAsRoot = process.getuid?.() === 0;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "foxhound-static-export-"));
});

afterEach(async () => {
  await chmod(folder, 0o700).catch(() => undefined);
  await rm(folder, { recursive: true, force: true });
});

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
  parts.push(new Uint8Array(4));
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

async function openFoxhound(engine: PlayedEngine, reached: Reached): Promise<ClientConnection> {
  const opening = ClientConnection.open({
    transport: engine.transport,
    reached,
    needs: "foxhound",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  const hello = await engine.next();
  engine.send({
    jsonrpc: "2.0",
    id: hello.id,
    result: {
      protocol_version: "0.1",
      product: "foxhound",
      product_version: "0.1.0",
      engine_instance: "0123456789abcdef",
    },
  });
  return opening;
}

describe("StaticExport.saveAs", () => {
  const localDaemon: Reached = {
    kind: "daemon",
    home: "/tmp/goodfetch-home",
    url: "/tmp/goodfetch.sock",
  };
  const attached: Reached = {
    kind: "attached",
    home: "/tmp/goodfetch-home",
    url: null,
  };

  test("sends absolute path over Attached engine when engine switches directly", async () => {
    const engine = playedEngine();
    const connection = await openFoxhound(engine, attached);
    const exported = makeStaticExport(connection, {
      exportId: "run-1:1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      runEpoch: 1,
      snapshotSequence: 3,
      capturedFiles: 1,
      entryPoint: "index.html",
      manifestSha256: "a".repeat(64),
      totalBytes: 64,
      files: [],
      missing: [],
      written: false,
    });
    const target = join(folder, "attached-out");

    const saving = exported.saveAs(target);
    const call = await engine.next();
    await engine.next(); // initial $/credit
    expect(call).toMatchObject({
      method: "static_export.save_as",
      params: {
        export_id: exported.id,
        path: resolve(target),
      },
    });
    engine.send({
      jsonrpc: "2.0",
      id: call.id,
      result: {
        size: 64,
        manifest_sha256: "a".repeat(64),
        files: 2,
        written: true,
        run_epoch: 1,
      },
    });

    const saved = await saving;
    expect(saved).toMatchObject({
      size: 64,
      manifestSha256: "a".repeat(64),
      files: 2,
      written: true,
      runEpoch: 1,
    });
    await connection.close();
  });

  test("omits path over Daemon, unpacks streamed GFSE chunks, and switches atomically", async () => {
    const engine = playedEngine();
    const connection = await openFoxhound(engine, localDaemon);
    const exported = makeStaticExport(connection, {
      exportId: "run-2:1:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      runEpoch: 1,
      snapshotSequence: 4,
      capturedFiles: 1,
      entryPoint: "index.html",
      manifestSha256: "b".repeat(64),
      totalBytes: 42,
      files: [],
      missing: [],
      written: false,
    });
    const target = join(folder, "nested", "site");
    const bundle = encodeBundle([
      ["index.html", utf8("<h1>Offline</h1>")],
      ["missing.json", utf8("[]")],
      ["manifest.json", utf8('{"version":1}')],
    ]);
    const mid = Math.floor(bundle.byteLength / 2);

    const saving = exported.saveAs(target);
    const call = await engine.next();
    const credit = await engine.next();
    expect(call).toMatchObject({
      method: "static_export.save_as",
      params: { export_id: exported.id },
    });
    expect(call.params).not.toHaveProperty("path");
    expect(credit).toMatchObject({ method: "$/credit", params: { id: call.id, credits: 16 } });

    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: {
        id: call.id,
        offset: 0,
        data: Buffer.from(bundle.subarray(0, mid)).toString("base64"),
      },
    });
    await engine.next(); // credit +1
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: {
        id: call.id,
        offset: mid,
        data: Buffer.from(bundle.subarray(mid)).toString("base64"),
      },
    });
    await engine.next(); // credit +1
    engine.send({
      jsonrpc: "2.0",
      id: call.id,
      result: {
        size: 42,
        manifest_sha256: "b".repeat(64),
        files: 3,
        written: false,
        run_epoch: 1,
      },
    });

    const saved = await saving;
    expect(saved.written).toBe(false);
    expect(saved.files).toBe(3);
    expect(saved.manifestSha256).toBe("b".repeat(64));
    expect(await readFile(join(target, "index.html"), "utf8")).toBe("<h1>Offline</h1>");
    expect(await readFile(join(target, "missing.json"), "utf8")).toBe("[]");
    expect((await readdir(join(folder, "nested"))).toSorted()).toEqual(["site"]);
    await connection.close();
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "reports replaced=true and durability=uncertain on post-switch 0o300 parent EACCES over Daemon",
    async () => {
      const writeOnly = join(folder, "write-only");
      await mkdir(writeOnly);
      const target = join(writeOnly, "site");
      await mkdir(target);
      await writeFile(join(target, "index.html"), "<h1>Old</h1>");
      await chmod(writeOnly, 0o300);

      try {
        const engine = playedEngine();
        const connection = await openFoxhound(engine, localDaemon);
        const exported = makeStaticExport(connection, {
          exportId: "run-3:1:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
          runEpoch: 1,
          snapshotSequence: 5,
          capturedFiles: 1,
          entryPoint: "index.html",
          manifestSha256: "c".repeat(64),
          totalBytes: 12,
          files: [],
          missing: [],
          written: false,
        });
        const bundle = encodeBundle([["index.html", utf8("<h1>New</h1>")]]);

        const saving = exported.saveAs(target);
        const call = await engine.next();
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          method: "$/chunk",
          params: { id: call.id, offset: 0, data: Buffer.from(bundle).toString("base64") },
        });
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          id: call.id,
          result: {
            size: 12,
            manifest_sha256: "c".repeat(64),
            files: 1,
            written: false,
            run_epoch: 1,
          },
        });

        let caught: unknown;
        try {
          await saving;
        } catch (error) {
          caught = error;
        }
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
        expect(await readFile(join(target, "index.html"), "utf8")).toBe("<h1>New</h1>");
        await connection.close();
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );
});
