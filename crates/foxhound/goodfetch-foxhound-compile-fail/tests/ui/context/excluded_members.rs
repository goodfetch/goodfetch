// CrawlContext intentionally omits `log`, `session`, `send_request`,
// selector APIs and `extend_timeout` (ADR 0093; story:11-1032).
use goodfetch_foxhound::{CrawlContext, blocking};

fn check_async(ctx: CrawlContext<()>) {
    let _ = ctx.log("hello");
    let _ = ctx.session();
    let _ = ctx.send_request("https://shop.test/");
    let _ = ctx.locator("h1");
    let _ = ctx.extend_timeout();
}

fn check_blocking(ctx: blocking::CrawlContext<()>) {
    let _ = ctx.log("hello");
    let _ = ctx.session();
    let _ = ctx.send_request("https://shop.test/");
    let _ = ctx.locator("h1");
    let _ = ctx.extend_timeout();
}

fn main() {
    let _ = (check_async, check_blocking);
}
