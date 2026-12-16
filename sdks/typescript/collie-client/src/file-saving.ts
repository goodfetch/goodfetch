// The program's side of file saving (ADR 0116): a file is written whole or
// not at all. Its bytes go into a hidden temporary file beside the path,
// `.<name>.<random>.partial`, which is synced, then renamed over the path,
// missing folders made first and a file there replaced. A failure, a
// deadline or a cancellation removes the temporary file, so the path holds
// the whole file or what it held before. A failure the path causes is told
// from one of the storage by the OS's error, raised as `path_not_writable`
// or `file_write_failed` with side `program`, the Node system error chained
// as the cause. Once the rename replaces the path, a folder-sync failure
// raises nonretryable `file_write_failed` with `side: "program"`,
// `replaced: true`, and `durability: "uncertain"` without rolling back the
// installed file. An Attached engine writes the path itself under the same
// rule; a Daemon (local or remote) streams the bytes, under credits, and
// this writes them.
import { execFile } from "node:child_process";
import { randomBytes } from "node:crypto";
import { lstat, mkdir, open, rename, rm, stat, type FileHandle } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import type { ClientConnection } from "./client-connection.ts";
import type { RunCopyConnection } from "./handle.ts";
import { FileWriteFailedError, PathNotWritableError } from "./generated/errors.ts";

/** What a write names in its errors' `fix`: the call whose path argument it was, such as `saveAs`. */
export interface FileWriteOptions {
  /** The call the program made, named in the errors' `fix`, such as `saveAs` or `screenshot()`. */
  readonly call: string;
  /** Gives the write up before the rename, removing its temporary file. */
  readonly signal?: AbortSignal | undefined;
}

/** The reasons ADR 0116 gives `path_not_writable`; every other one is the storage's. */
const PATH_REASONS: ReadonlySet<string> = new Set([
  "permission_denied",
  "read_only_filesystem",
  "is_a_directory",
  "not_a_directory",
  "invalid_filename",
  "file_too_large",
  "not_found",
]);

/** ADR 0116's reason for each Node error code a file write meets; any other is `other`. */
const REASONS: Readonly<Record<string, string>> = {
  ENOSPC: "storage_full",
  EDQUOT: "quota_exceeded",
  EACCES: "permission_denied",
  EPERM: "permission_denied",
  EROFS: "read_only_filesystem",
  EISDIR: "is_a_directory",
  ENOTDIR: "not_a_directory",
  ENAMETOOLONG: "invalid_filename",
  EFBIG: "file_too_large",
  ENOENT: "not_found",
};

/** What ADR 0116 tells of a failure: its reason, and the OS's name for it. */
interface Failure {
  readonly reason: string;
  readonly osCode: string | null;
  readonly message: string;
  readonly cause: unknown;
}

/** The Node error code of `error`, a system error, if it has one. */
function codeOf(error: unknown): string | undefined {
  if (typeof error === "object" && error !== null && "code" in error) {
    const { code } = error;
    return typeof code === "string" ? code : undefined;
  }
  return undefined;
}

/** The failure `error` is, as it happened while the write did `doing`. */
function failureOf(error: unknown, doing: string): Failure {
  const code = codeOf(error);
  const told = error instanceof Error ? error.message : String(error);
  return {
    reason: (code === undefined ? undefined : REASONS[code]) ?? "other",
    osCode: code ?? null,
    message: `could not ${doing}: ${told}`,
    cause: error,
  };
}

/** What to change in the path argument of `call`, for `reason`. */
function pathFix(call: string, reason: string): string {
  switch (reason) {
    case "is_a_directory":
      return `Give \`${call}\` a file name, not a folder.`;
    case "not_a_directory":
      return `Give \`${call}\` a path whose parent folders are folders, not files.`;
    case "invalid_filename":
      return `Give \`${call}\` a file name this filesystem accepts.`;
    case "file_too_large":
      return `Give \`${call}\` a path on a filesystem that holds a file this size.`;
    default:
      return `Give \`${call}\` a path in a folder this user can write.`;
  }
}

/** The error the program sees for `failure` at `path`, the path as given. */
function errorOf(failure: Failure, path: string, call: string): Error {
  if (PATH_REASONS.has(failure.reason)) {
    return new PathNotWritableError(
      `The path \`${path}\` cannot be written (${failure.message}); nothing was written there.`,
      {
        fix: pathFix(call, failure.reason),
        details: { reason: failure.reason, os_code: failure.osCode, path },
        cause: failure.cause,
      },
    );
  }
  return new FileWriteFailedError(
    `The file could not be written at \`${path}\` (${failure.message}); the path holds what it held before.`,
    {
      fix: `Free space where \`${path}\` is, then call \`${call}\` again.`,
      details: { reason: failure.reason, os_code: failure.osCode, path, side: "program" },
      cause: failure.cause,
    },
  );
}

/**
 * The error for a folder-sync failure after the rename already replaced `path`
 * (ADR 0116): always nonretryable `file_write_failed` with `side: "program"`,
 * `replaced: true`, and `durability: "uncertain"`, bypassing `PATH_REASONS`
 * even on `EACCES`.
 */
function replacedErrorOf(failure: Failure, path: string, call: string): FileWriteFailedError {
  return new FileWriteFailedError(
    `The file replaced \`${path}\`, but synchronizing its folder failed (${failure.message}); survival of a power cut is not confirmed, and a later writer may have changed that path since.`,
    {
      fix: `Inspect \`${path}\` or issue an explicit new \`${call}\` call.`,
      details: {
        reason: failure.reason,
        os_code: failure.osCode,
        path,
        side: "program",
        replaced: true,
        durability: "uncertain",
      },
      cause: failure.cause,
    },
  );
}

