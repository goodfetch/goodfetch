// The kit's sample test under Jest, with `jest.config.mjs` beside it.
import { test } from "@jest/globals";
import { aRunFinishesOnTheTestEngine } from "./sample.ts";

// oxlint-disable-next-line vitest/expect-expect -- the sample asserts with `node:assert`, in `sample.ts`.
test("a Run finishes on the test engine", aRunFinishesOnTheTestEngine);
