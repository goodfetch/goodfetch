// Unit tests for local Verdaccio registry configuration in `install.ts`.
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { registryConfig } from "./install.ts";

/** Parses a megabyte size string like `"512mb"` into megabytes. */
function parseMegabytes(value: string): number {
  const match = /^(\d+)mb$/iu.exec(value);
  if (match?.[1] === undefined) {
    throw new Error(`expected "<number>mb" size string, got ${JSON.stringify(value)}`);
  }
  return Number(match[1]);
}

describe("registryConfig", () => {
  test("configures max_body_size above 100 MB so large platform binary tarballs publish without HTTP 413", () => {
    const folder = join("/tmp", "goodfetch-registry-unit");
    const config = registryConfig(folder);

    expect(config.max_body_size).toBe("512mb");
    expect(parseMegabytes(config.max_body_size)).toBeGreaterThan(100);
    expect(config.storage).toBe(join(folder, "storage"));
    expect(config.uplinks).toEqual({});
    expect(config.middlewares).toEqual({});
  });
});