/** What to change in a folder path argument of `call`, for `reason`. */
function folderPathFix(call: string, reason: string): string {
  switch (reason) {
    case "not_a_directory":
      return `Give \`${call}\` a folder path whose target and parent folders are folders, not files or links.`;
    case "invalid_filename":
      return `Give \`${call}\` a folder name this filesystem accepts.`;
    case "file_too_large":
      return `Give \`${call}\` a path on a filesystem that holds a folder this size.`;
    default:
      return `Give \`${call}\` a folder path in a parent folder this user can write.`;
  }
}

/** The error the program sees for a folder write `failure` at `path`, as given. */
function folderErrorOf(failure: Failure, path: string, call: string): Error {
  if (PATH_REASONS.has(failure.reason)) {
    return new PathNotWritableError(
      `The path \`${path}\` cannot be written (${failure.message}); nothing was written there.`,
      {
        fix: folderPathFix(call, failure.reason),
        details: { reason: failure.reason, os_code: failure.osCode, path },
        cause: failure.cause,
      },
    );
  }
  return new FileWriteFailedError(
    `The folder could not be written at \`${path}\` (${failure.message}); the path holds what it held before.`,
    {
      fix: `Free space where \`${path}\` is, then call \`${call}\` again.`,
      details: { reason: failure.reason, os_code: failure.osCode, path, side: "program" },
      cause: failure.cause,
    },
  );
}

/** Post-switch parent-folder sync failure for a folder save (ADR 0116). */
function folderReplacedErrorOf(failure: Failure, path: string, call: string): FileWriteFailedError {
  return new FileWriteFailedError(
    `The folder replaced \`${path}\`, but synchronizing its parent folder failed (${failure.message}); survival of a power cut is not confirmed, and a later writer may have changed that path since.`,
    {
      fix: `Inspect \`${path}\` or issue an explicit new \`${call}\` call.`,
      details: {
        reason: failure.reason,
        os_code: failure.osCode,
        path,
        side: "program",
        replaced: true,
        durability: "uncertain",
      },
      cause: failure.cause,
    },
  );
}

/** Error raised when a streamed `GFSE` folder bundle has invalid framing. */
function invalidBundleError(message: string, path: string, call: string): FileWriteFailedError {
  return new FileWriteFailedError(
    `The static folder bundle could not be read (${message}); \`${path}\` holds what it held before.`,
    {
      fix: `Check the engine's storage, then call \`${call}\` again.`,
      details: { reason: "other", os_code: null, path: null, side: "engine" },
    },
  );
}

/** POSIX error codes that mean `fsync(2)` on a directory is unsupported on this filesystem. */
const UNSUPPORTED_DIR_SYNC_CODES: ReadonlySet<string> = new Set([
  "EINVAL",
  "ENOTSUP",
  "EOPNOTSUPP",
  "ENOSYS",
]);

/** Whether `code` reports that directory `fsync(2)` is unsupported on the filesystem. */
export function isUnsupportedDirSyncCode(code: string | undefined): boolean {
  return code !== undefined && UNSUPPORTED_DIR_SYNC_CODES.has(code);
}

/** The most bytes one path segment may hold: a file system's name limit. */
const NAME_MAX_BYTES = 255;

/** Windows reserved device names, in upper case (matching `goodfetch-saved-file`). */
const RESERVED_NAMES: ReadonlySet<string> = new Set([
  "CON",
  "PRN",
  "AUX",
  "NUL",
  "COM0",
  "COM1",
  "COM2",
  "COM3",
  "COM4",
  "COM5",
  "COM6",
  "COM7",
  "COM8",
  "COM9",
  "COM\u00b9",
  "COM\u00b2",
  "COM\u00b3",
  "LPT0",
  "LPT1",
  "LPT2",
  "LPT3",
  "LPT4",
  "LPT5",
  "LPT6",
  "LPT7",
  "LPT8",
  "LPT9",
  "LPT\u00b9",
  "LPT\u00b2",
  "LPT\u00b3",
  "CONIN$",
  "CONOUT$",
]);

/** Whether `text` contains any Unicode control character (C0, DEL, or C1). */
function hasControlCharacter(text: string): boolean {
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) {
      return true;
    }
  }
  return false;
}

/** Whether `character` is a path separator on POSIX or Windows. */
function isSeparator(character: string | undefined): boolean {
  return character === "/" || character === "\\";
}

/** Whether `part` is a Windows reserved device name, alone or before an extension. */
function isReservedName(part: string): boolean {
  const dot = part.indexOf(".");
  const stem = (dot === -1 ? part : part.slice(0, dot)).replace(/ +$/u, "");
  return RESERVED_NAMES.has(stem.toUpperCase());
}

/** Strips a host-native root prefix or reports a hostile root prefix. */
function stripHostRoot(
  text: string,
): { readonly ok: true; readonly tail: string } | { readonly ok: false; readonly issue: string } {
  const [first, second, third, fourth] = text;
  if (isSeparator(first) && isSeparator(second)) {
    if (third === "?" && isSeparator(fourth)) {
      return { ok: false, issue: "it uses a Windows verbatim path prefix (`\\\\?\\`)" };
    }
    if (third === "." && isSeparator(fourth)) {
      return { ok: false, issue: "it uses a Windows device namespace prefix (`\\\\.\\`)" };
    }
    return { ok: false, issue: "it uses a UNC path prefix (`\\\\`)" };
  }
  if (isSeparator(first)) {
    if (first === "\\" && process.platform !== "win32") {
      return { ok: false, issue: "it contains a disallowed path separator" };
    }
    return { ok: true, tail: text.slice(1) };
  }
  if (first !== undefined && /^[A-Za-z]$/u.test(first) && second === ":") {
    if (process.platform === "win32" && isSeparator(third)) {
      return { ok: true, tail: text.slice(3) };
    }
    return { ok: false, issue: "it names a Windows drive path" };
  }
  return { ok: true, tail: text };
}

