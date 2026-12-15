# @goodfetch/collie-client

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This is the TypeScript Collie client package, which both Products' SDKs share (ADR 0095). It has no executable.

A program installs a Product's package (`@goodfetch/collie` or `@goodfetch/foxhound`). Only a library serving both Products installs `@goodfetch/collie-client` directly.

```sh
npm install @goodfetch/collie-client
```

```ts
import type { Connection } from "@goodfetch/collie-client";
import { Collie } from "@goodfetch/collie";

async function finishRun(connection: Connection) {
  const run = await connection.start();
  return run.finish();
}

const collie = await Collie.connect();
await finishRun(collie);
await collie.close();
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

- `.`: what a program holds: `Run`, `Session`, `Page` and `Locator`, whose members `xtask codegen` writes from the catalog, each in the form its kind gives it (ADR 0099), the `Connection` interface `Collie` and `Foxhound` implement, `EngineInfo`, `ConnectOptions` and `ConnectOverOptions`, the error classes (`GoodfetchError`, the seven group classes and one per Collie Error code, each with `code`, `group`, `retryable`, `fix` and `details`) and the Run's types.
- `./runtime`: what each Product's package builds its Connection on, never for programs: `openEngine` and `openOver` (a Product's `connect()` and `connectOver`) and `locateEngine`, each given what tells the Product's package from the other's (the Product `hello` names, its executable, its one engine-path variable and its platform packages), the `ClientConnection` type they answer, `holdInRealm`, `COLLIE_ENGINE_PATH_VARIABLE`, `COLLIE_EXECUTABLE` and `PRODUCT_VERSION`. Behind them, inside the package: the engine choice (`engine-choice.ts`: `auto`, `attached`, `daemon` or a remote Daemon's `{ url, token }`, the Daemon's runtime file and the bytes to it), whether the Client's executable would be its major's pick, which a refusal's `fix` follows (`installed-executables.ts`, reading the list of installed executables in Goodfetch home), `AttachedEngine` (the engine's process, its stderr piped and kept) and `ClientConnection`'s work (`hello`, request correlation, FIFO queueing under `hello`'s `max_calls_in_flight` cap with dispatch-time deadline checks, remaining explicit-timeout subtraction floored at `1 ms` and preserved on permitted resends, resolved `hello.timeouts` queue bounds, `$/cancel` on an aborted call, `closed`, `engine_exited`, also for a write the engine's side rejected, `engine_output_invalid` for a line that is not JSON-RPC, and local `connection_overloaded` refusals past its bounds on pending calls and queued write bytes, distinct from the engine's `too_many_calls`, which is never auto-retried).
- `./generated`: the layer `xtask codegen` writes from Collie's catalog, with the Connection's messages, `PROTOCOL_VERSION` and `PRODUCT_VERSION`, the workspace's version; never edited by hand. Its `handles.ts` holds the members of `Run`, `Session`, `Page` and `Locator`, each in the form its operation's kind gives it (ADR 0099). It re-exports what its methods and classes build on, which is hand-written beside it: `Caller` and `CallOptions` (`caller.ts`) and `GoodfetchError` (`goodfetch-error.ts`); its handles reach the engine through `HandleHost` (`handle.ts`).

Engine answers are not validated beyond `hello`'s protocol version (STYLE.md). Each module imports its siblings with `.ts`, so Node runs the source as it is.

## Settings

Each value that opens a scope takes one `settings` option (ADR 0083): starting a Run takes `RunSettings`, opening a Session `SessionSettings` and opening a page `PageSettings`; `Settings`, the connection's, is generated for `connect()`, which does not take it yet. `generated/settings.ts` writes them from the catalog's settings and the scopes each is set at, nesting each dotted key by its camelCase segments, as `{ filterLists: { firstPartyScripts: true } }`, so a misspelled key, one outside its scope or a wrong value fails to compile. A key left out inherits, `null` clears a setting that can be cleared, and a value sets it. The types need `exactOptionalPropertyTypes`, which the workspace's `tsconfig.base.json` sets: without it, `undefined` would pass as a value. The hand-written `settings.ts` sends them by the wire's `snake_case` segments and checks no value the engine owns; the Collie package's `tests/settings.test-d.ts` holds what `tsc` must refuse.

## Schemas

A program types data with a schema in its own types (ADR 0082): any schema that implements both Standard Schema and Standard JSON Schema, or a JSON Schema written by hand (`JSONSchema`), whose values are `JSONValue` and `JSONObject`. `SchemaInput<S>` is what a program sends under `S` and `SchemaOutput<S>` what it receives, built by the schema's own parse. The interfaces' types are copied from `@standard-schema/spec` 1.1.0, so the package depends on no schema library. Only JSON crosses: a value that is not JSON fails from the call that sent it with `value_invalid`, naming its path as a JSON Pointer.

Supported ranges, each tested at its floor:

| Library | Versions |
|---|---|
| Zod | 4.2 and later 4.x |
| ArkType | 2.1.28 and later 2.x |
| Valibot | 1.2 and later 1.x, through `toStandardJsonSchema` of `@valibot/to-json-schema` 1.5 and later |
