// Covers: story:12-60 (ADRs 0031, 0068, 0149).
import { createElement } from "react";
import { renderToString } from "react-dom/server";
import { describe, expect, test, vi } from "vitest";
import { GoodfetchLiveView } from "./index.ts";

describe("<GoodfetchLiveView> SSR", () => {
  test(
    "renders in Node SSR without emitting useLayoutEffect warnings",
    { tags: ["story:12-60"] },
    () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      try {
        const html = renderToString(
          createElement(GoodfetchLiveView, {
            url: "ws://127.0.0.1:7878/live-view",
            session: "ses-ssr-1",
            token: "tok-ssr-1",
          }),
        );
        expect(html).toContain("<goodfetch-live-view");
        expect(html).toContain('session="ses-ssr-1"');
        const warnings = errorSpy.mock.calls.map((args) => args.map(String).join(" "));
        expect(warnings.filter((line) => line.includes("useLayoutEffect"))).toEqual([]);
      } finally {
        errorSpy.mockRestore();
      }
    },
  );
});
