# A remote browser is driven through a Browser host beside it

Status: Amended

Goodfetch Cloud sells hosted browsers to code and agents that run elsewhere ([Cloud readiness](https://github.com/goodfetch/goodfetch/issues/69)). Each of those browsers runs with a Browser host: a Goodfetch process beside it that carries out a Session's operations (click this target, fill this field) with the guard, over a pipe, and returns one answer. A run on the user's machine opens a Session there and pays one network round trip per action, while its run state (cookies, Datasets, journals) stays in the user's engine. The Browser host speaks the same JSON-RPC operations as the engine, so one conformance suite covers both (ADR 0001), and serves one Session before it is wiped. Decided in [Adopt site-access decisions](https://github.com/goodfetch/goodfetch/issues/76).

> Amended by [ADR 0096](0096-the-browser-host-runs-from-either-products-executable-and-goodfetch-cloud-runs-each-run-on-the-product-it-needs.md): the Browser host is the `browser-host` command of either Product's executable, and Goodfetch ships it in Collie's image, for Goodfetch Cloud's hosted browsers and for self-hosters alike.

## Considered Options

- **Raw CDP from the user's engine to the hosted browser** (how Playwright reaches Browserbase): rejected as the default. A click takes about five CDP commands, each a network round trip; Browserbase measured 42 ms per round trip on one route ([Stagehand v4 post](https://www.browserbase.com/blog/stagehand-v4)).
- **An in-browser extension** (Stagehand v4): rejected (ADR 0019). The Browser host gets the same single round trip without the unsafe extension flag or a debugging port, and keeps the guard.

## Consequences

- The Browser host is an endpoint under ADR 0017: reached remotely, it requires TLS and a token. It enforces ADR 0017's egress policy on the hosted browser's traffic, since the user's engine cannot see it, under Goodfetch Cloud's "no private endpoints" policy, so a run's private-range allowlist or switched-off resolved-IP check never reaches the cloud's network.
- It speaks the engine's protocol with the same handshake (ADR 0024); whether it leaves the public framework follows ADR 0018's rule.
  > Amended by [ADR 0096](0096-the-browser-host-runs-from-either-products-executable-and-goodfetch-cloud-runs-each-run-on-the-product-it-needs.md): it settles on the lower of its own and its engine's minors within one major, as the peer protocol does (ADR 0055), and what a Session needs beyond the settled minor fails in the engine with `browser_host_outdated`. It stays in the public Products: publishing it creates no legal exposure.
- Cookies and storage held by the hosted browser are copied back into the run's state, so a checkpoint covers them (ADR 0002). A Browser host serving a Borrowed browser, a Profile directory or an installed browser on the person's own machine is the exception (ADR 0056): it connects out to the engine, wipes nothing, never closes a Borrowed browser and copies nothing back, and its run resumes only through it.
- The Browser host governs its own browser's memory and reports its pressure to the engine; the engine learns a ceiling per provider for third-party browsers (ADR 0040).
- A raw CDP endpoint on a hosted browser stays opt-in, as decided in Cloud readiness, under ADR 0017's rules.
- Third-party browsers (Browserbase, Bright Data's Scraping Browser) are reached over raw CDP with the guard (a `cdp_url` set by the developer's own code or at the run layer is treated as shared unless that code declares `exclusive`, which a run started by a Client acting for a model cannot declare, ADR 0056), about two round trips per action once ADR 0019's speed target is met. The [V1 benchmark](https://github.com/goodfetch/goodfetch/issues/79) measures this case against Stagehand v4 with equal guarantees; if Goodfetch is clearly slower, an in-browser runtime for such browsers becomes a ticket with the numbers.
- ADR 0033 lets a browser backend Plugin add another third-party CDP browser or a Browser host, under the same rules. A Session that uses a Secret or a logged-in identity runs on such a browser only when Operator policy allows that Plugin for that domain.
- The Browser host runs the egress relay beside its browser for certificate exceptions and applies the pins the engine sends (ADR 0042). A Session there cannot use a local address of the user's machine (ADR 0044).
- The Browser host does Filter-list matching, live hiding and the Consent prompt runner beside its browser, with the digest of the Clean-up rules the run holds to (ADR 0047).