/** What makes one segment of a save path unsafe across OSes, if anything. */
function segmentIssue(part: string): string | undefined {
  if (part === "" || part === ".") {
    return "it names no file";
  }
  if (part === "..") {
    return "it contains a parent traversal (`..`)";
  }
  if (part.includes(":")) {
    return "it contains a colon (alternate data stream)";
  }
  if (/[<>"|?*]/u.test(part)) {
    return "it contains a character forbidden on Windows";
  }
  if (part.endsWith(".") || part.endsWith(" ")) {
    return "a path segment ends with a dot or space";
  }
  if (isReservedName(part)) {
    return "it uses a Windows reserved device name";
  }
  if (Buffer.byteLength(part, "utf8") > NAME_MAX_BYTES) {
    return "a path segment exceeds 255 bytes";
  }
  if (part.normalize("NFC") !== part) {
    return "it is not in Unicode composed form (NFC)";
  }
  return undefined;
}

/**
 * Checks `path` against the portable save-path rules (ADRs 0067 and 0116,
 * matching `goodfetch-saved-file`'s `PathShape::SavePath`).
 */
function checkSavePath(path: string): string | undefined {
  if (path.length === 0) {
    return "it names no file";
  }
  if (hasControlCharacter(path)) {
    return "it contains a control character";
  }
  if (path.endsWith("/") || path.endsWith("\\")) {
    return "it names no file";
  }
  const stripped = stripHostRoot(path);
  if (!stripped.ok) {
    return stripped.issue;
  }
  if (stripped.tail.length === 0) {
    return "it names no file";
  }
  const parts = stripped.tail.split(/[\\/]/u);
  const lastIndex = parts.length - 1;
  for (let index = 0; index < parts.length; index += 1) {
    const part = parts[index];
    if (part === undefined) {
      continue;
    }
    if (part === "." && index < lastIndex) {
      continue;
    }
    const issue = segmentIssue(part);
    if (issue !== undefined) {
      return issue;
    }
  }
  if (process.platform !== "win32" && stripped.tail.includes("\\")) {
    return "it contains a disallowed path separator";
  }
  return undefined;
}

/** Throws `PathNotWritableError` when `path` fails portable save-path validation. */
function assertSavePath(path: string, call: string): void {
  const issue = checkSavePath(path);
  if (issue !== undefined) {
    throw errorOf(found("invalid_filename", null, issue), path, call);
  }
}

/** Throws folder-worded `PathNotWritableError` when `path` fails portable save-path validation. */
function assertFolderSavePath(path: string, call: string): void {
  const issue = checkSavePath(path);
  if (issue !== undefined) {
    throw folderErrorOf(found("invalid_filename", null, issue), path, call);
  }
}

/** Checks a relative path entry inside a `GFSE` bundle (`PathShape::RelativePath`). */
function checkRelativePath(relPath: string): string | undefined {
  if (relPath.length === 0) {
    return "it names no file";
  }
  if (hasControlCharacter(relPath)) {
    return "it contains a control character";
  }
  const [first, second] = relPath;
  if (isSeparator(first)) {
    return "it is an absolute path outside its folder";
  }
  if (first !== undefined && /^[A-Za-z]$/u.test(first) && second === ":") {
    return "it names a Windows drive path";
  }
  if (relPath.normalize("NFC") !== relPath) {
    return "it is not in Unicode composed form (NFC)";
  }
  if (relPath.includes("\\")) {
    return "it contains a disallowed path separator";
  }
  const parts = relPath.split("/");
  for (const part of parts) {
    const issue = segmentIssue(part);
    if (issue !== undefined) {
      return issue;
    }
  }
  return undefined;
}

/** Magic header bytes of a `GFSE` framed folder bundle (`"GFSE\x00\x01"`). */
const FOLDER_BUNDLE_MAGIC = new Uint8Array([0x47, 0x46, 0x53, 0x45, 0x00, 0x01]);
/** Maximum byte length of one entry path in a `GFSE` bundle. */
const MAX_ENTRY_PATH_BYTES = 4096;
/** Strict UTF-8 decoder for `GFSE` entry paths. */
const UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });

type FolderDecodeState =
  | { readonly kind: "magic"; readonly buf: Uint8Array; filled: number }
  | { readonly kind: "path_len"; readonly buf: Uint8Array; filled: number }
  | { readonly kind: "path"; readonly buf: Uint8Array; filled: number }
  | {
      readonly kind: "body_len";
      readonly relPath: string;
      readonly buf: Uint8Array;
      filled: number;
    }
  | { readonly kind: "body"; readonly handle: FileHandle; remaining: bigint }
  | { readonly kind: "finished" };

/** Fills `target` starting at `filled` from `source`, returning `[newFilled, rest]`. */
function fillFixed(
  target: Uint8Array,
  filled: number,
  source: Uint8Array,
): readonly [number, Uint8Array] {
  const take = Math.min(target.byteLength - filled, source.byteLength);
  target.set(source.subarray(0, take), filled);
  return [filled + take, source.subarray(take)];
}

