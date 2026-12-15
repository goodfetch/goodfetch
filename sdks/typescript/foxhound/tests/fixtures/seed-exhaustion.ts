// Child-process driver exhausting a 1,000,000 small-item generator through
// `run.addSeeds()` against the in-memory scripted seed engine. Running the
// full-exhaustion loop in a dedicated Node process avoids Vitest's global
// `detectAsyncLeaks` `async_hooks` stack-trace hook (~40 us/Promise x 2M
// `for await` Promises = ~95s) while proving real end-to-end completion,
// bounded credit-window flow control, and clean event-loop drain on exit.
import { Crawl, seed } from "@goodfetch/foxhound";
import { connectOver } from "@goodfetch/foxhound/testing";
import { createSeedScriptedEngine } from "../seed-engine.ts";

const TOTAL = 1_000_000;
const fullEngine = createSeedScriptedEngine(false);
const foxhound = await connectOver(fullEngine.transport);
const fullCrawl = new Crawl();
const page = fullCrawl.label("page");
fullCrawl.handle(page, async () => undefined);
const run = await foxhound.startCrawl(fullCrawl, {
  seeds: [seed("https://shop.test/0", page)],
});

let yielded = 0;
let closed = false;
function* genAllMillion() {
  try {
    for (let i = 1; i <= TOTAL; i += 1) {
      yielded += 1;
      yield seed(`https://shop.test/${String(i)}`, page);
    }
  } finally {
    closed = true;
  }
}

let count = 0;
let firstAnswer: unknown;
let lastAnswer: unknown;
for await (const ans of run.addSeeds(genAllMillion())) {
  count += 1;
  if (count === 1) firstAnswer = ans;
  if (count === TOTAL) lastAnswer = ans;
}
await foxhound.close();

process.stdout.write(
  JSON.stringify({
    closed,
    yielded,
    count,
    firstAnswer,
    lastAnswer,
    maxInFlight: fullEngine.getMaxInFlight(),
  }),
);
