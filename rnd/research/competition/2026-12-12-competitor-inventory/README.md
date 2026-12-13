# Compared tools · 12 December 2026

The one owner ticket (`owner-review.md`) collects the open product decisions. Use this review as proposed evidence for [ADR 0037](../../../../docs/adr/0037-v1-scope-matrix.md) and [line preparation](../../../../docs/agents/rollout-order.md#L43). The prior inventory contained 22 tools. Q17 supplies the 23rd. Pin December readings with the actual publication, tag or commit date in each report. Refresh the interval if a later release intervenes before a Feature cut.

| Review | References | Open questions |
|---|---|---|
| [Crawling](crawlers.md) | Spider, Scrapy, Crawlee JavaScript, Crawlee Python, Firecrawl, Colly, crawlee-rs, PageSift, OpenSpider, crw, crawlberg | C1–13. Share B10 for provider-side search restrictions. |
| [Browsing](browser.md) | Playwright, Puppeteer, chromiumoxide, Stagehand, browser-use, agent-browser | B1–10. Keep Stagehand server, SDK and CLI revisions distinct. |
| [Agents, monitoring and sources](sources.md) | Crawl4AI, Scrapling, ScrapeGraphAI, Skyvern, changedetection.io | S1–17. S11–17 are earlier or undated capabilities. |
| [Webclaw](webclaw.md) | Webclaw | W1–3. Initial pin and reconciliation of tables, similar elements and 29 named extractors. |

The baseline count (`scope.md`) is 360 parity rows, 158 decided, 162 awaiting specification and 40 excluded. Five Stagehand v3 entries and 24 pains are counted separately. Correct the stale 358 and 156 totals before adding rows. The 43 questions include extensions of existing rows and limits on existing mandates. Adding 43 to the total would double count. Attach an existing row wherever its outcome already suffices. Keep dated decisions intact. A new exclusion requires a PR with the owner's words and a link.

This is source and documentation research. A tag, a package, an image, a hosted service and a benchmark revision can differ. The evidence does not establish effective hosted access, deployed behavior, permission to send data, or comparative performance. No service needs to be purchased. Each detailed review names the limitations and the evidence it relied on. Keep the saved evidence directories local.
