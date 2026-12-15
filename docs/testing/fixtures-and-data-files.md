## Fixtures and data files

- **Fixtures live in a `fixtures/` folder beside the tests that read them.** Data several languages read lives once, in `test-support/fixtures/`.
- **A test copies a fixture into its temporary folder before changing it.**
- **A fixture is data, never code the repository runs or lints:** Vitest, Playwright, pytest, ruff, pyright and mypy skip every `fixtures/` folder, so a fixture workspace may hold tests and settings that break the rules on purpose.
- **No fixture file exceeds 256 KiB.** Larger or repetitive data is generated from a seed, by the Proving ground or a generator in test support. No Git LFS. [ADR 0062](../adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md) permits up to 1 MiB for an unmodified JavaScript detector in `proving-ground/pages/access/detectors/vendor/` whose exact filename and SHA-256 are pinned together in the adjacent `third-party.toml`.
- **A generated fixture or a recorded exchange has a `<name>.source.toml` file beside it,** naming the generator or recording job, its version, the seed or recording date, and the command that regenerates it. Secrets are redacted from recordings.
  _Why:_ a fixture nobody can regenerate becomes untouchable.
