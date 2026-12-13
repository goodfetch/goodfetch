# BotID deployment (`proving-ground/deploy/botid/`)

Applies on top of the repository root [`AGENTS.md`](../../../AGENTS.md). Where a skill differs from Goodfetch's ADRs, `STYLE.md`, or `TESTING.md`, repository rules win.

## Stack skills

- When editing Vercel deployment config (`vercel.json`) or edge handlers (`api/`), load your host's Vercel skills (`deploy-to-vercel`, `vercel-cli-with-tokens`, `vercel-optimize`) when installed.
