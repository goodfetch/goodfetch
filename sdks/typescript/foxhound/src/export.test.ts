// Foxhound `Export.saveAs` over a Daemon connection (spec #4881, #4919):
// omits `path` on both local and remote Daemons, streams credited chunks,
// and reports post-installation folder-sync `EACCES` as nonretryable
// `FileWriteFailedError` with `replaced: true` and `durability: "uncertain"`.
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FileWriteFailedError, PathNotWritableError } from "@goodfetch/collie-client";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ClientConnection, type Reached } from "../../collie-client/src/client-connection.ts";
import { collieErrorClasses } from "../../collie-client/src/generated/errors.ts";
import { collieOperationNames } from "../../collie-client/src/generated/operations.ts";
import {
  playedEngine,
  type PlayedEngine,
} from "../../collie-client/tests/helpers/played-engine.ts";
import { makeExport } from "./export.ts";

let folder: string;
const runsAsRoot = process.getuid?.() === 0;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "foxhound-export-daemon-"));
});

afterEach(async () => {
  await chmod(folder, 0o700).catch(() => undefined);
  await rm(folder, { recursive: true, force: true });
});

async function openDaemon(engine: PlayedEngine, reached: Reached): Promise<ClientConnection> {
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

describe("Export.saveAs over a Daemon", () => {
  const localDaemon: Reached = {
    kind: "daemon",
    home: "/tmp/goodfetch-home",
    url: "/tmp/goodfetch.sock",
  };

  test("omits path on local Daemon and writes credited chunks whole", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine, localDaemon);
    const exported = makeExport(connection, {
      exportId: "exp-1",
      format: "jsonl",
      compression: "none",
      records: 1,
      lastNumber: 1,
      size: 9,
      sha256: "0".repeat(64),
      runEpoch: 1,
    });
    const target = join(folder, "nested", "items.jsonl");

    const saving = exported.saveAs(target);
    const call = await engine.next();
    const credit = await engine.next();
    expect(call).toMatchObject({ method: "export.save_as", params: { export_id: "exp-1" } });
    expect(call.params).not.toHaveProperty("path");
    expect(credit).toMatchObject({ method: "$/credit", params: { id: call.id, credits: 16 } });
    engine.send({
      jsonrpc: "2.0",
      method: "$/chunk",
      params: { id: call.id, offset: 0, data: Buffer.from('{"id":1}\n').toString("base64") },
    });
    await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: call.id,
      result: { size: 9, sha256: "0".repeat(64), run_epoch: 1, written: false },
    });

    const saved = await saving;
    expect(saved.written).toBe(false);
    expect(await readFile(target, "utf8")).toBe('{"id":1}\n');
    expect((await readdir(join(folder, "nested"))).toSorted()).toEqual(["items.jsonl"]);
    await connection.close();
  });

  test.skipIf(runsAsRoot || process.platform === "win32")(
    "reports replaced=true and durability=uncertain on post-install dir-open EACCES",
    async () => {
      const writeOnly = join(folder, "write-only");
      await mkdir(writeOnly);
      const target = join(writeOnly, "items.jsonl");
      await writeFile(target, '{"old":true}\n');
      await chmod(writeOnly, 0o300);

      try {
        const engine = playedEngine();
        const connection = await openDaemon(engine, localDaemon);
        const exported = makeExport(connection, {
          exportId: "exp-2",
          format: "jsonl",
          compression: "none",
          records: 1,
          lastNumber: 1,
          size: 9,
          sha256: "1".repeat(64),
          runEpoch: 1,
        });

        const saving = exported.saveAs(target);
        const call = await engine.next();
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          method: "$/chunk",
          params: { id: call.id, offset: 0, data: Buffer.from('{"id":2}\n').toString("base64") },
        });
        await engine.next();
        engine.send({
          jsonrpc: "2.0",
          id: call.id,
          result: { size: 9, sha256: "1".repeat(64), run_epoch: 1, written: false },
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
        expect(await readFile(target, "utf8")).toBe('{"id":2}\n');
        await connection.close();
      } finally {
        await chmod(writeOnly, 0o700).catch(() => undefined);
      }
    },
  );
});