/** Inspects `target` without following symlinks; returns true if an existing directory, false if absent. */
async function rejectNonDirectoryTarget(
  target: string,
  given: string,
  call: string,
): Promise<boolean> {
  try {
    const info = await lstat(target);
    if (info.isSymbolicLink()) {
      throw folderErrorOf(
        found(
          "not_a_directory",
          unixCode("ENOTDIR"),
          `\`${given}\` is a symbolic link, not a folder`,
        ),
        given,
        call,
      );
    }
    if (!info.isDirectory()) {
      throw folderErrorOf(
        found("not_a_directory", unixCode("ENOTDIR"), `\`${given}\` is a file, not a folder`),
        given,
        call,
      );
    }
    return true;
  } catch (error) {
    if (error instanceof PathNotWritableError || error instanceof FileWriteFailedError) {
      throw error;
    }
    if (codeOf(error) === "ENOENT") {
      return false;
    }
    throw folderErrorOf(failureOf(error, "inspect the target folder"), given, call);
  }
}

/**
 * A folder being staged from a streamed `GFSE` framed bundle under ADR 0116's
 * whole-folder switch rule: files are written and synced into a hidden sibling
 * `.<name>.<random>.partial/` folder, then switched into place as a unit.
 */
export class FolderSaving {
  readonly #given: string;
  readonly #path: string;
  readonly #partial: string;
  readonly #call: string;
  readonly #stagedDirs = new Set<string>();
  #state: FolderDecodeState = { kind: "magic", buf: new Uint8Array(6), filled: 0 };
  #installed = false;

  private constructor(given: string, path: string, partial: string, call: string) {
    this.#given = given;
    this.#path = path;
    this.#partial = partial;
    this.#call = call;
  }

  /**
   * Validates `path` and creates a hidden sibling staging folder beside it.
   * Refuses bad paths, files, and symbolic links at `path` before creating
   * or modifying anything there.
   */
  static async create(path: string, options: FileWriteOptions): Promise<FolderSaving> {
    assertFolderSavePath(path, options.call);
    const target = resolve(path);
    const name = basename(target);
    const folder = dirname(target);
    if (name === "" || /[\\/]$/u.test(path)) {
      throw folderErrorOf(
        found("invalid_filename", null, `\`${path}\` names no folder`),
        path,
        options.call,
      );
    }
    await rejectNonDirectoryTarget(target, path, options.call);
    try {
      await mkdir(folder, { recursive: true });
    } catch (error) {
      if (codeOf(error) === "EEXIST") {
        throw folderErrorOf(
          {
            ...found(
              "not_a_directory",
              unixCode("ENOTDIR"),
              `a file is where the parent folder \`${folder}\` should be`,
            ),
            cause: error,
          },
          path,
          options.call,
        );
      }
      throw folderErrorOf(failureOf(error, "make the parent folder"), path, options.call);
    }
    const partial = join(folder, `.${name}.${randomBytes(6).toString("hex")}.partial`);
    try {
      await mkdir(partial);
    } catch (error) {
      throw folderErrorOf(failureOf(error, "create the staging folder"), path, options.call);
    }
    const saving = new FolderSaving(path, target, partial, options.call);
    try {
      await setHidden(partial, true);
    } catch (error) {
      await saving.abort();
      throw folderErrorOf(failureOf(error, "hide the staging folder"), path, options.call);
    }
    return saving;
  }

  /** Consumes the next chunk of `GFSE` framed folder bundle bytes. */
  async write(bytes: Uint8Array): Promise<void> {
    let chunk = bytes;
    try {
      while (chunk.byteLength > 0) {
        chunk = await this.#step(chunk);
      }
    } catch (error) {
      await this.abort();
      throw error;
    }
  }

