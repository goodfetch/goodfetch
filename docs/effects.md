---
title: Effects
description: How a program declares an Effect with run.effect, what the Effect journal keeps, and how restarts and reconciliation work.
products: [collie, foxhound]
---

# Effects

This guide is for a person whose program performs actions that change the world outside — placing an order, sending a message, charging a card — and needs a restart or retry to avoid performing them twice (ADR 0106).

## What is and is not journalled

Undeclared calls run again whenever the code runs again (ADR 0003). Name the Run with a fixed Run ID when declaring Effects so a restart finds them in the Effect journal.

- **Journalled by the program:** only code wrapped in `run.effect(key, body)`. When the Effect journal has a completed result for the key, a restart of that Run or a retried handler attempt returns the saved output without running the body again.
- **Journalled by the engine:** every action an AI decides (ADR 0010), a Plugin's Effect-class calls (ADR 0033), Paid fetches (ADR 0045), and a code-mode program's actions by position (ADR 0051).
- **Not journalled:** a program's own undeclared calls (`locator.click()`, `page.request.post()`, `page.goto()`). Under ADR 0003's at-least-once delivery, they run again whenever handler or program code runs again.

## Before the first send

Before releasing the first covered command that could change the site, the engine commits a sent mark. It synchronizes that mark even when ordinary writes use `run_state.batch.sync: never`, as they do at `fast`. Only `sync: off` omits this synchronization. ADR 0142 requires the engine to withhold the command if a required write, sync or switch to synchronized mode fails. Verification of those failure cases is tracked in [#4885](https://github.com/goodfetch/goodfetch/issues/4885).

The mark records a possible send. It cannot prove the site accepted an order. If the reply is lost, check the site's own order record before reconciling. The engine cannot observe an independent network call that the program makes outside its commands. With `sync: off`, a crash can also discard the local journal. Reusing the same Run ID alone cannot recover lost evidence.

## Naming the Run and choosing keys

- **Name your Run:** a Goodfetch Collie program that starts without a fixed Run ID gets a new Run on each start, so its Effects are found only within that Run. Pass a fixed Run ID so a restart resumes the same Run and reads its Effect journal.
- **Key bounds:** an Effect key is a non-empty string of at most 255 Unicode code points (`effect_key_invalid` otherwise). Reusing a key in the same attempt raises `effect_key_reused`.
- **Borrowed pages in another crawler:** when a Run borrows pages from another crawler (`run.borrow(page)`, ADR 0089), that crawler retries handlers as new calls in the same Run. Put the crawler's request key (such as Crawlee's `request.uniqueKey`) in the Effect key so retries match their own Effect rather than colliding across requests.
- **Output size:** the body returns JSON up to `effect.output.max_size` (64 KiB by default). A non-JSON value or one over the limit raises `effect_output_invalid` when nothing was sent, and `effect_uncertain` with `effect_output_invalid` as its cause after a send.

## Uncertain Effects, repeatable bodies and reconciliation

- **Uncertain Effects:** if a body fails or is cut short after the engine sent a mutating command for it, and `repeatable` is `false` (the default), the Effect becomes uncertain (`effect_uncertain`, not retryable) and never runs again until a person reconciles it.
- **Post-action Session persistence failures:** if a site action succeeds in reaching the site but persisting the resulting Session state fails (`capture`, `consent_scope`, `encryption`, or `storage`), the call fails with non-retryable `session_persistence_failed` carrying `input_dispatched: true` and `recovery_confirmed: false`. Do not repeat the action automatically; check the site outcome and inspect `session_recovery` in the Run report alongside `trace/provenance.jsonl` (see [Runs](runs.md#session-recovery-and-persistence-failures)).
- **Repeatable Effects:** pass `repeatable` when the body is safe to run again (for example, by passing `effect.idempotencyKey` / `effect.idempotency_key` as a site's `Idempotency-Key` header). A failed repeatable body propagates its original error and runs again on the next declaration with the same `idempotencyKey`.
- **Reconciliation:** only a person reconciles an uncertain Effect (ADR 0029). After "it happened", the next declaration returns `reconciled` with no output, and in a crawl the request stays `failed` until `retryFailed`. After "it did not happen", the entry is dropped and the next declaration runs the body again with the same `idempotencyKey`.
