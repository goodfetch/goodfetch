import { expect, test } from "vitest";

test("reads a value", { retry: { max: 0, count: 3 } }, () => {
  expect(1).toBe(1);
});
