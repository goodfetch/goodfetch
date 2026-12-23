// Unit tests for local Verdaccio registry configuration in `install.ts`.
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { registryConfig } from "./install.ts";

describe("registryConfig", () => {
  test("configures max_body_size to 512mb so large platform binary tarballs publish without HTTP 413", () => {
    const folder = join("/tmp", "goodfetch-registry-unit");
    const config = registryConfig(folder);

    expect(config.max_body_size).toBe("512mb");
    expect(config.storage).toBe(join(folder, "storage"));
    expect(config.uplinks).toEqual({});
    expect(config.middlewares).toEqual({});
  });
});
