---
title: Testing
description: Test a program offline with Goodfetch Collie's testing kit and a Response recording, in your own test runner.
products: [collie]
---

# Testing

This guide is for a person testing a program written against Goodfetch Collie's SDK API without reaching live sites.

## Response recordings, not the Response cache

A test uses a Response recording and never the Response cache, whose `replay` mode stays the development loop (ADRs 0046, 0105).

- A **Response recording** is a WARC file committed with the test suite and passed to `start({ recording: { mode: "replay", path } })`. Every request the Run sends to a site is answered from the recording; a missing request is refused with `response_not_recorded` and never reaches the network.
- Replaying a recording preserves the original observation context on localized `date` and `date_time` Value transforms: `value_transforms[].anchor` records the entry's original `WARC-Date` (or HTTP `Date`) instead of the replay wall clock, and stays absent when the recording has no timestamp or when an invariant machine value (`<time datetime>`, `<data value>`, `content`) was read. Commit time and Response cache origin never fabricate missing observation evidence.
- The **Response cache** (`cache.mode: "replay"`) is per user, partitioned, expiring, and fetches on a miss, so it stays for local development rather than deterministic tests.
- `TestEngine` replays an empty recording for every Run that names none, isolates its temporary home and environment, reads no project file unless named, and reaches only hosts that `network.resolve` maps to loopback.

## What is not in the SDK API

`page.clock`, `routeFromHAR`, `routeWebSocket` and `toHaveScreenshot` are not in the SDK API:

- **`page.clock`:** a replayed page's clock and randomness are already fixed from its recording. Use `addInitScript` when a page needs custom script setup.
- **`routeFromHAR`:** a Response recording covers every page, popup, tier and `robots.txt` of a Run. Use `route.fulfill` to mock a single response.
- **`routeWebSocket`:** use `websocket` events to observe sockets; a WebSocket a replayed page opens is reported as a recorded miss.
- **`toHaveScreenshot`:** `screenshot()` returns image bytes for your test runner's own visual matcher.

## Your own test runner

The testing kit needs no runner plugin: its handles close with `await using`, `async with`, `with`, or `close()`, so Vitest, Jest, `node:test`, pytest, `unittest`, and `cargo test` run it directly.

### Pytest fixture

Python's `TestEngine` carries `__test__ = False` so pytest never collects it. Sharing a started engine across tests takes a three-line pytest fixture:

```python
from collections.abc import Iterator

import pytest
from goodfetch_collie.testing import TestEngine


@pytest.fixture
def engine() -> Iterator[TestEngine]:
    with TestEngine.start() as test_engine:
        yield test_engine


def test_starts_offline_engine(engine: TestEngine) -> None:
    run = engine.connection.start()
    run.finish()
```

### Aliasing a runner's `expect`

In Collie, `expect` is the Success check (whose failure is `success_check_failed`), never the test runner's assertion helper. When a test runner also exports `expect`, alias the runner's `expect` on import so both stay clear:

```ts
import { expect as assertThat, test } from "vitest";
import { TestEngine } from "@goodfetch/collie/testing";

test("starts an offline test engine", async () => {
  await using engine = await TestEngine.start();
  const run = await engine.connection.start();
  const report = await run.finish();
  assertThat(report.lifecycle).toBe("finished");
});
```

### Replaying localized fields

When replaying a recorded page under any wall clock, `page.read` and committed Record `provenance.value_transforms` keep the entry's original observation timestamp as `anchor` on localized `date` and `date_time` transforms (and omit `anchor` for invariant machine values or recordings without a timestamp):

```ts
await using engine = await TestEngine.start();
const run = await engine.connection.start({
  recording: { mode: "replay", path: "./fixtures/article.warc" },
});
const session = await run.newSession();
const page = await session.newPage();
await page.goto("https://shop.test/item");
const read = await page.read({
  published: {
    locator: { kind: "css", selector: ".published" },
    transform: { kind: "date", locale: "de-DE" },
  },
});
// read.value_transforms[0] carries { locale: "de-DE", anchor: "<WARC-Date>" }
```

### Rust

In Rust, enable the `test-util` dev-dependency feature on `goodfetch-collie` for `TestEngine` and `fake` constructors:

```rust
use goodfetch_collie::testing::{TestEngine, TestEngineOptions};

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = TestEngine::start(TestEngineOptions::new()).await?;
    let run = engine.connection().start().await?;
    let report = run.finish().await?;
    engine.close().await?;
    assert_eq!(report.lifecycle.as_str(), "finished");
    Ok(())
}
```

## Naming Hooks for `runHook`

In Foxhound's testing kit, `engine.runHook(crawl, name, input)` (Python and Rust `run_hook`) runs one Hook in code by the name it carries on a built stage context and returns `answered` (with its change), `skipped`, `retry_requested`, `dropped`, `rejected`, `blocked`, or `failed`; an unknown name throws `HookUnknownError` (`hook_unknown`) naming the closest Hook on the crawl (ADRs 0104, 0105). Give every Hook in code an explicit name (`{ name }` in TypeScript, `name=...` in Python, `.named(...)` in Rust) rather than relying on positional `stage#position` defaults so test calls, Run traces, and `hook_failed` reports remain stable as Hooks are added or reordered.
