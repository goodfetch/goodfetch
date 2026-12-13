//! Deterministic benchmark scenarios for `goodfetch-schedule` (ADR 0071):
//! cron expression parsing, human description generation, and upcoming UTC
//! occurrence calculation.

use goodfetch_schedule::fuzz_cron_expression;

const CRON_CORPUS: [&str; 10] = [
    "0 9 * * 1-5",
    "*/15 * * * *",
    "30 2 1,15 * *",
    "0 0 * * 0",
    "5 4 * * 1",
    "0 */6 * * *",
    "15 10 * * 1,3,5",
    "0 12 1 1 *",
    "not a valid cron",
    "99 99 99 99 99",
];

pub(crate) fn evaluate_cron_expressions(repeats: usize) -> usize {
    let mut processed = 0usize;
    for idx in 0..repeats {
        let expr = CRON_CORPUS[idx % CRON_CORPUS.len()];
        fuzz_cron_expression(expr.as_bytes());
        processed += expr.len();
    }
    assert!(processed > 0, "corpus must evaluate cron expressions");
    processed
}
