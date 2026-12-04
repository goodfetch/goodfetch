---
title: Benchmarks
description: Published benchmark results and comparison reports for Goodfetch Collie and Goodfetch Foxhound.
---

# Benchmarks

Goodfetch publishes benchmark results and comparison reports for [Goodfetch Collie](collie/index.md) and [Goodfetch Foxhound](foxhound/index.md) on the Proving ground (ADR 0025). Every published run is shown whole — losses and inconclusive verdicts included — with raw rates paired alongside verified and false-success counts, and raw data, redacted traces, and Callgrind outputs attached as GitHub Release assets linked by SHA-256 digest (ADR 0032).

## Published results and comparison reports

No benchmark results or comparison reports are published yet. The first report publishes after the repository is public and the 14-day maintainer review window closes.

## Reproducing a run

The Proving ground is published as source and as a standalone release binary with its deterministic seed so any evaluator or competitor maintainer can repeat a run locally without the full repository. Every published comparison report prints its exact rerun command and machine specification.

## How to send a correction

Competitor configurations are announced on each competitor's repository and held for 14 days for maintainers' review before figures appear. If you maintain a compared tool or spot a configuration or harness error after publication, [open an issue or pull request](https://github.com/goodfetch/goodfetch/issues/new) referencing the report's version or commit and the tool's documented configuration. Documented corrections requested by a competitor's maintainer are applied and published as a dated harness correction without starting a new 14-day hold.
