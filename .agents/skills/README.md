# Vendored skills

Third-party agent skills referenced from the Stack skills sections of [`AGENTS.md`](../../AGENTS.md) and nested `AGENTS.md` files (such as [`adapters/AGENTS.md`](../../adapters/AGENTS.md) for `ai-sdk`), copied unchanged at the commits below so every agent and contributor reads the same version. The ADRs, `STYLE.md` and `TESTING.md` win wherever a skill disagrees. Codex reads this folder; Claude Code reads the same skills through the links in `.claude/skills/`. A personal skill with the same name takes precedence on that machine.

| Skill | Language | Source | Commit | License |
|---|---|---|---|---|
| `rust-stable` | Rust (ownership, lifetimes, traits, generics, Edition 2024) | [`rust-stable/SKILL.md`](rust-stable/SKILL.md) | `75ec1f5` | Apache-2.0 |
| `rust-testing` | Rust (unit, integration, process/daemon, IPC, and async testing) | [`rust-testing/SKILL.md`](rust-testing/SKILL.md) | `75ec1f5` | Apache-2.0 |
| `rust-unsafe-ffi` | Rust (`unsafe`, raw pointers, memory layout, C/ObjC FFI) | [`rust-unsafe-ffi/SKILL.md`](rust-unsafe-ffi/SKILL.md) | `75ec1f5` | Apache-2.0 |
| `typescript-best-practices` | TypeScript | [michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude/tree/046341e3aaf2405083973a37f860d0d2ea98e18a/plugins/pstack/skills/typescript-best-practices) | `046341e` | MIT |
| `principle-type-system-discipline` | Any typed code: Rust, TypeScript, Python (also named by `typescript-best-practices`) | [michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude/tree/046341e3aaf2405083973a37f860d0d2ea98e18a/plugins/pstack/skills/principle-type-system-discipline) | `046341e` | MIT |
| `principle-boundary-discipline` | TypeScript (named by the two above) | [michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude/tree/046341e3aaf2405083973a37f860d0d2ea98e18a/plugins/pstack/skills/principle-boundary-discipline) | `046341e` | MIT |
| `principle-encode-lessons-in-structure` | TypeScript (named by `principle-type-system-discipline`) | [michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude/tree/046341e3aaf2405083973a37f860d0d2ea98e18a/plugins/pstack/skills/principle-encode-lessons-in-structure) | `046341e` | MIT |
| `ai-sdk` | TypeScript (Vercel AI SDK adapters: `adapters/*/ai-sdk`, `adapters/*/mastra`) | [`ai-sdk/SKILL.md`](ai-sdk/SKILL.md) | `75ec1f5` | — |
| `ruff` | Python | [astral-sh/claude-code-plugins](https://github.com/astral-sh/claude-code-plugins/tree/f3ce88a7ba830f53afd6d944c1d0278ed318e142/plugins/astral/skills/ruff) | `f3ce88a` | MIT or Apache-2.0 |
| `uv` | Python | [astral-sh/claude-code-plugins](https://github.com/astral-sh/claude-code-plugins/tree/f3ce88a7ba830f53afd6d944c1d0278ed318e142/plugins/astral/skills/uv) | `f3ce88a` | MIT or Apache-2.0 |

Left out:

- **Astral's `ty` skill:** Goodfetch type-checks Python with pyright and mypy.

To update a skill, copy its folder again from a newer commit, update its row, and check the diff against `STYLE.md`.

## Repository skills

First-party skills maintained in this repository and linked from `.claude/skills/`:

| Skill | Scope | Reference |
|---|---|---|
| `quiet-benchmarking` | Exclusive host lock, `strict-exclusive` vs `dev-isolated` execution classes, quiet-host checks, and fail-closed diagnostics | [`docs/testing/benchmarking-host-contract.md`](../../docs/testing/benchmarking-host-contract.md) |
| `antibot-watch` | Manual (`disable-model-invocation: true`) watch cycle polling live anti-bot/web-access feeds, diffing Goodfetch pins/code/ADRs, and logging freshness in `CHANGELOG.md` | Private `goodfetch/research`: `anti-bot-and-web-access/wiki/SOURCES.md` (local default `../research-private/anti-bot-and-web-access/wiki`, overridable via `GOODFETCH_ANTIBOT_WIKI`) |
