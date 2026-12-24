// Unit tests for local Verdaccio registry configuration and temporary folder cleanup in `install.ts`.
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { INSTALL_TEMP_RM_OPTIONS, registryConfig, removeTempFolder } from "./install.ts";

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

describe("removeTempFolder", () => {
  test("configures bounded retries to tolerate transient Windows handle-release EPERM errors", () => {
    expect(INSTALL_TEMP_RM_OPTIONS).toEqual({
      recursive: true,
      force: true,
      maxRetries: 10,
      retryDelay: 200,
    });
  });

  test("removes nested temporary directories and succeeds when the folder is already absent", () => {
    const folder = mkdtempSync(join(tmpdir(), "goodfetch-rm-unit-"));
    const nested = join(folder, "deno café", "bin");
    mkdirSync(nested, { recursive: true });
    writeFileSync(join(nested, "marker.txt"), "ok");

    removeTempFolder(folder);
    expect(existsSync(folder)).toBe(false);

    // Calling again on an absent folder succeeds (`force: true`).
    expect(() => removeTempFolder(folder)).not.toThrow();
  });
});
