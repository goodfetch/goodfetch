// Unit tests for local Verdaccio registry configuration and temporary folder cleanup in `install.ts`.
import { chmodSync, existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { rm } from "node:fs/promises";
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
  test("configures bounded retries for fs/promises rm to tolerate transient Windows handle-release EPERM errors", () => {
    expect(INSTALL_TEMP_RM_OPTIONS).toEqual({
      recursive: true,
      force: true,
      maxRetries: 10,
      retryDelay: 200,
    });
  });

  test("asynchronously removes nested directories with read-only files and succeeds when already absent", async () => {
    const folder = mkdtempSync(join(tmpdir(), "goodfetch-rm-unit-"));
    const nested = join(folder, "deno café", "bin");
    const readonlyFile = join(nested, "readonly.txt");
    mkdirSync(nested, { recursive: true });
    writeFileSync(join(nested, "marker.txt"), "ok");
    writeFileSync(readonlyFile, "locked");
    chmodSync(readonlyFile, 0o444);

    try {
      const removal = removeTempFolder(folder);
      expect(removal).toBeInstanceOf(Promise);
      await removal;
      expect(existsSync(folder)).toBe(false);

      // Calling again on an absent folder resolves cleanly (`force: true`).
      await expect(removeTempFolder(folder)).resolves.toBeUndefined();
    } finally {
      if (existsSync(readonlyFile)) {
        chmodSync(readonlyFile, 0o644);
      }
      await rm(folder, { recursive: true, force: true });
    }
  });
});
