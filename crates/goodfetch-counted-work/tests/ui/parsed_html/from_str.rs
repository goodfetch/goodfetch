// Callers outside `goodfetch-counted-work` cannot construct `ParsedHtml`
// from `&str` via `From` (ADR 0138).
use goodfetch_counted_work::ParsedHtml;

fn main() {
    let _ = ParsedHtml::from("<p>uncounted</p>");
}
