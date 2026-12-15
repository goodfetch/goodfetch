import { describe, expect, test } from "vitest";
import { checkDeploymentVariables } from "./deployment-variables.ts";

describe("checkDeploymentVariables", () => {
  test.for([
    { key: "GOODFETCH_🌍🌍🌍🌍🌍", suggestion: { closest: "GOODFETCH_HOME" } },
    { key: "GOODFETCH_🌍🌍🌍🌍🌍🌍", suggestion: {} },
  ])(
    "deployment spelling suggestions use a code point threshold for $key",
    ({ key, suggestion }) => {
      expect(() => checkDeploymentVariables({ [key]: "value" })).toThrow(
        expect.objectContaining({ code: "setting_unknown", details: { key, ...suggestion } }),
      );
    },
  );
});
