// Runtime cost-tag guards for container, registry, and browser helpers (spec #4339 / N6).
import { afterEach, describe, expect, it } from "vitest";
import { requireCostTag } from "./cost-tags.ts";
import { TestSupportError } from "./errors.ts";
import { test } from "./fixtures.ts";
import { installPacked, startRegistry, type Registry } from "./install.ts";
import { runN8nWorkflow, startActivepieces } from "./integrations.ts";
import { journey } from "./journey.ts";
import { ProcessRecord } from "./process-record.ts";

describe("runtime cost-tag guards", () => {
  it("runN8nWorkflow fails immediately when the calling test lacks `container`", async () => {
    await expect(
      runN8nWorkflow({
        workflowId: "guard-check",
        workflow: { id: "guard-check", name: "guard-check", nodes: [], connections: {} },
      }),
    ).rejects.toMatchObject({
      code: "cost_tag_missing",
      message: expect.stringContaining("container"),
    });
  });

  it(
    "runN8nWorkflow fails immediately when the calling test is tagged `hermetic`",
    { tags: ["hermetic"] },
    async () => {
      await expect(
        runN8nWorkflow({
          workflowId: "guard-check",
          workflow: { id: "guard-check", name: "guard-check", nodes: [], connections: {} },
        }),
      ).rejects.toMatchObject({
        code: "cost_tag_missing",
        message: expect.stringContaining("container"),
      });
    },
  );

  it("startActivepieces fails immediately when the calling test lacks `container`", async () => {
    await expect(startActivepieces()).rejects.toMatchObject({
      code: "cost_tag_missing",
      message: expect.stringContaining("container"),
    });
  });

  it("startRegistry fails immediately when the calling test lacks `registry`", async () => {
    await expect(startRegistry("/nonexistent-guard-folder")).rejects.toMatchObject({
      code: "cost_tag_missing",
      message: expect.stringContaining("registry"),
    });
  });

  it(
    "installPacked fails immediately when the calling test lacks `registry`",
    { tags: ["hermetic"] },
    async () => {
      const dummyRegistry: Registry = {
        url: "http://127.0.0.1:1/",
        publish: async () => {},
        close: async () => {},
      };
      const processes = new ProcessRecord();
      try {
        await expect(
          installPacked({
            manager: "npm",
            registry: dummyRegistry,
            folder: "/nonexistent-guard-folder",
            packages: ["@goodfetch/collie"],
            processes,
          }),
        ).rejects.toMatchObject({
          code: "cost_tag_missing",
          message: expect.stringContaining("registry"),
        });
      } finally {
        await processes.close();
      }
    },
  );

  it("requireCostTag enforces `browser` for Browser Mode setup tasks", () => {
    let caught: unknown;
    try {
      requireCostTag("browser", "Vitest Browser Mode", {
        name: "untagged component test",
        fullName: "suite > untagged component test",
        tags: ["hermetic"],
      });
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(TestSupportError);
    expect(caught).toMatchObject({
      code: "cost_tag_missing",
      message: expect.stringContaining("Vitest Browser Mode"),
    });
    expect(() =>
      requireCostTag("browser", "Vitest Browser Mode", {
        name: "tagged component test",
        fullName: "suite > tagged component test",
        tags: ["browser"],
      }),
    ).not.toThrow();
  });

  it("journey browser options reject tests lacking `browser` before spawning test-env", async () => {
    const processes = new ProcessRecord();
    try {
      const runWithBrowser = journey(() => {}, { browser: true });
      await expect(
        runWithBrowser({
          processes,
          toolManifest: undefined,
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- minimal Vitest task shape for tag-guard unit check.
          task: {
            name: "J-013@sdk-typescript",
            fullName: "J-013@sdk-typescript",
            tags: ["hermetic", "J-013", "sdk-typescript"],
          } as Parameters<typeof runWithBrowser>[0]["task"],
        }),
      ).rejects.toMatchObject({
        code: "cost_tag_missing",
        message: expect.stringContaining("browser"),
      });

      const runWithDownload = journey(() => {}, { browserDownload: "served" });
      await expect(
        runWithDownload({
          processes,
          toolManifest: undefined,
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- minimal Vitest task shape for tag-guard unit check.
          task: {
            name: "J-043@sdk-typescript",
            fullName: "J-043@sdk-typescript",
            tags: ["hermetic", "J-043", "sdk-typescript"],
          } as Parameters<typeof runWithDownload>[0]["task"],
        }),
      ).rejects.toMatchObject({
        code: "cost_tag_missing",
        message: expect.stringContaining("browser"),
      });
    } finally {
      await processes.close();
    }
  });

  describe("browser fixtures without `browser` tag", () => {
    test.override("withBrowser", true);

    afterEach(({ task }) => {
      const message = (task.result?.errors ?? []).map((error) => error.message).join("\n");
      if (!message.includes("withBrowser requires the `browser` Vitest cost tag")) {
        throw new Error(`expected cost_tag_missing for withBrowser, got: ${message}`);
      }
    });

    test.fails(
      "enabling withBrowser without `browser` fails with cost_tag_missing",
      { tags: ["hermetic"] },
      ({ testEnv }) => {
        expect(testEnv.folder).toBeTypeOf("string");
      },
    );
  });

  describe("browserDownload fixture without `browser` tag", () => {
    test.override("browserDownload", "not-found");

    afterEach(({ task }) => {
      const message = (task.result?.errors ?? []).map((error) => error.message).join("\n");
      if (!message.includes("browserDownload requires the `browser` Vitest cost tag")) {
        throw new Error(`expected cost_tag_missing for browserDownload, got: ${message}`);
      }
    });

    test.fails(
      "enabling browserDownload without `browser` fails with cost_tag_missing",
      { tags: ["hermetic"] },
      ({ testEnv }) => {
        expect(testEnv.folder).toBeTypeOf("string");
      },
    );
  });
});
