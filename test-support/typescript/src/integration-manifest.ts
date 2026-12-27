import { readFileSync } from "node:fs";
import { join } from "node:path";
import { parse } from "smol-toml";

export interface IntegrationManifest {
  readonly actions: ReadonlySet<string>;
  readonly triggers: ReadonlySet<string>;
}

// xtask's Feature inventory (ADR 0072) treats an omitted list as empty.
export function readIntegrationManifest(packageDir: string): IntegrationManifest {
  const manifest = parse(readFileSync(join(packageDir, "integration.toml"), "utf8"));
  const names = new Set<string>();
  function members(key: "actions" | "triggers"): ReadonlySet<string> {
    const values: unknown = manifest[key] ?? [];
    if (!Array.isArray(values)) {
      throw new TypeError(`integration.toml must list ${key} as an array.`);
    }
    const result = new Set<string>();
    for (const value of values) {
      if (typeof value !== "string" || names.has(value)) {
        throw new TypeError("Integration action and trigger names must be distinct strings.");
      }
      names.add(value);
      result.add(value);
    }
    return result;
  }

  return { actions: members("actions"), triggers: members("triggers") };
}
