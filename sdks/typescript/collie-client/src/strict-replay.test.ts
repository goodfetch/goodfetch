import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { describe, expect, onTestFinished, test } from "vitest";
import { answerCollieHello, playedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection, type Reached } from "./client-connection.ts";
import { collieErrorClasses, ReplayNotAllowedError } from "./generated/errors.ts";
import { collieOperationNames } from "./generated/operations.ts";

async function openStrictReplayConnection(reached: Reached): Promise<ClientConnection> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
    reached,
  });
  await answerCollieHello(engine);
  const connection = await opening;
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return connection;
}

describe("strict_replay recording preparation (#4868)", () => {
  test("local connection passes resolved path directly without IPC transfer", async () => {
    const dir = await mkdtemp(join(tmpdir(), "goodfetch-strict-replay-"));
    onTestFinished(() => rm(dir, { recursive: true, force: true }));
    const file = join(dir, "site.warc");
    await writeFile(file, "WARC/1.1\r\n");

    const connection = await openStrictReplayConnection({
      kind: "attached",
      home: dir,
      url: null,
    });

    const prepared = await connection.prepareRecording({
      mode: "strict_replay",
      path: "relative.warc",
    });
    expect(prepared.recordingBytes).toBeUndefined();
    expect(prepared.recording?.mode).toBe("strict_replay");
    expect(isAbsolute(prepared.recording?.path ?? "")).toBe(true);
    expect(prepared.recording?.path).toBe(resolve("relative.warc"));

    // Ordinary replay still reads bytes locally for IPC transport.
    const ordinary = await connection.prepareRecording({
      mode: "replay",
      path: file,
    });
    expect(ordinary.recordingBytes).toBe(Buffer.from("WARC/1.1\r\n").toString("base64"));
  });

  test("remote connection refuses strict_replay unless allowRemoteTransfer is true", async () => {
    const dir = await mkdtemp(join(tmpdir(), "goodfetch-strict-replay-remote-"));
    onTestFinished(() => rm(dir, { recursive: true, force: true }));
    const file = join(dir, "site.warc");
    await writeFile(file, "WARC/1.1\r\n");

    const connection = await openStrictReplayConnection({
      kind: "remote",
      home: null,
      url: "ws://127.0.0.1:7900",
    });

    await expect(
      connection.prepareRecording({ mode: "strict_replay", path: file }),
    ).rejects.toSatisfy((error: unknown) => {
      expect(error).toBeInstanceOf(ReplayNotAllowedError);
      if (!(error instanceof ReplayNotAllowedError)) {
        return false;
      }
      expect(error.code).toBe("replay_not_allowed");
      expect(error.details?.["reason"]).toBe("remote_transfer_not_allowed");
      expect(error.details?.["service"]).toBe("remote_engine");
      return true;
    });

    const explicit = await connection.prepareRecording({
      mode: "strict_replay",
      path: file,
      allowRemoteTransfer: true,
    });
    expect(explicit.recording?.mode).toBe("strict_replay");
    expect(explicit.recording?.allowRemoteTransfer).toBe(true);
    expect(explicit.recordingBytes).toBe(Buffer.from("WARC/1.1\r\n").toString("base64"));
  });
});
