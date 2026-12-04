// ADR 0030's run-time warning from what no generated member sends (ADR
// 0099): the hand-written `start` warns of `run.start`'s markers, and `on`
// of the event it listens to, once per process. The test loads a fresh copy
// of the SDK, so no earlier run warned first, a repeat of the stress run's
// included.
import { playScript, test } from "@goodfetch/test-support";
import { expect, vi } from "vitest";

/** The warning an Experimental entry `name` gives, as the warning listener records it. */
function experimental(name: string): string {
  return `ExperimentalWarning: \`${name}\` is Experimental: outside semver until it is promoted (ADR 0030).`;
}

test(
  "a hand-written member and a listener warn of their entry's markers, once per process",
  { tags: ["story:11-184"] },
  async () => {
    const warnings: string[] = [];
    const listen = (warning: Error): void => {
      if ("code" in warning && String(warning.code).startsWith("GOODFETCH_")) {
        warnings.push(`${warning.name}: ${warning.message}`);
      }
    };
    vi.resetModules();
    const { connectOver } = await import("./testing.ts");
    process.on("warning", listen);
    try {
      const played = playScript("page/listened.json");
      const collie = await connectOver(played.transport);
      const run = await collie.start();
      const page = await run.newPage();
      const texts: string[] = [];
      const { promise: heardBoth, resolve: onHeardBoth } = Promise.withResolvers<void>();
      const consoleSubscription = page.on("console", (message) => {
        texts.push(message.text);
        if (texts.length === 2) onHeardBoth();
      });
      const errorsSubscription = page.on("pageerror", () => {});
      await heardBoth;
      expect(texts).toEqual(["first", "second"]);
      consoleSubscription.close();
      errorsSubscription.close();
      await run.finish();
      await collie.close();
      expect(played.done()).toEqual({ kind: "finished" });
      // `process.emitWarning` delivers `"warning"` listeners on the next tick.
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      process.off("warning", listen);
    }

    expect(warnings).toEqual(
      expect.arrayContaining([
        experimental("run.start"),
        experimental("page.console"),
        experimental("page.page_error"),
      ]),
    );
    expect(warnings.filter((warning) => warning === experimental("run.start"))).toHaveLength(1);
  },
);
