# Testing fixture

## Quality register

<!-- xtask codegen: begin, Quality register tables from ci/quality-register.toml (ADR 0140). Never edit by hand; run `xtask codegen`. -->

### Enforced

Limits that fail the merge gate. Generated from [`ci/quality-register.toml`](ci/quality-register.toml) by `xtask codegen`.

| Dimension | Rule | Checked by | Runs at |
|---|---|---|---|
| Fixture check | 0 errors | `just lint` | merge gate |

#### Counted work

Blocking internal invariants (`tier = "enforced"`). Historical per-row measurement notes live in [ADR 0140](docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md).

| Row | Path | Family | Scaling | Runs at | Contract | Today | Direction | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|---|
| `F1.parses` | F1 | B1 | `marginal_slope` | `counts_fast` | ≤ 1 | 1 | must not grow | 0 | — |

### Measured, not yet enforced

Ratcheted and trend rows (`tier = "telemetry"`) tracked pre-`0.1.0`.

| Row | Path | Family | Scaling | Runs at | Contract | Today | Direction | Tolerance | Exception |
|---|---|---|---|---|---|---|---|---|---|

### Exceptions

Dated gaps between today's code and ADR 0140 contracts. Each expires automatically unless removed or extended by the owner.

| ID | Rule | Path | Reason | Owner | Expires | Removed by |
|---|---|---|---|---|---|---|

<!-- xtask codegen: end -->
