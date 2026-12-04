// Lists the workspace's Vitest tests with their project, tags, and source line,
// which `vitest list --json` leaves out, for `xtask journeys listings`,
// `xtask test-tiers`, `xtask stress`, and Level 2 Vitest resume filters
// (ADR 0063; spec #4339 / N6; #4371). It runs as `node --input-type=module
// --eval` from the workspace's folder, so `vitest` resolves from that folder's
// packages and Vitest reads its configuration there. It writes
// `[{ name, file, project, tags, mode, line }]` to the path it is given (or
// stdout when given `-`), `mode` being Vitest's: `run`, `only`, `skip` or
// `todo`, and `line` being the 1-based source line (`test.location?.line ??
// null`). An optional `--changed=<rev>` argument restricts collection to tests
// reached by changes since `<rev>`.
import { writeFileSync } from "node:fs";
import { createVitest, parseCLI } from "vitest/node";

const out = process.argv[1];
const cliArgs = process.argv.slice(2);
const { filter, options } = parseCLI(["vitest", "run", ...cliArgs]);
// Vitest's own commands set these before they load the configuration, and
// `createVitest` does not: a configuration or a plugin that reads them
// would otherwise collect other tests than a run collects.
process.env["TEST"] = "true";
process.env["VITEST"] = "true";
process.env["NODE_ENV"] ??= "test";
const vitest = await createVitest({
  ...options,
  watch: false,
  run: true,
  includeTaskLocation: true,
});
try {
  // A module that fails to collect, such as one with an undeclared tag,
  // sets the exit code, which fails the listing. `collect` runs no reporter,
  // so nothing would say why: each error goes to stderr, which the failure
  // quotes.
  // Collect by loading each file (`staticParse: false`), as a run collects it:
  // read statically, a `test.for` or `test.each` test is one test under its
  // unformatted title (`reads %s`), not one per case under the name it runs as.
  const { testModules, unhandledErrors } = await vitest.collect(
    filter.length > 0 ? filter : undefined,
    { staticParse: false },
  );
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
      line: test.location?.line ?? null,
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
