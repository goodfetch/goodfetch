# Test-strategy reference literature: primary sources for benchmarking a Rust suite

Compiled 2026-10-22. Each claim was checked against the primary text (web page or extracted PDF) unless it is tagged **[UNVERIFIED]**, which means it comes from memory or a secondary source. "Quote" marks exact wording. Everything else is a close paraphrase.

---

## 1. Suite shape: pyramid, trophy, honeycomb, Google sizes

### Sources
- **Mike Cohn**, *Succeeding with Agile* (Addison-Wesley, 2009). This is the origin of the pyramid. The attribution comes from Fowler's bliki; **[UNVERIFIED: book not consulted]**.
- **Martin Fowler**, "TestPyramid", bliki, 1 May 2012, revised 2016-08-07 and 2017-11-15. https://martinfowler.com/bliki/TestPyramid.html
- **Ham Vocke**, "The Practical Test Pyramid", martinfowler.com, 26 Feb 2018. https://martinfowler.com/articles/practical-test-pyramid.html
- **Kent C. Dodds**, "The Testing Trophy and Testing Classifications", 3 Jun 2021. The trophy was first tweeted 6 Feb 2018. https://kentcdodds.com/blog/the-testing-trophy-and-testing-classifications
- **André Schaffer** (with Rickard Dybeck), "Testing of Microservices", Spotify Engineering, 11 Jan 2018. This is the "honeycomb". https://engineering.atspotify.com/2018/01/testing-of-microservices
- **Simon Stewart**, "Test Sizes", Google Testing Blog, 13 Dec 2010. https://testing.googleblog.com/2010/12/test-sizes.html
- **Mike Wacker**, "Just Say No to More End-to-End Tests", Google Testing Blog, 22 Apr 2015. https://testing.googleblog.com/2015/04/just-say-no-to-more-end-to-end-tests.html
- **Winters, Manshreck, Wright (eds.)**, *Software Engineering at Google* (O'Reilly, 2020). https://abseil.io/resources/swe-book
  - Ch. 11 "Testing Overview" (Adam Bender): https://abseil.io/resources/swe-book/html/ch11.html
  - Ch. 12 "Unit Testing" (Erik Kuefler): https://abseil.io/resources/swe-book/html/ch12.html
  - Ch. 14 "Larger Testing" (Joseph Graves): https://abseil.io/resources/swe-book/html/ch14.html

### Key claims
- **Fowler:** "you should have many more low-level UnitTests than high level BroadStackTests." UI end-to-end tests are "brittle, expensive to write, and time consuming to run." When a high-level test fails, a unit test is probably missing. Reproduce the bug with a unit test first, so high-level tests act as "a second line of test defense."
- **Vocke:** "Write tests with different granularity", and "The more high-level you get the fewer tests you should have." "Push your tests as far down the test pyramid as you can." "If a higher-level test spots an error and there's no lower-level test failing, you need to write a lower-level test." Vocke treats the choice between solitary and sociable unit tests as a pragmatic one, not dogma.
- **Dodds (trophy):** The layers are Static, Unit, Integration and E2E, and the widest part is integration. Guiding principle: "The more your tests resemble the way your software is used, the more confidence they can give you." Dodds scopes it to single codebases and monoliths.
- **Spotify (honeycomb):** For microservices the pyramid "can be actively harmful". The complexity lives in interactions between services. Prefer integration tests that start real dependencies, such as a real database, and query the service's real API. Keep a few "implementation detail" tests for code that is naturally isolated and complex on its own. Have "even fewer Integrated Tests (ideally none)". An integrated test, following J.B. Rainsberger, is one that "will pass or fail based on the correctness of another system".
- **Google test sizes (Stewart 2010, table quoted):**

  | | Small | Medium | Large |
  |---|---|---|---|
  | Network | No | localhost only | Yes |
  | Database | No | Yes | Yes |
  | File system | No | Yes | Yes |
  | External systems | No | Discouraged | Yes |
  | Multiple threads | No | Yes | Yes |
  | Sleep | No | Yes | Yes |
  | Time limit (s) | 60 | 300 | 900+ |

  The limits are enforced by tooling: "it's possible to get the tests to police these limits." Tests "can be run in any order" and need "high isolation" so that they can run in parallel.
- **SWE@Google ch. 11:**
  - Small tests run in one process, often one thread, with no sleep, no I/O and no blocking calls. Medium tests may use multiple processes but reach the network only on localhost. Large tests may span machines.
  - The target mix is roughly **80% unit / 15% integration / 5% E2E**, counted by test case.
  - Beyoncé Rule: "If you liked it, then you shoulda put a test on it."
  - Coverage measures only that a line executed, not that its result was checked. Once a target such as 80% is set, engineers treat it as a ceiling rather than a floor.
  - Flakiness: as a suite "approach[es] 1% flakiness, the tests begin to lose value". Google runs at about 0.15%.
- **Wacker 2015:**
  - "As a good first guess, Google often suggests a 70/20/10 split: 70% unit tests, 20% integration tests, and 10% end-to-end tests. The exact mix will be different for each team, but in general, it should retain that pyramid shape."
  - Anti-patterns: the "Inverted pyramid/ice cream cone" and the "Hourglass", which has many E2E tests where integration tests belong.
  - The ideal feedback loop is fast, reliable and isolates failures.
  - "one tenth of a second is considered slow for unit tests."
- **SWE@Google ch. 12:**
  - Test through public APIs.
  - Test state, not interactions.
  - Write one test per behaviour, not one per method.
  - "the ideal test is unchanging": a pure refactoring should not require any test change.
  - Use straight-line code with no logic in tests.
  - Prefer DAMP to DRY.
- **SWE@Google ch. 14:**
  - Larger tests exist for *fidelity*.
  - Unit tests miss unfaithful doubles, configuration problems ("configuration changes are the number one reason for our major outages"), load, and emergent behaviour. "Unit tests are limited by the imagination of the engineer writing them."
  - Hermetic SUTs beat shared staging environments.
  - Replace sleeps with event-driven waits or polling, and make internal timeouts tunable.

### A professional-grade suite should show
- [ ] A deliberate, written mix of test scopes, with a stated rationale for its shape (pyramid, honeycomb or trophy). For a Rust engine, integration tests through the real public interface are usually the centre of gravity.
- [ ] Tests classified by size or resources (threads, network, filesystem, time limit), with the classification **enforced by tooling** and not by convention.
- [ ] Few E2E tests, and each one justified by fidelity it alone provides. No ice-cream cone and no hourglass.
- [ ] A rule that a bug found at a high level gets a lower-level reproducer.
- [ ] Tests that survive pure refactorings: public interface only, state over interactions.
- [ ] Order-independent tests that run in parallel, with no state shared between tests.
- [ ] A fast inner loop. The Google benchmark is roughly 0.1 s per unit test, and DORA's is under 10 min of total feedback (§10).

---

## 2. Test doubles

### Sources
- **Gerard Meszaros**, *xUnit Test Patterns: Refactoring Test Code* (Addison-Wesley, 2007), "Test Double" pattern, http://xunitpatterns.com/Test%20Double.html. The site refused the connection, so the definitions below were verified through Fowler's quotation of Meszaros.
- **Martin Fowler**, "Mocks Aren't Stubs", 2 Jan 2007, first published 8 Jul 2004. https://martinfowler.com/articles/mocksArentStubs.html
- **Andrew Trenk, Dillon Bly**, SWE@Google ch. 13 "Test Doubles", 2020. https://abseil.io/resources/swe-book/html/ch13.html
- **Steve Freeman, Nat Pryce, Tim Mackinnon, Joe Walnes**, "Mock Roles, not Objects", OOPSLA 2004 companion. http://jmock.org/oopsla2004.pdf (verified from the PDF text)
- **Freeman & Pryce**, *Growing Object-Oriented Software, Guided by Tests* (GOOS; Addison-Wesley, 2009). It restates "Only mock types that you own" in its chapter on third-party code. **[UNVERIFIED: book text not consulted. The verified wording comes from the 2004 paper.]**

### Key claims
- **Taxonomy (Meszaros via Fowler):**
  - Dummy: passed around but never used.
  - Fake: "actually ha[s] working implementations" but takes production-unsuitable shortcuts.
  - Stub: "provide[s] canned answers to calls made during the test."
  - Spy: a stub that records how it was called.
  - Mock: "pre-programmed with expectations."
- **Fowler:** Mocks imply *behaviour verification* and other doubles *state verification*. Classical TDD will "use real objects if possible and a double if it's awkward." Mockist tests couple to the implementation, so changing how collaborators are called breaks them and hampers refactoring.
- **SWE@Google ch. 13:**
  - "Our first choice for tests is to use the real implementations."
  - "If using a real implementation is not feasible … the best option is often to use a fake."
  - "A fake must have its own tests to ensure that it conforms to the API of its corresponding real implementation." These are fidelity tests.
  - "the team that owns the real implementation should write and maintain a fake."
  - Prefer state testing: "emphasizing state testing is more scalable; it reduces test brittleness."
  - "Overuse of stubbing can result in major losses in productivity."
- **Freeman et al. 2004, §4.1 "Only Mock Types You Own":** "programmers should only write mocks for types that they can change … Programmers should not write mocks for fixed types, such as those defined by the runtime or external libraries. Instead they should write thin wrappers to implement the application abstractions in terms of the underlying infrastructure." Mocking is presented as a *design* technique, "less interesting as a technique for isolating tests from third-party libraries than is widely thought."

### A professional-grade suite should show
- [ ] A stated preference order of real implementation, then fake, then stub or mock, with mocks rare and justified.
- [ ] Every fake has a **shared conformance suite** that runs against both the fake and the real implementation. In Rust, this is one generic test body over a trait, instantiated twice.
- [ ] Fakes owned and maintained next to the real implementation they imitate.
- [ ] No mocks of third-party crates such as `reqwest`, `tokio` or a database driver. Instead, a thin adapter the project owns, which is mocked or faked, plus integration tests of the adapter against the real dependency.
- [ ] Assertions on outcomes and state, not on call sequences, except where the interaction itself is the contract (for example, a protocol message being sent).

---

## 3. Contract testing and conformance suites

### Sources
- **Ian Robinson**, "Consumer-Driven Contracts: A Service Evolution Pattern", martinfowler.com, 12 Jun 2006. https://martinfowler.com/articles/consumerDrivenContracts.html
- **Martin Fowler**, "ContractTest", bliki, 12 Jan 2011, retitled 2018-01-01 from "IntegrationContractTest". https://martinfowler.com/bliki/ContractTest.html
- **Pact docs**, "Introduction". https://docs.pact.io/
- **Vocke 2018**, CDC section (see §1).
- Conformance-suite exemplars:
  - **web-platform-tests**: https://web-platform-tests.org/
  - **TC39 Test262**: https://github.com/tc39/test262

### Key claims
- **Robinson:** Provider contracts are "singular and authoritative". Consumer contracts are partial. A consumer-driven contract is "the mandatory set of exportable elements required to support consumer expectations". By running consumers' expectations as tests, "the provider gains a better understanding of how it can evolve."
- **Fowler ContractTest:** Run separate tests checking that "all the calls against your test doubles return the same results as a call to the external service would". Run them at the cadence of the external service's changes, daily for example. A failure means the doubles, and probably the code, need updating. It need not break the build, but it should trigger work.
- **Pact:** Contract testing is "a technique for testing an integration point by checking each application in isolation." Without it, "the only way to ensure that applications will work correctly together is by using expensive and brittle integration tests." Contracts are enforced by executing examples, unlike a static schema. Only interactions that consumers actually use are covered. A provider-only check against an OpenAPI document does not show that consumers call the provider correctly.
- **Vocke:** CDC tests "let the consumers drive the implementation of a contract". The provider runs them continuously.
- **Conformance suites:** WPT is a shared cross-implementation suite with public results on wpt.fyi. Test262 aims to test every observable behaviour of the spec, and TC39 Stage 4 *requires* Test262 tests. The pattern is one implementation-neutral suite that every implementation, including fakes and alternate SDKs, must pass.

### A professional-grade suite should show
- [ ] Every wire or protocol boundary (JSON-RPC, MCP, SDK and engine, schema bundle) has a machine-checked contract. Both sides are tested against it, not just one side against a schema.
- [ ] Consumer expectations, such as each SDK's usage, are encoded as tests that the provider (the engine) runs in its own pipeline.
- [ ] Test doubles of external services (browsers, sinks, model gateways) are checked against the real thing on a schedule, with failures routed to triage.
- [ ] An implementation-neutral conformance suite for any spec-like contract. Every implementation runs it: each SDK language, and any scripted or fake engine.
- [ ] Compatibility fixtures for persisted and wire formats, with old-version fixtures replayed by new readers.

---

## 4. Property-based, model-based and simulation testing; Jepsen

### Sources
- **Koen Claessen, John Hughes**, "QuickCheck: A Lightweight Tool for Random Testing of Haskell Programs", ICFP '00, Montreal, 2000. https://www.cs.tufts.edu/~nr/cs257/archive/john-hughes/quick.pdf (verified from the PDF)
- **Hypothesis docs**, "Stateful testing". https://hypothesis.readthedocs.io/en/latest/stateful.html
- **Proptest book**:
  - Intro: https://proptest-rs.github.io/proptest/intro.html
  - State machine testing: https://proptest-rs.github.io/proptest/proptest/state-machine.html
  - Failure persistence: https://proptest-rs.github.io/proptest/proptest/failure-persistence.html
- **Will Wilson (FoundationDB)**, "Testing Distributed Systems w/ Deterministic Simulation", Strange Loop 2014. https://thestrangeloop.com/2014/testing-distributed-systems-w-slash-deterministic-simulation.html. One secondary source dates it 2015, but the URL and the talk page say 2014.
- **FoundationDB docs**, "Simulation and Testing". https://apple.github.io/foundationdb/testing.html
- **TigerBeetle**, "VOPR" internals doc. https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/internals/vopr.md
- **turmoil** crate docs. https://docs.rs/turmoil/latest/turmoil/
- **loom** crate docs. https://docs.rs/loom/latest/loom/ (Rust-specific addition)
- **Jepsen**, analyses index. https://jepsen.io/analyses
- **Kyle Kingsbury, Peter Alvaro**, "Elle: Inferring Isolation Anomalies from Experimental Observations", arXiv 2003.10554, 2020. Published in PVLDB 14(3) **[UNVERIFIED venue]**.

### Key claims
- **QuickCheck (2000):**
  - Properties are executable specifications tested on random input, with custom generators.
  - "Random testing is most effective when the distribution of test data follows that of actual data." This is why the paper monitors distribution.
  - The paper cites Hamlet: "By taking 20% more points in a random test, any advantage a partition test might have had is wiped out."
  - "the errors we find are divided roughly evenly between errors in test data generators, errors in the specification, and errors in the program." Specification errors still matter because "they do reveal a misunderstanding."
- **Hypothesis stateful:** Hypothesis "tries to generate not just data but entire tests", searching for "sequences of those actions that result in a failure". Invariants are checked after every step. A failure shrinks to a short reproducing program.
- **Proptest:**
  - Generation and shrinking are "defined on a per-value basis instead of per-type".
  - State-machine testing checks the SUT against a `ReferenceStateMachine` model whose state "is separate from the state of the system under test". Preconditions keep shrunk sequences valid, and the test shrinks to a minimal transition sequence.
  - Failure persistence: "It is recommended to check these files in to your source control." These are the `proptest-regressions/` files.
- **FoundationDB:**
  - Simulation runs a whole cluster "within a single-threaded process", deterministically, which "allows perfect repeatability of a simulated run".
  - It injects network, machine and datacenter faults, plus "swizzle-clogging".
  - It runs "tens of thousands of simulations every night", totalling roughly "one trillion CPU-hours", with "about a 10-1 factor of real-to-simulated time".
  - The `BUGGIFY` macro, which injects faults inside the code, is described in the talk but not on this docs page **[UNVERIFIED]**.
- **TigerBeetle VOPR:**
  - "Our simulator is deterministic based on a _seed_ number and the Git commit." It stubs the clock, network and disk.
  - It drops, reorders and partitions packets, and corrupts disk reads and writes.
  - "VOPR can speed up time arbitrarily", so "One minute of VOPR time is equivalent to days of real-world testing."
  - The seed and the commit replay the exact bug. It checks both safety and liveness.
- **turmoil:** "deterministic execution by running multiple concurrent hosts within a single thread". It has a simulated `turmoil::net` that mirrors `tokio::net`, a seeded RNG, `partition`/`repair`, and `hold`/`release`. TCP is a simplification, and the filesystem support is unstable.
- **loom:**
  - Exhaustively permutes thread interleavings under the C11 memory model. A preemption bound of 2 or 3 "catch[es] most bugs".
  - It sees only its own replacement types, cannot fully model `Relaxed`, caps the number of threads, and requires a deterministic test.
- **Jepsen:**
  - "Opaque-box systems testing: we evaluate real binaries running on real clusters", under "faulty networks, unsynchronized clocks, and partial failure".
  - It found replica divergence, data loss, stale reads, read skew and lock conflicts in dozens of databases.
  - Elle infers Adya dependency graphs from client-observed histories and detects every Adya anomaly except predicate anomalies.

### A professional-grade suite should show
- [ ] Properties for pure logic such as parsers, URL normalisation, ordering, codecs and round-trips (encode→decode, serialize→deserialize).
- [ ] Generators whose distributions are checked: proptest's `prop_assume` rates, and the classification or statistics of generated cases. Generators are themselves a known source of bugs.
- [ ] Stateful/model-based tests (`proptest-state-machine`) for every stateful component, such as a frontier, leases or a run lifecycle. The model's state is kept separate from the SUT, and invariants are checked after each step.
- [ ] `proptest-regressions/` files committed and replayed.
- [ ] Deterministic simulation for concurrent or distributed logic: an injected clock, RNG, network and disk, with seed-replayable failures (turmoil, a custom simulator, or `tokio::time::pause`), fault injection, and time compression.
- [ ] loom models for lock-free or concurrency-primitive code.
- [ ] Jepsen-style, history-based checking wherever a consistency or durability guarantee is promised.

---

## 5. Fuzzing

### Sources
- **OSS-Fuzz**, README "Trophies". https://github.com/google/oss-fuzz and https://google.github.io/oss-fuzz/
- **Google**, "Why fuzz?" (google/fuzzing). https://github.com/google/fuzzing/blob/master/docs/why-fuzz.md
- **LLVM**, libFuzzer docs. https://llvm.org/docs/LibFuzzer.html
- **Rust Fuzz Book**. https://rust-fuzz.github.io/book/introduction.html
- **rust-fuzz trophy case**. https://github.com/rust-fuzz/trophy-case

### Key claims
- **OSS-Fuzz:** "As of May 2025, OSS-Fuzz has helped identify and fix over 13,000 vulnerabilities and 50,000 bugs across 1,000 projects." The Aug 2023 figures on the docs site were 10,000 and 36,000.
- **Google "Why fuzz":** Fuzzing "finds programming errors unrelated to the project requirements" that developers "will rarely write tests" for. It counts "tens of thousands bugs found inside and outside of Google". Continuous 24/7 fuzzing provides regression testing through the growing corpus. It "is not a substitute for explicitly testing functional requirements."
- **libFuzzer:**
  - libFuzzer is in-process, coverage-guided and evolutionary.
  - Targets must tolerate any input, never `exit()`, be deterministic and fast, avoid global state, and stay narrow, with one target per format.
  - Seed the corpus with valid and invalid samples. `-merge=1` minimises a corpus.
  - Combine with ASan and UBSan.
  - libFuzzer is now in **maintenance mode**: its authors moved to Centipede.
- **Rust trophy case:** About 370 rows of bugs found by fuzzing Rust crates (my count). The dominant classes are arithmetic overflow, out-of-range access, logic bugs, panics, `unwrap` on `None`/`Err`, OOM, stack overflow and UTF-8 boundary slicing. Memory-safety bugs are rare in Rust.
- **SQLite (§9):** Most of SQLite's testing CPU now goes to fuzzing. Fuzz finds are distilled into a committed regression corpus ("fuzzcheck").

### A professional-grade suite should show
- [ ] `cargo-fuzz` targets for every parser or decoder of untrusted input: HTML, URLs, robots.txt, sitemaps, HTTP headers, protocol frames, config and persisted-state readers.
- [ ] Targets that are narrow, deterministic and panic-free by contract. In Rust, a panic, overflow (in debug builds) or OOM *is* the finding.
- [ ] Seed corpora committed, crash reproducers converted into regular regression tests, and the corpus replayed in CI as a quick, non-mutating run.
- [ ] Continuous or scheduled fuzzing runs (OSS-Fuzz is free for OSS projects) with a recorded time budget.
- [ ] Structure-aware fuzzing (`arbitrary`) for typed APIs, and differential fuzzing against a reference implementation where one exists.

---

## 6. Mutation testing, and coverage as a weak proxy

### Sources
- **Goran Petrović, Marko Ivanković**, "State of Mutation Testing at Google", ICSE-SEIP 2018. https://research.google/pubs/state-of-mutation-testing-at-google/ (abstract only)
- **Goran Petrović, Marko Ivanković, Gordon Fraser, René Just**, "Practical Mutation Testing at Scale: A view from Google", IEEE TSE 2021. https://arxiv.org/abs/2102.11378 (verified from the PDF)
- **Laura Inozemtseva, Reid Holmes**, "Coverage Is Not Strongly Correlated with Test Suite Effectiveness", ICSE 2014. It won an ACM SIGSOFT Distinguished Paper Award and the 2024 ICSE Most Influential Paper award. https://cs.ubc.ca/~rtholmes/papers/icse_2014_inozemtseva.pdf (verified from the PDF)
- **René Just, Darioush Jalali, Laura Inozemtseva, Michael D. Ernst, Reid Holmes, Gordon Fraser**, "Are Mutants a Valid Substitute for Real Faults in Software Testing?", FSE 2014. https://homes.cs.washington.edu/~mernst/pubs/mutation-effectiveness-fse2014-abstract.html (abstract confirmed via search snippet)
- **cargo-mutants** docs:
  - https://mutants.rs/
  - https://mutants.rs/in-diff.html
  - https://mutants.rs/using-results.html

### Key claims
- **Petrović & Ivanković 2018:** A diff-based, probabilistic approach that skips uncovered and "arid" lines. Mutants surface in code review. It was used by "6,000 engineers … on all code changes they author or review". The often-quoted figure of roughly 75% of surfaced mutants rated useful comes from a secondary citation **[UNVERIFIED]**.
- **Petrović et al. 2021:**
  - Mutate only changed code during review, and limit mutants per line and per review.
  - It was used by more than 24,000 developers on more than 1,000 projects.
  - "developers at Google initially classified 85% of reported mutants as unproductive." Filtering (arid nodes, one mutant per line, historical operator performance) improved productive mutants "from 15% to 89%".
  - Writing tests for unproductive mutants can harm the suite, because such tests are "change-detector[s]".
- **Inozemtseva & Holmes 2014:**
  - The study covered 31,000 suites across 5 Java systems of up to 724k LOC.
  - There is "a low to moderate correlation between coverage and effectiveness when the number of test cases in the suite is controlled for."
  - "stronger forms of coverage do not provide greater insight": decision coverage and MC/DC did no better than statement coverage.
  - Coverage is "useful for identifying under-tested parts of a program, [but] should not be used as a quality target."
- **Just et al. 2014:** Across 357 real faults in 5 applications (321k LOC), there is "a statistically significant correlation between mutant detection and real fault detection, independently of code coverage." This validates the mutation score as a proxy for fault detection.
- **cargo-mutants:**
  - It finds "places where bugs can be inserted without causing any tests to fail".
  - Outcomes are caught, missed ("No test failed with this mutation applied"), unviable (does not compile) and timeout.
  - For a missed mutant, add tests "at the public-API level". Do not write tests that only target the specific mutation.
  - `--in-diff` tests only mutants overlapping a diff, which suits CI and PRs. It is "not a substitute for a full test run."
- **SWE@Google ch. 11:** Coverage is "often held up as the gold standard", which is "somewhat unfortunate". A coverage target becomes a ceiling (see §1).

### A professional-grade suite should show
- [ ] Coverage reported as a tool for finding untested code, not used as a gate or target, and never cited as the sole evidence of suite quality.
- [ ] Mutation testing (`cargo-mutants`) run at least on changed code (`--in-diff`) in the merge gate or in review, plus periodic full runs.
- [ ] Missed mutants triaged. Equivalent or low-value mutants are recorded with `#[mutants::skip]` or an exclusion config together with a reason.
- [ ] Mutation results tracked per crate or module, with an explicit policy for which modules (the correctness-critical core) need a high kill rate.

---

## 7. Flaky tests

### Sources
- **John Micco**, "Flaky Tests at Google and How We Mitigate Them", Google Testing Blog, 27 May 2016. https://testing.googleblog.com/2016/05/flaky-tests-at-google-and-how-we.html (body verified)
- **Qingzhou Luo, Farah Hariri, Lamyaa Eloussi, Darko Marinov**, "An Empirical Analysis of Flaky Tests", FSE 2014. It received the FSE 2024 Test-of-Time recognition. https://huang.isis.vanderbilt.edu/cs8395/paper/flakytest.pdf (verified from the PDF)
- **Martin Fowler**, "Eradicating Non-Determinism in Tests", 14 Apr 2011. https://martinfowler.com/articles/nonDeterminism.html
- SWE@Google ch. 11 and ch. 14 (see §1).

### Key claims
- **Micco 2016:**
  - "about 1.5% of all test runs reporting a 'flaky' result." A flaky result is "a test that exhibits both a passing and a failing result with the same code."
  - "Almost 16% of our tests have some level of flakiness."
  - "about 84% of the transitions we observe from pass to fail involve a flaky test!"
  - The insertion rate of flakiness roughly equals the fix rate.
  - Mitigations:
    - Re-run only the failing tests, or re-run automatically.
    - Mark a test flaky so that it fails only after 3 consecutive failures. This "encourages developers to ignore flakiness".
    - Auto-quarantine above a threshold, which files a bug but "could easily mask a real race condition".
    - Detect changes in flakiness level and attribute them to the culprit change.
- **Luo et al. 2014:**
  - The study covered 201 flaky-fix commits in 51 projects.
  - Top root causes are Async Wait (45%), Concurrency (20%) and Test Order Dependency (12%).
  - "Most flaky tests (78%) are flaky the first time they are written."
  - 96% are platform-independent.
  - 34% of async-wait flakes use a fixed time delay to enforce ordering. 54% are fixed with a waitFor-style wait, which "often completely removes the flakiness rather than just reducing its chance".
  - Rerunning until pass is "rather unsatisfactory". Google, at the time, re-ran a failing test 10 times.
- **Fowler 2011:**
  - Flaky tests infect the suite because people learn to ignore red.
  - "Place any non-deterministic test in a quarantined area." Bound the quarantine by count or by time.
  - "Always wrap the system clock".
  - Avoid bare sleeps: use callbacks, or polling with a timeout.
  - Isolate tests, and use doubles plus contract tests for remote services.
- **SWE@Google:** Around 1% flakiness, tests lose value. Google's rate is about 0.15%. Larger tests suffer more.

### A professional-grade suite should show
- [ ] A written flake policy that measures, quarantines with a bound and an owner, and requires a fix. Retries never silently convert a fail into a pass in the merge gate.
- [ ] Detection of flakiness at authoring time, since 78% of flaky tests are flaky from birth. Examples are running new or changed tests N times, randomising test order, and stress runs.
- [ ] No fixed sleeps in tests. Waits are event-driven or polled with a deadline.
- [ ] An injected clock (`tokio::time::pause`, a clock trait) and an injected RNG with a logged seed.
- [ ] Tests that are independent of order and of shared state. The runner (nextest) runs them in parallel or in separate processes.
- [ ] A flake rate that is tracked, with a target well under 1%.

---

## 8. Formal methods in industry

### Sources
- **Chris Newcombe, Tim Rath, Fan Zhang, Bogdan Munteanu, Marc Brooker, Michael Deardeuff**, "How Amazon Web Services Uses Formal Methods", *CACM* 58(4), April 2015. The claims below were verified from the 29 Sep 2014 tech-report version, "Use of Formal Methods at Amazon Web Services": https://lamport.azurewebsites.net/tla/formal-methods-amazon.pdf. The CACM page returned 403.
- **Horatiu Cirstea, Markus A. Kuppe, Benjamin Loillier, Stephan Merz**, "Validating Traces of Distributed Programs Against TLA+ Specifications", arXiv 2404.16075, 2024. https://arxiv.org/abs/2404.16075
- **A. Jesse Jiryu Davis, Max Hirschhorn, Judah Schvimer**, "eXtreme Modelling in Practice", PVLDB 13(9), 2020. https://arxiv.org/abs/2006.00915

### Key claims
- **AWS:**
  - "We have found that testing the code is inadequate as a method to find subtle [design errors]". The code faithfully implements a design that mishandles a rare scenario.
  - TLA+ was used on "10 large complex real-world systems. In every case TLA+ has added significant value". It found bugs "we would not have found by other means" and gave the confidence to make "aggressive performance optimizations".
  - In DynamoDB, "the shortest error trace exhibiting the bug contained 35 high level steps". The bug "had passed unnoticed through extensive design reviews, code reviews, and testing."
  - Engineers learned TLA+ "in 2 to 3 weeks".
- **Cirstea et al. 2024:** Trace validation instruments the implementation to log updates to specification variables, then uses TLC to check that the trace is a behaviour of the spec. Applied to several distributed programs, it found "discrepancies between the specifications and the implementations in all cases."
- **Davis et al. 2020 (MongoDB):** "We found MBTC [model-based trace checking] to be impractical for testing that the Server conformed to a highly abstract specification." "MBTCG [model-based test-case generation] was highly successful for Realm Sync." Conformance between spec and code depends on how close the abstraction is.

### A professional-grade suite should show
- [ ] Specs (TLA+, P, or similar) for the hardest concurrent or distributed protocols, such as leases, takeover, checkpointing and crash recovery, model-checked in CI.
- [ ] A link from spec to code: trace validation, model-based test generation, or a shared state-machine model reused by proptest. Without it, the spec can drift silently.
- [ ] A spec that names the invariants, with the same invariants asserted in simulation and property tests.

---

## 9. Crash consistency, and SQLite as the exemplar

### Sources
- **Thanumalayan Sankaranarayana Pillai, Vijay Chidambaram, Ramnatthan Alagappan, Samer Al-Kiswany, Andrea C. Arpaci-Dusseau, Remzi H. Arpaci-Dusseau**, "All File Systems Are Not Created Equal: On the Complexity of Crafting Crash-Consistent Applications", OSDI 2014. https://research.cs.wisc.edu/adsl/Publications/alice-osdi14.html (abstract verified)
- **Maria Ramos, João Azevedo, Kyle Kingsbury, José Pereira, Tânia Esteves, Ricardo Macedo, João Paulo**, "When Amnesia Strikes: Understanding and Reproducing Data Loss Bugs with Fault Injection", PVLDB 17(11):3017–3030, 2024. https://www.vldb.org/pvldb/vol17/p3017-ramos.pdf. The abstract was verified via a search snippet. Repo: https://github.com/dsrhaslab/lazyfs
- **SQLite**, "How SQLite Is Tested". https://www.sqlite.org/testing.html (verified). Also "TH3": https://www.sqlite.org/th3.html

### Key claims
- **ALICE:**
  - The correctness of application update protocols "is highly dependent on subtle behaviors of the underlying file system, which we term persistence properties". These "vary widely among six popular Linux file systems."
  - ALICE found "60 vulnerabilities" across 11 widely used systems, "many of which lead to severe consequences".
- **LazyFS:**
  - LazyFS is a FUSE filesystem with its own page cache that persists data only on explicit sync. It simulates the loss of un-fsynced data, torn writes (torn-op and torn-seq), and crashes before or after a matched operation.
  - The paper reproduced 5 known bugs and 7 ambiguous user-reported bugs, and found 8 new bugs (data loss, corruption, unavailability) in PostgreSQL, etcd, ZooKeeper, Redis, LevelDB, PebblesDB and Lightning.
  - LazyFS composes with Jepsen.
- **SQLite:**
  - Test code is 590× the library: "155.8 KSLOC of C code … 590 times as much test code and test scripts - 92053.1 KSLOC" (as of 3.42.0, 2023-05-16).
  - There are four independent harnesses: TCL with 51,445 cases, TH3 with 50,362 cases, SQL Logic Test with 7.2M queries compared against PostgreSQL, MySQL, SQL Server and Oracle, and dbsqlfuzz.
  - Coverage: "100% branch test coverage in an as-deployed configuration" and "100% MC/DC". TH3 tests "using only published and documented interfaces".
  - OOM: the malloc fails at the Nth allocation, with N swept upward. Each sweep runs twice, once failing once and once failing continuously.
  - I/O errors are injected through a VFS, followed by `PRAGMA integrity_check`.
  - Crash testing: a child process crashes mid-write while "A special VFS randomly reorders and corrupts the unsynchronized write operations". The parent then verifies that the changes "either completed successfully or else were completely rolled back". TH3 uses in-memory VFS snapshots plus random power-loss-style damage.
  - Compound failures: I/O or OOM faults are injected *during recovery* from a prior crash.
  - Regression policy: a bug "is not considered fixed until new test cases that would exhibit the bug have been added".
  - Resource leaks are tracked on every test run.
  - There are 6,754 `assert()`s, plus `ALWAYS`/`NEVER` macros for defensive code and 1,184 `testcase()` macros.
  - Valgrind, UBSan, `-ftrapv`, and builds for both endiannesses and word sizes.
  - Mutation testing *of the test suite*: each branch instruction becomes a jump or a no-op, and the suite must catch it. Running with gcov "is not a test of SQLite — it is a test of the test suite."
  - Tension: "code tested to 100% MC/DC will tend to be more vulnerable to problems found by fuzzing" because MC/DC discourages defensive code. Most testing CPU now goes to fuzzing.
  - Static analysis is honestly assessed as "not … helpful in finding bugs in SQLite".
  - The release checklist has about 200 items run manually: "it is important to keep a human in the loop."

### A professional-grade suite should show
- [ ] Every component that persists state (a run folder, checkpoint, SQLite or JSON state, a sink) is crash-tested by killing the process mid-write and verifying atomicity on recovery (all or nothing).
- [ ] Un-fsynced data loss and torn writes simulated by LazyFS or an injected VFS or storage layer, not only by a clean `kill -9` on a page-cache-backed filesystem, which hides missing fsyncs.
- [ ] fsync and rename discipline that a test checks: file plus directory fsync, atomic rename.
- [ ] Fault injection of I/O errors (ENOSPC, EIO) and allocation failure where feasible, followed by an integrity check of the persisted state.
- [ ] Compound faults: a crash or fault injected during recovery.
- [ ] Every fixed bug gets a regression test.
- [ ] Differential testing against a reference implementation, in the manner of SLT.
- [ ] A tested release checklist for the steps that cannot be automated.

---

## 10. TDD evidence, and DORA on test automation

### Sources
- **Nachiappan Nagappan, E. Michael Maximilien, Thirumalesh Bhat, Laurie Williams**, "Realizing quality improvement through test driven development: results and experiences of four industrial teams", *Empirical Software Engineering* 13:289–302, 2008. DOI 10.1007/s10664-008-9062-z (abstract verified from the PDF)
- **Davide Fucci, Hakan Erdogmus, Burak Turhan, Markku Oivo, Natalia Juristo**, "A Dissection of the Test-Driven Development Process: Does It Really Matter to Test-First or to Test-Last?", IEEE TSE 2017, arXiv 1611.05994. https://arxiv.org/abs/1611.05994
- **DORA**, "Capabilities: Test automation". https://dora.dev/capabilities/test-automation/

### Key claims
- **Nagappan et al. 2008:** Across 3 Microsoft teams and 1 IBM team, "pre-release defect density of the four products decreased between 40% and 90% relative to similar projects that did not use the TDD practice. Subjectively, the teams experienced a 15–35% increase in initial development time." These are case studies, not controlled experiments.
- **Fucci et al.:** "Quality and productivity improvements were primarily positively associated with the granularity and uniformity." "Sequencing, the order in which test and production code are written, had no important influence." So the benefit is likely to come from small, steady steps, not strictly from writing the test first.
- **DORA:**
  - "Tests should be reliable: … when the tests pass we should be confident the software is releasable." "Don't tolerate flaky tests."
  - Performance improves when developers are "primarily responsible for creating and maintaining suites of automated tests."
  - "Developers should be able to get feedback from automated tests in less than ten minutes," both locally and in CI.
  - Pitfalls:
    - Developers not involved in testing.
    - Uncurated suites, including over-reliance on mocks.
    - The wrong ratio of unit to acceptance tests.
    - Tolerating unreliable tests.
  - Metrics:
    - The share of tests written by developers.
    - Bugs caught per phase, which should shift toward cheaper phases.
    - Time spent fixing acceptance failures.
    - Whether failures indicate real defects: "Test failures always indicate a real defect in the product."
    - Whether all suites run on every trigger.

### A professional-grade suite should show
- [ ] Tests authored with the code and in the same change. Behaviour changes are test-first where practical, in small increments.
- [ ] A gate under 10 minutes for the common path. Slower suites run in tiers with defined triggers.
- [ ] A green result that means releasable, and a red result that always means a real defect, which ties back to the flake policy.
- [ ] The suite is curated: dead, redundant and over-mocked tests are removed. Metrics are tracked, for example where bugs were caught, flake rate and gate time.

---

## Consolidated benchmark: a quick rubric for a Rust project

| Dimension | Evidence to look for | Primary basis |
|---|---|---|
| Shape | A written scope mix with a rationale. Size classes enforced by tooling. Few, justified E2E tests | Fowler; Vocke; Wacker; SWE@G ch. 11; Spotify |
| Unit hygiene | Public-interface tests, state over interaction, no logic in tests, survive refactors | SWE@G ch. 12 |
| Doubles | Real, then fake, then mock. Fakes pass a shared conformance suite with the real implementation. No mocks of foreign crates | SWE@G ch. 13; Freeman et al. 2004; Fowler |
| Contracts | Executable contracts at every wire boundary, checked from both sides. Cross-implementation conformance suite | Robinson; Fowler; Pact; Test262/WPT |
| Generative | Properties, stateful model tests, committed regressions, checked generator distributions | QuickCheck; proptest; Hypothesis |
| Concurrency/distribution | Deterministic simulation with seeds, fault injection, loom for primitives | FDB; VOPR; turmoil; loom; Jepsen |
| Fuzzing | cargo-fuzz on every untrusted-input parser, committed corpora, scheduled runs | libFuzzer; OSS-Fuzz; rust-fuzz |
| Suite strength | Mutation testing on diffs. Coverage used only for discovery | Inozemtseva & Holmes; Just et al.; Petrović et al.; cargo-mutants |
| Flakiness | Measured rate; bounded quarantine; no silent retries; no sleeps; injected clock and RNG | Micco; Luo et al.; Fowler 2011 |
| Formal | Specs for the hardest protocols, model-checked, linked to code by trace validation or shared models | AWS; Cirstea et al.; Davis et al. |
| Durability | Crash and power-loss tests with un-fsynced loss and torn writes, I/O and alloc fault injection, compound faults | ALICE; LazyFS; SQLite |
| Process | Developer-owned tests, a gate under 10 minutes, a regression test per bug, a release checklist | DORA; SQLite; Nagappan; Fucci |

## Unverified or partially verified items (summary)
- Cohn's *Succeeding with Agile* (2009) as the pyramid's origin: attributed via Fowler, book not read.
- The GOOS book's wording "Only mock types that you own". The verified wording is from the 2004 OOPSLA paper by the same authors.
- Meszaros's own definitions: xunitpatterns.com was unreachable, so they were verified via Fowler's quotation.
- The figure of roughly 75% useful mutants in Petrović & Ivanković 2018: secondary citation only.
- FoundationDB `BUGGIFY`: not on the docs page fetched.
- The Elle paper's PVLDB venue.
- The LazyFS and ALICE abstracts' exact numbers came from search snippets and the ADSL page. The full PDFs were not read.
- The CACM 2015 AWS article: the claims were verified from its 2014 tech-report version, whose text may differ slightly.
