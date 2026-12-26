// A Scripted Daemon plays one corpus script to one Client (ADR 0069).
// It exits 0 only when the Client sent exactly what the script expected.
// In WebSocket mode, an Exposed Daemon requires its own Origin and answers
// the generated `goodfetch.v<major>` subprotocol when offered.
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { WEBSOCKET_SUBPROTOCOL } from "@goodfetch/collie-client/generated";
import { TestSupportError } from "./errors.ts";
import type { Exit, ProcessRecord } from "./process-record.ts";
import { corpusScript } from "./product-env.ts";
import { toolPath, type TestEnvDescription } from "./test-env.ts";

/** How a Client reaches the Scripted Daemon. */
export type ScriptedDaemonMode = "socket" | "tcp" | "websocket";

/** A Scripted engine waiting for its Client. */
export interface ScriptedDaemon {
  /** Where it listens: a Unix socket's path, or `host:port` on loopback TCP. */
  readonly address: string;
  /** Settles once its play ended and it exited. */
  readonly exit: Promise<Exit>;
  /** Kills it, for a test whose Client never reaches it, and settles once it exited. */
  kill(): Promise<Exit>;
}

/**
 * Starts `goodfetch-scripted-engine` playing the corpus's script `script` in
 * `mode`, recorded in `processes`, and resolves once a Client can reach it:
 * in `socket` mode its runtime file is in `home`'s per-major folder, and in
 * `websocket` mode it answers `subprotocol`, another major's playing a
 * Daemon of another protocol major. When `recorded` is true, it writes its
 * record to `scripted-engine/record.jsonl` under `home` so
 * `scriptedEngineClientMethods(home)` can observe messages as they are read
 * (no Attached engine may then start under `home`).
 * `tool_missing` when the manifest lists no Scripted engine, and
 * `scripted_daemon_failed`, once it is killed, when it exits or prints
 * anything else before saying where it listens.
 */
export function startScriptedDaemon(
  description: TestEnvDescription,
  processes: ProcessRecord,
  script: string,
  mode: ScriptedDaemonMode,
  home: string = description.home,
  subprotocol: string = WEBSOCKET_SUBPROTOCOL,
  recorded = false,
): Promise<ScriptedDaemon> {
  return listen(description, processes, script, { mode, home, subprotocol, recorded });
}

/** Run one Integration scenario behind the Scripted engine's bearer token (ADR 0070). */
export async function withScriptedHttpEngine(
  description: TestEnvDescription,
  processes: ProcessRecord,
  script: string,
  token: string,
  use: (endpoint: { readonly baseUrl: string; readonly token: string }) => Promise<void>,
): Promise<void> {
  const daemon = await listen(description, processes, script, { mode: "http", token });
  try {
    await use({ baseUrl: `http://${daemon.address}`, token });
  } finally {
    await daemon.kill();
  }
}

type Listener =
  | {
      readonly mode: ScriptedDaemonMode;
      readonly home: string;
      readonly subprotocol: string;
      readonly recorded: boolean;
    }
  | { readonly mode: "http"; readonly token: string };

async function listen(
  description: TestEnvDescription,
  processes: ProcessRecord,
  script: string,
  listener: Listener,
): Promise<ScriptedDaemon> {
  const { mode } = listener;
  const engine = toolPath(description.tools, "scripted_engine");
  const recordArgs: string[] = [];
  if (listener.mode !== "http" && listener.recorded) {
    const dir = join(listener.home, "scripted-engine");
    mkdirSync(dir, { recursive: true });
    recordArgs.push("--record", join(dir, "record.jsonl"));
  }
  const started = processes.spawn(
    engine,
    [
      "--script",
      fileURLToPath(corpusScript(script)),
      "--mode",
      mode,
      ...(mode === "websocket" ? ["--subprotocol", listener.subprotocol] : []),
      ...(mode === "http" ? ["--token", listener.token] : []),
      ...recordArgs,
    ],
    {
      env:
        mode === "http" ? description.env : { ...description.env, GOODFETCH_HOME: listener.home },
    },
  );
  const { stdout, stderr } = started.child;
  stdout.setEncoding("utf8");
  stderr.setEncoding("utf8");
  let failure = "";
  stderr.on("data", (text: string) => {
    failure += text;
  });
  const address = await new Promise<string | undefined>((resolve) => {
    let line = "";
    const read = (text: string): void => {
      line += text;
      const end = line.indexOf("\n");
      if (end !== -1) {
        stdout.off("data", read);
        stdout.resume();
        resolve(addressOf(line.slice(0, end), listener));
      }
    };
    stdout.on("data", read);
    void started.exit.then(() => resolve(undefined));
  });
  if (address === undefined) {
    started.child.kill("SIGKILL");
    const exit = await started.exit;
    throw new TestSupportError(
      "scripted_daemon_failed",
      `the Scripted engine playing ${script} in ${mode} mode ended (${exit.signal ?? `code ${exit.code}`}) without saying where it listens: ${exit.error?.message ?? failure.trim()}`,
    );
  }
  return {
    address,
    exit: started.exit,
    kill: () => {
      started.child.kill("SIGKILL");
      return started.exit;
    },
  };
}

function addressOf(line: string, listener: Listener): string | undefined {
  let announced: unknown;
  try {
    announced = JSON.parse(line);
  } catch {
    return undefined;
  }
  return typeof announced === "object" &&
    announced !== null &&
    "address" in announced &&
    typeof announced.address === "string" &&
    (listener.mode !== "http" || ("token" in announced && announced.token === listener.token))
    ? announced.address
    : undefined;
}
