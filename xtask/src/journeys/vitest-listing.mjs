// Lists the workspace's Vitest tests with their project and tags, which
// `vitest list --json` leaves out, for `xtask journeys listings`,
// `xtask test-tiers`, and `xtask stress` (ADR 0063; spec #4339 / N6). It runs
// as `node --input-type=module --eval` from the workspace's folder, so `vitest`
// resolves from that folder's packages and Vitest reads its configuration
// there. It writes `[{ name, file, project, tags, mode }]` to the path it is
// given (or stdout when given `-`), `mode` being Vitest's: `run`, `only`,
// `skip` or `todo`. An optional `--changed=<rev>` argument restricts collection
// to tests reached by changes since `<rev>`.
import { writeFileSync } from "node:fs";
import { createVitest } from "vitest/node";

const out = process.argv[1];
const changedArg = process.argv.slice(2).find((argument) => argument.startsWith("--changed="));
const changed = changedArg === undefined ? undefined : changedArg.slice("--changed=".length);
// Vitest's own commands set these before they load the configuration, and
// `createVitest` does not: a configuration or a plugin that reads them
// would otherwise collect other tests than a run collects.
process.env["TEST"] = "true";
process.env["VITEST"] = "true";
process.env["NODE_ENV"] ??= "test";
const vitest = await createVitest({
  watch: false,
  run: true,
  ...(changed === undefined ? {} : { changed }),
});
try {
  // A module that fails to collect, such as one with an undeclared tag,
  // sets the exit code, which fails the listing. `collect` runs no reporter,
  // so nothing would say why: each error goes to stderr, which the failure
  // quotes.
  const { testModules, unhandledErrors } = await vitest.collect();
  for (const testModule of testModules) {
    for (const error of testModule.errors()) {
      process.stderr.write(`${testModule.moduleId}: ${error.message}\n`);
    }
  }
  for (const error of unhandledErrors) {
    process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
  }
  const tests = testModules.flatMap((testModule) =>
    [...testModule.children.allTests()].map((test) => ({
      name: test.fullName,
      file: testModule.moduleId,
      project: testModule.project?.name ?? null,
      tags: test.tags,
      mode: test.options.mode,
    })),
  );
  const payload = `${JSON.stringify(tests, null, 2)}\n`;
  if (out === "-") {
    process.stdout.write(payload);
  } else {
    writeFileSync(out, payload);
  }
} finally {
  await vitest.close();
}
