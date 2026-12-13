# Existing code: one pass of ddslop and deslop-please

25 November 2026, on the tree of pull request 3784 (`spec/3772`, head `8d37c6f0d`).

## Result

The two tools gave 2,071 findings (ddslop 1,687, deslop-please 384). Readers checked 633 of them against the code and kept 52 as worth a change, which come down to about 38 separate fixes. None is a product bug today; each is a rule written in two places, a value typed twice, or code nothing uses. Neither tool is worth running as a gate.

| Tool, part read | Read | Worth a change | Share |
|---|---|---|---|
| ddslop, copies of code (all exact and block copies, 20 each of the two looser kinds) | 111 | 11 | 10 % |
| ddslop, constants and types (all) | 134 | 15 | 11 % |
| ddslop, structure (all but `too-public`, 20 of it) | 96 | 12 | 13 % |
| deslop-please, `field-leak` (all) | 280 | 12, in 7 items | 4 % |
| deslop-please, `module-cycle` (all, read earlier) | 12 | 2 | 17 % |

How the tools were run:

- **ddslop 1.11.1:** whole tree, 1,687 candidates in 12 seconds. 715 are in production code; the rest are tests, generated code, the conformance and test-support crates, benches, and the two Rust SDK façades that mirror each other by contract.
- **deslop-please 0.1.4:** the run of the same day, 384 findings. Its four other lints had given one real finding in 59 read and were left out.

Not read: 111 `renamed-clone`, 82 `near-miss` and 181 `too-public` candidates. Their samples gave 0 of 20, 1 of 20 and 0 of 20, so the rest would hold perhaps four more real ones.

## What is worth changing

Each line is one fix. The notes named at the end hold every location and the reason.

### One rule with two owners (highest value)

- **Proxy route chosen twice.** `proxy/transport.rs` re-implements the choice `SessionProxy` owns (relay first, else the proxy with the Session's credentials). If the rule changes, the fetch tiers and the browser route differently.
- **Settings precedence.** `Values::applied` and `others` are read raw in `config.rs`, `resolve.rs`, `scopes.rs` and `files.rs`; two places re-implement which map wins.
- **Request ids.** The Collie client's `Calls::next_id` is incremented in `rpc.rs` and in `rpc/again.rs`.
- **Filter lists.** The choice of which lists run is written in `cosmetic.rs` and in `matching.rs`.
- **Journal rows.** `effect.rs` compares a row's state with the literals `"done"` and `"uncertain"` instead of asking the row.
- **Code generator.** "The layer's own definitions win over Collie's" is written three times, twice only in the TypeScript generator, so the generated languages could disagree.
- **Owner-only Unix socket** set up twice (`transport.rs`, `transport/wake.rs`).
- **Windows Job Object** created in duplicated `unsafe` code (`attached/parent.rs`, `children.rs`). Only the Windows cells can catch a mistake here.
- **Audit rows** read by column index in four places of `audit.rs`.
- **`unwritten`**, the error of a failed Run-state write, is identical in `effect.rs` and `key_value_store.rs`.
- **Settings file edit:** `settings/files.rs` inlines its own `set_top` rule inside `rewrite`.

### One value typed in several places

- **Two ADR 0053 durations** (`RECOVERY`, 10 s, and `RECLAIM_CHECK`, 30 s) are defined in the page crate and again in the engine or the frontier. The ADR says they move together.
- **`"timeout.connect"` and `"_meta"`** are retyped in the TypeScript client. Nothing type-checks the key, so a drifted spelling is silently ignored.
- **`"person_only"` and `"experimental"`** are retyped as strings in `xtask`. A rename in the protocol would make codegen offer person-only operations in the SDKs, or report false breaking changes.
- **`"goodfetch::client"`** is typed inline in 28 tracing calls of the Collie client, beside the constant ADR 0078 documents.
- **`"foxhound-cli"`** (ADR 0094's surface name) is spelled in the protocol twice, and in test support and `xtask`.
- **In `xtask` only:** the bundle and catalog paths, the three test-listing file names, the `"(crate)"` and deprecated markers.

### Copies inside `xtask` and the SDKs

- The walk over a schema's `$defs`, and the standalone schema built from it: twice.
- rustc's rule for which file a `mod x;` names: three times.
- The stdio client that drives an Attached engine: in `compare/foxhound.rs` and `rss/crawl.rs`.
- `isRecord` is copied in `errors.ts` and `stream.ts` while `framing.ts` exports it.
- `counts` parses its `FAMILY=PATH` values three times and drops a malformed one silently.

### Code nothing uses, and four small clean-ups

- **Dead:** `manifestWithEngine` and `browserRuntime` (left by the Console's removal), `productContract` with its helper types, the protocol's `PRESET_KEYS`.
- **Pass-through:** `affected::source_files`, a function body in the fetch tier's `lib.rs` (against `STYLE.md`), `ErrorCode::new` beside `of`, the frontier's `admit_reached` beside `reach`.

### Parameters that travel together

- **Politeness takes:** `(key, holder, rule, now, in_turn)` crosses about ten signatures; one commit had to add `in_turn` to twelve at once.
- **Attempts:** `(connection, id, lease_epoch)` and `(connection, ended_at, changed)` cross sixteen or more signatures in the crawl crate; one commit added `changed` to eight at once.

### Import cycles (from the earlier read)

- The Collie client's generated code imports `blocking`, which its module rules do not allow: issue 3778.
- One more, described in the probe's notes.

## What the tools got wrong

- **deslop-please `field-leak`: 146 of 280 false.** It counts any access outside a struct's `impl` block as outside the struct, including the struct's own module.
- **ddslop `too-public`: 0 of 20.** The items are the published protocol crate's constants, or `pub` items of a crate nothing else links.
- **ddslop `single-impl-trait`: 0 of 18.** 16 are seams with a test double or interfaces an ADR names.
- **ddslop `duplicate-type`: 0 of 35.** Where those types drift, the build or serde fails loudly.
- **Equal by coincidence:** 30 of the 134 constants (two unrelated limits that are both 1,024).

## Reading the result

- The useful findings are in four ddslop kinds (`exact-clone`, `block-clone`, `duplicate-constant`, `inlined-constant`) and in the few `field-leak` items where a rule is re-implemented outside its struct.
- The copy check added by pull request 3784 already blocks new `exact-clone` and `block-clone` cases of 15 lines or more. Nothing blocks a retyped constant; that is the one kind where a second check could pay, and ddslop's `inlined-constant` was 8 real of 51, too noisy to gate on.
- A run like this is worth repeating before a release, not on every change.

## Notes

Archived companion research notes for "Existing code slop pass": `ddslop-clones.md`, `ddslop-constants-types.md`, `ddslop-structure.md`, `field-leak-1.md`, `field-leak-2.md`. Each has its counts, every real item with its locations, fix and risk, and one line for every other finding. The `module-cycle` read is in the archived note `deslop_please_probe.md` (companion to `2026-11-25-maintainable-agent-code.md`).

Six real items were re-checked by hand against the code and hold: `isRecord`, `PRESET_KEYS`, `manifestWithEngine`, `unwritten`, `next_id`, and the two durations.