  async #step(chunk: Uint8Array): Promise<Uint8Array> {
    const state = this.#state;
    switch (state.kind) {
      case "magic":
        return this.#stepMagic(state, chunk);
      case "path_len":
        return this.#stepPathLen(state, chunk);
      case "path":
        return this.#stepPath(state, chunk);
      case "body_len":
        return this.#stepBodyLen(state, chunk);
      case "body":
        return this.#stepBody(state, chunk);
      case "finished":
        throw invalidBundleError(
          "static export bundle has unexpected trailing bytes",
          this.#given,
          this.#call,
        );
      default: {
        const exhaustive: never = state;
        return exhaustive;
      }
    }
  }

  #stepMagic(
    state: Extract<FolderDecodeState, { readonly kind: "magic" }>,
    chunk: Uint8Array,
  ): Uint8Array {
    const [filled, rest] = fillFixed(state.buf, state.filled, chunk);
    state.filled = filled;
    if (filled === FOLDER_BUNDLE_MAGIC.byteLength) {
      for (let i = 0; i < FOLDER_BUNDLE_MAGIC.byteLength; i += 1) {
        if (state.buf[i] !== FOLDER_BUNDLE_MAGIC[i]) {
          throw invalidBundleError(
            "static export bundle has invalid magic header",
            this.#given,
            this.#call,
          );
        }
      }
      this.#state = { kind: "path_len", buf: new Uint8Array(4), filled: 0 };
    }
    return rest;
  }

  #stepPathLen(
    state: Extract<FolderDecodeState, { readonly kind: "path_len" }>,
    chunk: Uint8Array,
  ): Uint8Array {
    const [filled, rest] = fillFixed(state.buf, state.filled, chunk);
    state.filled = filled;
    if (filled === 4) {
      const view = new DataView(state.buf.buffer, state.buf.byteOffset, 4);
      const pathLen = view.getUint32(0, false);
      if (pathLen === 0) {
        this.#state = { kind: "finished" };
      } else if (pathLen > MAX_ENTRY_PATH_BYTES) {
        throw invalidBundleError(
          `static export bundle entry path length ${pathLen} exceeds limit`,
          this.#given,
          this.#call,
        );
      } else {
        this.#state = { kind: "path", buf: new Uint8Array(pathLen), filled: 0 };
      }
    }
    return rest;
  }

  #stepPath(
    state: Extract<FolderDecodeState, { readonly kind: "path" }>,
    chunk: Uint8Array,
  ): Uint8Array {
    const [filled, rest] = fillFixed(state.buf, state.filled, chunk);
    state.filled = filled;
    if (filled === state.buf.byteLength) {
      let relPath: string;
      try {
        relPath = UTF8_DECODER.decode(state.buf);
      } catch {
        throw invalidBundleError(
          "static export bundle entry path is not valid UTF-8",
          this.#given,
          this.#call,
        );
      }
      const issue = checkRelativePath(relPath);
      if (issue !== undefined) {
        throw folderErrorOf(
          found("invalid_filename", null, `\`${relPath}\` is not a safe relative path: ${issue}`),
          this.#given,
          this.#call,
        );
      }
      this.#state = { kind: "body_len", relPath, buf: new Uint8Array(8), filled: 0 };
    }
    return rest;
  }

  async #stepBodyLen(
    state: Extract<FolderDecodeState, { readonly kind: "body_len" }>,
    chunk: Uint8Array,
  ): Promise<Uint8Array> {
    const [filled, rest] = fillFixed(state.buf, state.filled, chunk);
    state.filled = filled;
    if (filled === 8) {
      const view = new DataView(state.buf.buffer, state.buf.byteOffset, 8);
      const bodyLen = view.getBigUint64(0, false);
      const handle = await this.#openStagedFile(state.relPath);
      if (bodyLen === 0n) {
        await this.#closeStagedFile(handle);
        this.#state = { kind: "path_len", buf: new Uint8Array(4), filled: 0 };
      } else {
        this.#state = { kind: "body", handle, remaining: bodyLen };
      }
    }
    return rest;
  }

  async #stepBody(
    state: Extract<FolderDecodeState, { readonly kind: "body" }>,
    chunk: Uint8Array,
  ): Promise<Uint8Array> {
    const maxTake =
      state.remaining > BigInt(chunk.byteLength) ? chunk.byteLength : Number(state.remaining);
    let written = 0;
    try {
      while (written < maxTake) {
        const { bytesWritten } = await state.handle.write(chunk, written, maxTake - written);
        written += bytesWritten;
      }
    } catch (error) {
      throw folderErrorOf(failureOf(error, "write a staged file"), this.#given, this.#call);
    }
    state.remaining -= BigInt(maxTake);
    if (state.remaining === 0n) {
      await this.#closeStagedFile(state.handle);
      this.#state = { kind: "path_len", buf: new Uint8Array(4), filled: 0 };
    }
    return chunk.subarray(maxTake);
  }

  async #openStagedFile(relPath: string): Promise<FileHandle> {
    const parts = relPath.split("/");
    if (parts.length > 1) {
      let prefix = "";
      for (let i = 0; i < parts.length - 1; i += 1) {
        const seg = parts[i];
        if (seg === undefined) {
          continue;
        }
        prefix = prefix === "" ? seg : join(prefix, seg);
        this.#stagedDirs.add(prefix);
      }
      try {
        await mkdir(join(this.#partial, prefix), { recursive: true });
      } catch (error) {
        throw folderErrorOf(failureOf(error, "create a staged subfolder"), this.#given, this.#call);
      }
    }
    try {
      return await open(join(this.#partial, relPath), "wx");
    } catch (error) {
      throw folderErrorOf(failureOf(error, "create a staged file"), this.#given, this.#call);
    }
  }

  async #closeStagedFile(handle: FileHandle): Promise<void> {
    try {
      await handle.sync();
    } catch (error) {
      await handle.close().catch(() => undefined);
      throw folderErrorOf(failureOf(error, "sync a staged file"), this.#given, this.#call);
    }
    try {
      await handle.close();
    } catch (error) {
      throw folderErrorOf(failureOf(error, "close a staged file"), this.#given, this.#call);
    }
  }

  /**
   * Verifies the bundle ended cleanly, syncs all staged folders, switches the
   * folder into place at `target`, and syncs its parent folder.
   */
  async finish(signal?: AbortSignal): Promise<void> {
    if (this.#state.kind !== "finished") {
      await this.abort();
      throw invalidBundleError(
        "static export bundle ended before its terminator",
        this.#given,
        this.#call,
      );
    }
    try {
      const dirs = [...this.#stagedDirs].toSorted(
        (a, b) => b.split(/[\\/]/u).length - a.split(/[\\/]/u).length,
      );
      for (const relDir of dirs) {
        await syncFolder(join(this.#partial, relDir));
      }
      await syncFolder(this.#partial);
      await setHidden(this.#partial, false);
    } catch (error) {
      await this.abort();
      throw folderErrorOf(failureOf(error, "sync the staging folder"), this.#given, this.#call);
    }
    if (signal?.aborted === true) {
      await this.abort();
      signal.throwIfAborted();
    }
    const targetExists = await rejectNonDirectoryTarget(this.#path, this.#given, this.#call).catch(
      async (error: unknown) => {
        await this.abort();
        throw error;
      },
    );
    await this.#switchIntoPlace(targetExists);
    try {
      await syncFolder(dirname(this.#path));
    } catch (error) {
      throw folderReplacedErrorOf(
        failureOf(error, "sync the parent folder"),
        this.#given,
        this.#call,
      );
    }
  }

  async #switchIntoPlace(targetExists: boolean): Promise<void> {
    if (!targetExists) {
      try {
        await rename(this.#partial, this.#path);
        this.#installed = true;
        return;
      } catch (error) {
        const code = codeOf(error);
        if (code !== "ENOTEMPTY" && code !== "EEXIST") {
          await this.abort();
          throw folderErrorOf(
            failureOf(error, "switch the staged folder into place"),
            this.#given,
            this.#call,
          );
        }
        await rejectNonDirectoryTarget(this.#path, this.#given, this.#call).catch(
          async (checkError: unknown) => {
            await this.abort();
            throw checkError;
          },
        );
      }
    }
    const oldPath = `${this.#partial}.old`;
    let movedOld = false;
    try {
      await rename(this.#path, oldPath);
      movedOld = true;
    } catch (error) {
      if (codeOf(error) !== "ENOENT") {
        await this.abort();
        throw folderErrorOf(
          failureOf(error, "move the previous folder aside"),
          this.#given,
          this.#call,
        );
      }
    }
    try {
      await rename(this.#partial, this.#path);
    } catch (error) {
      if (movedOld) {
        await rename(oldPath, this.#path).catch(() => undefined);
      }
      await this.abort();
      throw folderErrorOf(
        failureOf(error, "switch the staged folder into place"),
        this.#given,
        this.#call,
      );
    }
    // Publication succeeded: disarm cleanup immediately before removing old copy.
    this.#installed = true;
    if (movedOld) {
      await rm(oldPath, { recursive: true, force: true }).catch(() => undefined);
    }
  }

  /** Removes the staging folder before switch; idempotent and a no-op once installed. */
  async abort(): Promise<void> {
    if (this.#installed) {
      return;
    }
    if (this.#state.kind === "body") {
      const { handle } = this.#state;
      this.#state = { kind: "magic", buf: new Uint8Array(6), filled: 0 };
      await handle.close().catch(() => undefined);
    }
    await rm(this.#partial, { recursive: true, force: true }).catch(() => undefined);
  }
}

/** A failure the write found itself, before the OS gave one. */
function found(reason: string, osCode: string | null, message: string): Failure {
  return { reason, osCode, message, cause: undefined };
}

/** Sets or clears the hidden attribute of `path` on Windows, where a leading dot hides nothing. */
async function setHidden(path: string, hidden: boolean): Promise<void> {
  if (process.platform !== "win32") {
    return;
  }
  // Node offers no file attribute call: `attrib` is Windows' own.
  await new Promise<void>((settle, reject) => {
    execFile("attrib", [hidden ? "+h" : "-h", path], { windowsHide: true }, (error) => {
      if (error === null) {
        settle();
      } else {
        reject(error);
      }
    });
  });
}

/**
 * Syncs the folder at `folder`, so the rename survives a crash, where the OS
 * lets a folder be synced (ADR 0116). Propagates directory-open failures and
 * real `fsync` errors; ignores only documented unsupported-`fsync` codes
 * (`EINVAL`, `ENOTSUP`, `EOPNOTSUPP`, `ENOSYS`) on POSIX and is a documented
 * no-op on Windows.
 */
export async function syncFolder(folder: string): Promise<void> {
  if (process.platform === "win32") {
    return;
  }
  const handle = await open(folder, "r");
  try {
    await handle.sync();
  } catch (error) {
    if (!isUnsupportedDirSyncCode(codeOf(error))) {
      throw error;
    }
  } finally {
    await handle.close().catch(() => undefined);
  }
}

/**
 * A file being written to its path under ADR 0116's rule, from bytes that
 * arrive in parts: `write` each part, then `finish`, or `abort` to leave
 * the path as it was.
 */
export class FileSaving {
  readonly #given: string;
  readonly #path: string;
  readonly #partial: string;
  readonly #handle: FileHandle;
  readonly #call: string;
  #ended = false;
  #installed = false;

  private constructor(
    given: string,
    path: string,
    partial: string,
    handle: FileHandle,
    call: string,
  ) {
    this.#given = given;
    this.#path = path;
    this.#partial = partial;
    this.#handle = handle;
    this.#call = call;
  }

  /**
   * Starts the file for `path`, relative to the working directory or
   * absolute: its missing folders made, then its hidden temporary file
   * created beside it.
   *
   * @throws {PathNotWritableError} when the path cannot hold a file, such as a folder or a path through a file.
   * @throws {FileWriteFailedError} when its storage fails.
   */
  static async create(path: string, options: FileWriteOptions): Promise<FileSaving> {
    assertSavePath(path, options.call);
    const target = resolve(path);
    const name = basename(target);
    const folder = dirname(target);
    const fail = (failure: Failure): Error => errorOf(failure, path, options.call);
    if (name === "" || /[\\/]$/u.test(path)) {
      throw fail(found("invalid_filename", null, `\`${path}\` names no file`));
    }
    const existing = await stat(target).catch(() => undefined);
    if (existing?.isDirectory() === true) {
      throw fail(found("is_a_directory", unixCode("EISDIR"), `\`${path}\` is a folder`));
    }
    try {
      await mkdir(folder, { recursive: true });
    } catch (error) {
      if (codeOf(error) === "EEXIST") {
        throw fail({
          ...found(
            "not_a_directory",
            unixCode("ENOTDIR"),
            `a file is where the folder \`${folder}\` should be`,
          ),
          cause: error,
        });
      }
      throw fail(failureOf(error, "make its folder"));
    }
    const partial = join(folder, `.${name}.${randomBytes(6).toString("hex")}.partial`);
    let handle: FileHandle;
    try {
      handle = await open(partial, "wx");
    } catch (error) {
      throw fail(failureOf(error, "create the temporary file"));
    }
    const saving = new FileSaving(path, target, partial, handle, options.call);
    try {
      await setHidden(partial, true);
    } catch (error) {
      await saving.abort();
      throw fail(failureOf(error, "hide the temporary file"));
    }
    return saving;
  }

  /**
   * Writes `bytes` after those written before.
   *
   * @throws {FileWriteFailedError} when the storage fails, such as when it is full; the temporary file is removed.
   * @throws {PathNotWritableError} for a file too large for its filesystem; the temporary file is removed.
   */
  async write(bytes: Uint8Array): Promise<void> {
    try {
      let written = 0;
      while (written < bytes.byteLength) {
        const { bytesWritten } = await this.#handle.write(bytes, written);
        written += bytesWritten;
      }
    } catch (error) {
      await this.abort();
      throw errorOf(failureOf(error, "write the file"), this.#given, this.#call);
    }
  }

  /**
   * Syncs the file, then renames it over the path, and syncs its folder.
   *
   * @throws {FileWriteFailedError} or {PathNotWritableError} before replacement, leaving the path as it was; or nonretryable {FileWriteFailedError} with `replaced: true` and `durability: "uncertain"` if folder synchronization fails after replacement.
   */
  async finish(signal?: AbortSignal): Promise<void> {
    let doing = "sync the file";
    try {
      await this.#handle.sync();
      doing = "close the file";
      this.#ended = true;
      await this.#handle.close();
      doing = "show the file";
      await setHidden(this.#partial, false);
    } catch (error) {
      await this.abort();
      throw errorOf(failureOf(error, doing), this.#given, this.#call);
    }
    if (signal?.aborted === true) {
      await this.abort();
      signal.throwIfAborted();
    }
    try {
      await rename(this.#partial, this.#path);
    } catch (error) {
      await this.abort();
      throw errorOf(failureOf(error, "rename it over the path"), this.#given, this.#call);
    }
    this.#installed = true;
    try {
      await syncFolder(dirname(this.#path));
    } catch (error) {
      throw replacedErrorOf(failureOf(error, "sync the folder"), this.#given, this.#call);
    }
  }

  /** Removes the temporary file before replacement, leaving the path as it was; idempotent and a no-op once installed. */
  async abort(): Promise<void> {
    if (this.#installed) {
      return;
    }
    if (!this.#ended) {
      this.#ended = true;
      await this.#handle.close().catch(() => undefined);
    }
    await rm(this.#partial, { force: true }).catch(() => undefined);
  }
}

/** `name`, the OS's name of an error the write finds before the OS gives one, where the OS names it so. */
function unixCode(name: string): string | null {
  return process.platform === "win32" ? null : name;
}

/** Throws `signal`'s reason once it is aborted. */
function throwIfAborted(signal: AbortSignal | undefined): void {
  signal?.throwIfAborted();
}

/**
 * Writes `content` at `path` whole or not at all (ADR 0116): a relative
 * path resolves against the working directory, missing folders are made
 * and a file there is replaced. An aborted `signal`, as a deadline's,
 * rejects with its reason and leaves the path as it was.
 *
 * @throws {PathNotWritableError} when the path causes the failure.
 * @throws {FileWriteFailedError} when the storage does, with side `program`.
 */
export async function writeFileWhole(
  path: string,
  content: Uint8Array | AsyncIterable<Uint8Array>,
  options: FileWriteOptions,
): Promise<void> {
  throwIfAborted(options.signal);
  const saving = await FileSaving.create(path, options);
  try {
    if (content instanceof Uint8Array) {
      await saving.write(content);
    } else {
      for await (const part of content) {
        throwIfAborted(options.signal);
        await saving.write(part);
      }
    }
    throwIfAborted(options.signal);
  } catch (error) {
    await saving.abort();
    throw error;
  }
  await saving.finish(options.signal);
}

/** How many `$/chunk` notifications the saver lets the engine send ahead of the ones it has written. */
const CHUNKS_AHEAD = 16;

/** What a save call answers: whether the engine wrote the path itself. */
export interface Saved {
  readonly written: boolean;
}

/**
 * Decodes a base64 `$/chunk` payload into a `Uint8Array` in a single allocation
 * (`Buffer` is a `Uint8Array` subclass; avoids copying into a second `Uint8Array`).
 */
export function decodeBase64Chunk(data: string): Uint8Array {
  return Buffer.from(data, "base64");
}

/** One `$/chunk` notification's bytes, or none when the params are no chunk. */
function chunkOf(params: unknown): Uint8Array | undefined {
  if (typeof params !== "object" || params === null || !("data" in params)) {
    return undefined;
  }
  const { data } = params;
  return typeof data === "string" ? decodeBase64Chunk(data) : undefined;
}

/**
 * Makes `method`, a save call such as `download.save_as`, and leaves its
 * file at `path` whole or not at all (ADR 0116), whoever writes it. For an
 * Attached engine, the call carries the path, made absolute against the
 * working directory, and the engine may write it; a Daemon (local or remote),
 * or an engine that answers `written: false`, streams the bytes in `$/chunk`
 * notifications, `CHUNKS_AHEAD` credits ahead, and this writes them. A failure
 * or an aborted `signal` before replacement leaves the path as it was; a chunk
 * this cannot write cancels the call. If folder synchronization fails after
 * replacement, raises nonretryable `file_write_failed` with `replaced: true`
 * and `durability: "uncertain"`.
 *
 * @throws {PathNotWritableError} or {FileWriteFailedError} from the engine's write or this one's.
 */
export async function saveFile<Result extends Saved>(
  connection: ClientConnection,
  method: string,
  params: Readonly<Record<string, unknown>>,
  path: string,
  options: FileWriteOptions,
): Promise<Result> {
  return saveFileOver(connection, method, params, path, options);
}

/**
 * Makes `method`, a static-folder save call such as `static_export.save_as`,
 * and places the complete folder at `path` whole or not at all (ADR 0116).
 * Attached engines switch `path` directly; Daemons stream a `GFSE` bundle in
 * `$/chunk` notifications under `$/credit` for `FolderSaving` to unpack and
 * switch atomically.
 */
export async function saveFolder<Result extends Saved>(
  connection: ClientConnection,
  method: string,
  params: Readonly<Record<string, unknown>>,
  path: string,
  options: FileWriteOptions,
): Promise<Result> {
  return saveStreamOver(
    connection,
    method,
    params,
    path,
    options,
    assertFolderSavePath,
    (target, opts) => FolderSaving.create(target, opts),
  );
}

/**
 * Bounded-overhead FIFO ring buffer for incoming `$/chunk` payloads.
 * Under credit-paced streaming (up to `CHUNKS_AHEAD` chunks in flight),
 * its backing array stays fixed at `CHUNKS_AHEAD` slots with O(1) push/shift;
 * if an engine bursts past credits, it grows geometrically in FIFO order.
 */
export class ChunkQueue {
  private slots: (Uint8Array | undefined)[];
  private head = 0;
  private count = 0;

  constructor(initialCapacity: number = CHUNKS_AHEAD) {
    this.slots = Array.from<Uint8Array | undefined>({ length: Math.max(1, initialCapacity) });
  }

  get length(): number {
    return this.count;
  }

  get capacity(): number {
    return this.slots.length;
  }

  push(chunk: Uint8Array): void {
    if (this.count === this.slots.length) {
      const next = Array.from<Uint8Array | undefined>({ length: this.slots.length * 2 });
      for (let i = 0; i < this.count; i += 1) {
        next[i] = this.slots[(this.head + i) % this.slots.length];
      }
      this.slots = next;
      this.head = 0;
    }
    this.slots[(this.head + this.count) % this.slots.length] = chunk;
    this.count += 1;
  }

  shift(): Uint8Array | undefined {
    if (this.count === 0) {
      return undefined;
    }
    const item = this.slots[this.head];
    this.slots[this.head] = undefined;
    this.head = (this.head + 1) % this.slots.length;
    this.count -= 1;
    return item;
  }
}

interface StreamingSaveSink {
  write(bytes: Uint8Array): Promise<void>;
  finish(signal?: AbortSignal): Promise<void>;
  abort(): Promise<void>;
}

/** Internal file-saving helper accepting the narrow `RunCopyConnection` interface. */
export async function saveFileOver<Result extends Saved>(
  connection: RunCopyConnection,
  method: string,
  params: Readonly<Record<string, unknown>>,
  path: string,
  options: FileWriteOptions,
): Promise<Result> {
  return saveStreamOver(connection, method, params, path, options, assertSavePath, (target, opts) =>
    FileSaving.create(target, opts),
  );
}

/** Shared `$/chunk` + `$/credit` save driver for both file and folder saves. */
async function saveStreamOver<Result extends Saved>(
  connection: RunCopyConnection,
  method: string,
  params: Readonly<Record<string, unknown>>,
  path: string,
  options: FileWriteOptions,
  assertTargetPath: (path: string, call: string) => void,
  createSink: (path: string, options: FileWriteOptions) => Promise<StreamingSaveSink>,
): Promise<Result> {
  throwIfAborted(options.signal);
  assertTargetPath(path, options.call);
  const local = connection.engine().kind === "attached";
  const parts = new ChunkQueue(CHUNKS_AHEAD);
  let failed: unknown;
  let saving: StreamingSaveSink | undefined;
  let draining: Promise<void> | undefined;
  // A failed write stops the call, which the engine would otherwise wait on for credits.
  const stop = new AbortController();
  // Writes the chunks in order, one after the other; each written lets the engine send one more.
  const drain = async (): Promise<void> => {
    for (let next = parts.shift(); next !== undefined; next = parts.shift()) {
      if (failed !== undefined) {
        continue;
      }
      try {
        saving ??= await createSink(path, options);
        await saving.write(next);
        stream.grant(1);
      } catch (error) {
        failed = error;
        stop.abort(error);
      }
    }
    draining = undefined;
  };
  const stream = connection.stream(method, local ? { ...params, path: resolve(path) } : params, {
    signal:
      options.signal === undefined ? stop.signal : AbortSignal.any([options.signal, stop.signal]),
    notified: (notification, chunk) => {
      const bytes = notification === "$/chunk" ? chunkOf(chunk) : undefined;
      if (bytes !== undefined) {
        parts.push(bytes);
        draining ??= drain();
      }
    },
  });
  stream.grant(CHUNKS_AHEAD);
  let result: Result;
  try {
    // Engine answers are not validated beyond `hello`'s protocol version (STYLE.md).
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the save call's result is the operation's, which carries `written`.
    result = (await stream.result) as Result;
    await draining;
    if (failed !== undefined) {
      throw failed;
    }
    if (result.written) {
      await saving?.abort();
      return result;
    }
    throwIfAborted(options.signal);
    saving ??= await createSink(path, options);
  } catch (error) {
    await draining;
    await saving?.abort();
    throw error;
  }
  await saving.finish(options.signal);
  return result;
}
