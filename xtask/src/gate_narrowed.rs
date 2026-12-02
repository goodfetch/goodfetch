//! Guard-v2-verified zero-step narrowed gate inputs (`R4`, spec `#4342` / `#4347`).
//!
//! Each path listed here is a gate input under `ci/` that zero gate steps
//! across `All`, `T2`, `Quick`, `Preflight`, `Docs`, and `BOOTSTRAP_RECIPES`
//! reach, with no mapped workspace member, as verified by Guard v2 in
//! `gate::tests`. Because both `gate::plan` and `affected::selection` consult
//! this single canonical list, edits touching only these paths (when no test
//! has a literal-reader hit on them) invalidate zero reusable gate steps and
//! route to `gate=quick` rather than `gate=full` or `gate=docs`.

/// Gate-input paths verified by Guard v2 to be reached by zero gate steps and
/// zero bootstrap recipes, with no mapped workspace member.
pub(crate) const ZERO_STEP_NARROWED: [&str; 19] = [
    "ci/just/dev.just",
    "ci/just/release.just",
    "ci/coverage.sh",
    "ci/mutants.sh",
    "ci/mutants-typescript.sh",
    "ci/asan.sh",
    "ci/gate-backstop.sh",
    "ci/gate-backstop.state",
    "ci/t3-run.sh",
    "ci/t3-debt.sh",
    "ci/merge-cap.sh",
    "ci/backstop-green.sh",
    "ci/quick.sh",
    "ci/results/daily-ingest.sh",
    "ci/results/ingest.sh",
    "ci/results/push.sh",
    "ci/stop-format.sh",
    "ci/v8-corruption.sh",
    "ci/junit-summary.sh",
];

/// Returns the matching [`ZERO_STEP_NARROWED`] entry if `path` equals it or
/// lies inside it.
pub(crate) fn matching_zero_step(path: &str) -> Option<&'static str> {
    let path = path.trim_end_matches('/');
    ZERO_STEP_NARROWED.iter().copied().find(|entry| {
        let entry = entry.trim_end_matches('/');
        path == entry
            || path
                .strip_prefix(entry)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Whether `path` falls under a Guard-v2-verified zero-step narrowed entry.
pub(crate) fn is_zero_step(path: &str) -> bool {
    matching_zero_step(path).is_some()
}
