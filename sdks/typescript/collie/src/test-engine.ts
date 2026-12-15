// Collie's test engine (ADRs 0069, 0090 and 0105): a real Collie engine for
// a test, an Attached engine of Collie's executable in a temporary Goodfetch
// home, which closing it removes. Rust's `goodfetch_collie::testing` and
// Python's `goodfetch_collie.testing` are its twins.
import type {
  ReconciliationAnswer,
  TestEngine as ProductTestEngine,
  TestEngineOptions,
} from "@goodfetch/collie-client/testing";
import {
  COLLIE_ENGINE_PATH_VARIABLE,
  startProductTestEngine,
} from "@goodfetch/collie-client/runtime";
import { Collie, connectTestEngine } from "./collie.ts";

/**
 * A real Collie engine for a test: an Attached engine in a temporary
 * Goodfetch home, removed when it closes. Started by `start()`; `await
 * using` closes it.
 */
export class TestEngine implements ProductTestEngine<Collie> {
  readonly #engine: ProductTestEngine<Collie>;

  private constructor(engine: ProductTestEngine<Collie>) {
    this.#engine = engine;
  }

  /**
   * Starts a test engine with `options`. It rejects with what
   * `Collie.connect()` rejects with, such as `setting_invalid` for a
   * project file that is not there, leaving no temporary home behind.
   */
  static async start(options: TestEngineOptions = {}): Promise<TestEngine> {
    const engine = await startProductTestEngine({
      options,
      enginePathVariable: COLLIE_ENGINE_PATH_VARIABLE,
      connect: connectTestEngine,
    });
    return new TestEngine(engine);
  }

  /** The connection to the engine, on which the code under test runs unchanged. */
  get connection(): Collie {
    return this.#engine.connection;
  }

  /**
   * Stands for a person's answer (`"happened"` or `"did_not_happen"`) about an
   * uncertain Effect keyed by `key` in `runId` (ADRs 0029 and 0106). Exists in
   * the testing kit only.
   */
  async reconcile(runId: string, key: string, answer: ReconciliationAnswer): Promise<void> {
    await this.#engine.reconcile(runId, key, answer);
  }

  /**
   * Closes the connection, then removes the temporary Goodfetch home, even
   * when closing the connection rejects.
   */
  async close(): Promise<void> {
    await this.#engine.close();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}
