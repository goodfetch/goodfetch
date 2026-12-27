// Exercise the SDK manifest reader through the same command as `xtask sdk-exports` (ADR 0099).
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const SCRIPT_PATH = join(REPO_ROOT, "xtask", "src", "sdk_manifests", "typescript-exports.mjs");

interface ExportedMember {
  readonly entry: string;
  readonly receiver: string;
  readonly member: string;
  readonly generated: boolean;
  readonly library: boolean;
  readonly markers: readonly string[];
}

function isExportedMember(value: unknown): value is ExportedMember {
  return (
    typeof value === "object" &&
    value !== null &&
    "entry" in value &&
    typeof value.entry === "string" &&
    "receiver" in value &&
    typeof value.receiver === "string" &&
    "member" in value &&
    typeof value.member === "string" &&
    "generated" in value &&
    typeof value.generated === "boolean" &&
    "library" in value &&
    typeof value.library === "boolean" &&
    "markers" in value &&
    Array.isArray(value.markers)
  );
}

function runExportsScript(sdkDir: string): readonly ExportedMember[] {
  const source = readFileSync(SCRIPT_PATH, "utf8");
  const stdout = execFileSync(process.execPath, ["--input-type=module", "--eval", source, sdkDir], {
    cwd: REPO_ROOT,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  const parsed: unknown = JSON.parse(stdout);
  if (!Array.isArray(parsed) || !parsed.every(isExportedMember)) {
    throw new TypeError("typescript-exports.mjs did not return an array of ExportedMember objects");
  }
  return parsed;
}

function membersIn(declarations: readonly string[]): (receiver: string) => string[] {
  const sdkRoot = mkdtempSync(join(tmpdir(), "gf-ts-exports-"));
  try {
    const pkgDir = join(sdkRoot, "sample");
    mkdirSync(join(pkgDir, "src"), { recursive: true });
    writeFileSync(
      join(pkgDir, "package.json"),
      JSON.stringify({
        name: "@goodfetch/sample-sdk",
        type: "module",
        exports: { ".": "./src/index.ts" },
      }),
      "utf8",
    );
    writeFileSync(
      join(pkgDir, "tsconfig.json"),
      JSON.stringify({
        compilerOptions: {
          target: "es2024",
          module: "nodenext",
          moduleResolution: "nodenext",
          strict: true,
          noEmit: true,
        },
        include: ["src/**/*.ts"],
      }),
      "utf8",
    );
    writeFileSync(join(pkgDir, "src", "index.ts"), declarations.join("\n"), "utf8");

    const exported = runExportsScript(sdkRoot).filter((m) => !m.library);
    return (receiver) =>
      exported
        .filter((m) => m.receiver === receiver)
        .map((m) => m.member)
        .toSorted();
  } finally {
    rmSync(sdkRoot, { recursive: true, force: true });
  }
}

describe("typescript-exports.mjs", () => {
  test("lists public class members and omits internal and non-public constructors", () => {
    const membersOf = membersIn([
      "export class PublicCtor {",
      "  #secret = 1;",
      "  private hidden = 2;",
      "  protected semiHidden = 3;",
      "  readonly visible = 4;",
      "  static expose(): number { return 1; }",
      "  private static conceal(): number { return 2; }",
      "  constructor(public readonly id: string) {}",
      "  readSecret(): number { return this.#secret + this.hidden + this.semiHidden; }",
      "}",
      "export class InternalCtor {",
      "  /** @internal Built by the SDK; a program never constructs one. */",
      "  constructor(readonly value: number) {}",
      "  read(): number { return this.value; }",
      "}",
      "export class PrivateCtor {",
      "  private constructor() {}",
      "  static make(): PrivateCtor { return new PrivateCtor(); }",
      "}",
      "export class ProtectedCtor {",
      "  protected constructor() {}",
      "}",
    ]);
    expect(membersOf("(module)")).toEqual([
      "InternalCtor",
      "PrivateCtor",
      "ProtectedCtor",
      "PublicCtor",
    ]);
    expect(membersOf("PublicCtor")).toEqual([
      "constructor",
      "expose",
      "id",
      "readSecret",
      "visible",
    ]);
    expect(membersOf("InternalCtor")).toEqual(["read", "value"]);
    expect(membersOf("PrivateCtor")).toEqual(["make"]);
    expect(membersOf("ProtectedCtor")).toEqual([]);
  });

  test("lists data interfaces by name and includes members of interfaces with methods", () => {
    const membersOf = membersIn([
      "export interface DataOnly {",
      "  readonly flag: boolean;",
      "}",
      "export interface Behavioral {",
      "  readonly label: string;",
      "  run(): void;",
      "}",
    ]);
    expect(membersOf("(module)")).toEqual(["Behavioral", "DataOnly"]);
    expect(membersOf("DataOnly")).toEqual([]);
    expect(membersOf("Behavioral")).toEqual(["label", "run"]);
  });

  test("omits internal constructor overloads and keeps implicit public constructors", () => {
    const membersOf = membersIn([
      "export class OverloadedInternal {",
      "  /** @internal */",
      "  constructor(value: string);",
      "  /** @internal */",
      "  constructor(value: number);",
      "  constructor(readonly value: string | number) {}",
      "}",
      "export class ImplicitCtor {",
      "  readonly ok = true;",
      "}",
    ]);
    expect(membersOf("OverloadedInternal")).toEqual(["value"]);
    expect(membersOf("ImplicitCtor")).toEqual(["constructor", "ok"]);
  });
});
