# Architecture Decision Records

This directory holds Goodfetch's Architecture Decision Records (ADRs) for both Products, Collie and Foxhound.

## Status header

Every ADR carries a canonical `Status:` line immediately below its `# Title`:

- `Status: Accepted` — active decision with no subsequent amendments.
- `Status: Amended` — active decision modified or extended by inline dated amendments, owner notes, or later ADRs.
- `Status: Superseded by ADR XXXX` — retired decision replaced in full by ADR `XXXX` and kept for historical record.

## Numbering and the `0037` pair

ADRs use a four-digit zero-padded sequence (`0001`–`0150`; the next free ADR number is `0151`).

Two files intentionally share the `0037-` prefix:

- [`0037-v1-scope-parity-and-pain-coverage.md`](0037-v1-scope-parity-and-pain-coverage.md) — **ADR 0037** itself (V1 scope parity, pain coverage, and `/to-spec` ordering).
- [`0037-v1-scope-matrix.md`](0037-v1-scope-matrix.md) — **ADR 0037's companion capability matrix**, not a second ADR. Its path (`docs/adr/0037-v1-scope-matrix.md`) is pinned in `xtask/src/features/files.rs` (`MATRIX`) and read by `xtask codegen` and `xtask features check`.

## Research archive references

Historical `rnd/research/` evidence files moved out of this public repository into the private `goodfetch/research` repository on 2026-12-13 ([#4594](https://github.com/goodfetch/goodfetch/issues/4594)). ADRs cite those files as plain archive references (`` `goodfetch/research`: `rnd/research/...` ``) rather than relative Markdown links so repository link checks stay green while preserving exact provenance.
