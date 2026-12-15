// Collie's Connection type (ADRs 0078, 0090 and 0095): `Collie.connect()`
// finds Collie's executable, starts it as an Attached engine with exactly the
// program's environment map, and finishes `hello`, naming Collie, before it
// returns. Everything else is the client package's common `BaseConnection`.
import {
  BaseConnection,
  type ConnectOptions,
  type ConnectOverOptions,
} from "@goodfetch/collie-client";
import {
  openEngine,
  openOver,
  type ClientConnection,
  type Transport,
} from "@goodfetch/collie-client/runtime";
import { collie } from "./product.ts";

let open: (connection: ClientConnection) => Collie;

/**
 * A Connection to an engine, Collie's or Foxhound's (ADR 0095): the entry
 * point (ADR 0078). Each one is independent, and many may be open in one
 * process. It belongs to the realm that opened it: a `worker_threads`
 * worker connects on its own (ADR 0081).
 */
export class Collie extends BaseConnection {
  static {
    open = (connection) => new Collie(connection);
  }

  private constructor(connection: ClientConnection) {
    super(connection);
  }

  /**
   * Starts Collie's engine as an Attached engine and completes `hello`
   * before returning, so a `GOODFETCH_` variable off the closed list
   * (`setting_unknown`) or one set but empty (`setting_invalid`), a project
   * file that cannot be read (`setting_invalid`, or
   * `format_version_unsupported` for its version), a missing
   * executable (`engine_not_found`) or a refused Product or version fails
   * here, with a `fix`. An aborted
   * `signal` fails it with the signal's reason, leaving no engine behind.
   */
  static async connect(options: ConnectOptions = {}): Promise<Collie> {
    return open(await openEngine(collie, options));
  }
}

/**
 * Opens a Collie Connection over `transport`, such as the Scripted engine's
 * in-memory player in a program's tests (ADR 0069): the same Connection as
 * `connect()`'s, with no process behind it. Programs reach it through
 * `@goodfetch/collie/testing`.
 */
export async function connectOver(
  transport: Transport,
  options: ConnectOverOptions = {},
): Promise<Collie> {
  return open(await openOver(collie, transport, options));
}

/**
 * Opens a Collie Connection for `TestEngine` (ADR 0105): every Run that names
 * no recording replays an empty one.
 *
 * @internal
 */
export async function connectTestEngine(options: ConnectOptions): Promise<Collie> {
  const connection = await openEngine(collie, options);
  connection.enableEmptyReplayByDefault();
  return open(connection);
}
