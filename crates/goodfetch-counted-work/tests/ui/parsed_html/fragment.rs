// Callers outside `goodfetch-counted-work` cannot construct `ParsedHtml`
// through `ParsedHtml::fragment` (ADR 0138).
use goodfetch_counted_work::ParsedHtml;

fn main() {
    let _ = ParsedHtml::fragment("<p>uncounted</p>");
}
