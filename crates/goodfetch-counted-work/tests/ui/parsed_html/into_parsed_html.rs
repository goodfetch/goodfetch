// Callers outside `goodfetch-counted-work` cannot construct `ParsedHtml`
// from text via `.into()` (ADR 0138).
use goodfetch_counted_work::ParsedHtml;

fn main() {
    let _: ParsedHtml = "<p>uncounted</p>".into();
}
