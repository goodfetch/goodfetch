//! Real-Chromium integration tests for default-mode `page.aria_snapshot` and
//! `locator.aria_snapshot` (ADRs 0091 and 0121, #2464):
//! - `page.aria_snapshot` with no mode and `mode: "default"` returns
//!   Playwright's YAML text (piercing open shadow roots) with no `[ref=`;
//! - `locator.aria_snapshot` returns its element's subtree, honours `depth`
//!   and `boxes`, reaches closed shadow roots, and enforces strictness;
//! - a Secret canary typed into the page is masked as `%placeholder%` in the
//!   output and Session cookies never appear;
//! - on a virtualized list page, reading `aria_snapshot` leaves the scroll
//!   position unchanged and emits no `ai`-mode count line.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::{self, Network};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache};
use serde_json::{Map, Value, json};

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine, with_handler_page,
};

const CLEAN_UP_HOST: &str = "clean-up.test";
const BOUND_HOST: &str = "2.navigation.test";
const BOUND_DOMAIN: &str = "navigation.test";
const SECRET_RUN: &str = "aria-snapshot-secret";

fn real_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts")
}

/// On a Proving ground page, `page.aria_snapshot` with no mode and with
/// `mode: "default"` returns Playwright's plain accessibility tree text
/// (piercing open shadow roots) and holds no `[ref=`.
/// Covers: operation:page.aria_snapshot
#[test]
fn page_aria_snapshot_default_mode_returns_expected_text_without_refs() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/shadow").await;

        let implicit = program.on_page("page.aria_snapshot", json!({})).await;
        assert!(
            implicit.get("result").is_some(),
            "page.aria_snapshot with no mode failed: {implicit}"
        );
        let snapshot = implicit["result"]["snapshot"]
            .as_str()
            .expect("page.aria_snapshot returns a `snapshot` string");

        assert!(
            !snapshot.contains("[ref="),
            "default mode must not include element references: {snapshot:?}"
        );
        assert!(
            snapshot
                .contains("- main:\n  - heading \"An article with ads in shadow roots\" [level=1]"),
            "expected main landmark and level-1 heading in snapshot:\n{snapshot}"
        );
        assert!(
            snapshot.contains("- paragraph: The article's own text, which a person reads it for, beside ads in its light DOM and in its shadow roots, open and closed."),
            "expected light DOM paragraph in snapshot:\n{snapshot}"
        );
        assert!(
            snapshot.contains("- paragraph: Text in an open root."),
            "expected open shadow root paragraph in snapshot:\n{snapshot}"
        );

        let explicit = program
            .on_page("page.aria_snapshot", json!({ "mode": "default" }))
            .await;
        assert_eq!(
            explicit["result"]["snapshot"].as_str(),
            Some(snapshot),
            "explicit mode: \"default\" must match omitted mode"
        );
    });
}

/// `locator.aria_snapshot` returns only its element's subtree, honours `depth`
/// and `boxes`, reaches elements inside closed shadow roots, and raises
/// `target_not_unique` when ambiguous.
/// Covers: operation:locator.aria_snapshot
#[test]
fn locator_aria_snapshot_returns_subtree_and_honours_depth_and_boxes() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/shadow").await;
        let page = program.page.clone();

        // Populate a deterministic subtree beside a sibling so we can verify
        // subtree scoping, `depth`, `boxes`, links (`/url:`), and strictness.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = `
                            <header><h1>Outside header</h1></header>
                            <section id=\"card\" aria-label=\"Product card\">
                              <h2>Kettle</h2>
                              <ul id=\"specs\">
                                <li><a href=\"https://example.test/manual\">Manual</a></li>
                                <li>Stainless steel</li>
                              </ul>
                              <button class=\"dup\">Buy</button>
                              <button class=\"dup\">Save</button>
                            </section>
                        `;
                    }"
                }),
            )
            .await;

        // 1. Subtree scoping: excludes the sibling header outside `#card`.
        let full = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#card" } }),
            )
            .await;
        assert!(
            full.get("result").is_some(),
            "locator.aria_snapshot failed: {full}"
        );
        let full_text = full["result"]["snapshot"].as_str().unwrap();
        assert!(
            !full_text.contains("[ref="),
            "default mode must not include refs:\n{full_text}"
        );
        assert!(
            !full_text.contains("[box="),
            "boxes omitted must not include [box=:\n{full_text}"
        );
        assert!(
            !full_text.contains("Outside header"),
            "locator.aria_snapshot must exclude siblings outside its element:\n{full_text}"
        );
        assert!(
            full_text.contains("- region \"Product card\":"),
            "expected root region in locator subtree:\n{full_text}"
        );
        assert!(
            full_text.contains("heading \"Kettle\" [level=2]"),
            "expected nested heading:\n{full_text}"
        );
        assert!(
            full_text.contains("link \"Manual\":"),
            "expected nested link:\n{full_text}"
        );
        assert!(
            full_text.contains("- /url: https://example.test/manual"),
            "expected link /url property:\n{full_text}"
        );

        // 2. `depth` honoured: depth 1 includes `list` (depth 1 under `region`),
        //    but omits `listitem` (depth 2) and `link` (depth 3).
        let shallow = program
            .call(
                "locator.aria_snapshot",
                &json!({
                    "locator": { "page_id": page, "selector": "#card" },
                    "depth": 1
                }),
            )
            .await;
        assert!(shallow.get("result").is_some(), "depth=1 failed: {shallow}");
        let shallow_text = shallow["result"]["snapshot"].as_str().unwrap();
        assert!(
            shallow_text.contains("- region \"Product card\":"),
            "depth=1 must include root:\n{shallow_text}"
        );
        assert!(
            shallow_text.contains("  - heading \"Kettle\" [level=2]"),
            "depth=1 must include direct children:\n{shallow_text}"
        );
        assert!(
            shallow_text.contains("  - list"),
            "depth=1 must include direct list child:\n{shallow_text}"
        );
        assert!(
            !shallow_text.contains("listitem") && !shallow_text.contains("Stainless steel"),
            "depth=1 must omit grandchildren below depth 1:\n{shallow_text}"
        );

        // 3. `boxes: true` honoured: appends `[box=x,y,width,height]`.
        let boxed = program
            .call(
                "locator.aria_snapshot",
                &json!({
                    "locator": { "page_id": page, "selector": "#card" },
                    "boxes": true
                }),
            )
            .await;
        assert!(boxed.get("result").is_some(), "boxes=true failed: {boxed}");
        let boxed_text = boxed["result"]["snapshot"].as_str().unwrap();
        assert!(
            boxed_text.contains("[box="),
            "boxes: true must append [box=x,y,width,height]:\n{boxed_text}"
        );
        assert!(
            !boxed_text.contains("[ref="),
            "boxes: true in default mode must still omit [ref=:\n{boxed_text}"
        );

        // 4. Strictness: ambiguous locator raises `target_not_unique`.
        let ambiguous = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".dup" } }),
            )
            .await;
        assert_eq!(
            ambiguous["error"]["data"]["code"],
            json!("target_not_unique"),
            "ambiguous locator.aria_snapshot must fail target_not_unique: {ambiguous}"
        );

        // 5. Closed shadow root: locator.aria_snapshot reaches inside closed
        //    author shadow roots on Chromium (ADR 0121).
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let closed = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        assert!(
            closed.get("result").is_some(),
            "locator.aria_snapshot inside closed shadow root failed: {closed}"
        );
        assert_eq!(
            closed["result"]["snapshot"].as_str(),
            Some("- button \"Closed button\""),
            "unexpected closed shadow root snapshot: {closed}"
        );
    });
}

/// A Secret canary typed into the page via `locator.fill` is masked in both
/// `page.aria_snapshot` and `locator.aria_snapshot` outputs, and Session
/// cookies never appear.
#[test]
fn aria_snapshot_masks_typed_secret_canary_and_omits_cookies() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 2464).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let cookie_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let quote_secret = "p@ss'w0rd99_canary";
    let colon_quote_secret = "my'secret: 12345_canary";
    let multiline_secret = "  line1-secret\nline2\t  \u{00a0}\u{200b}token  ";
    let engine = real_collie_engine(RecordingGate::new());

    let mut base = Map::new();
    base.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "site_token": {
                    "reference": "env:ARIA_SECRET_TOKEN",
                    "domains": [BOUND_DOMAIN]
                },
                "quote_secret": {
                    "reference": "env:ARIA_QUOTE_SECRET",
                    "domains": [BOUND_DOMAIN]
                },
                "colon_quote_secret": {
                    "reference": "env:ARIA_COLON_QUOTE_SECRET",
                    "domains": [BOUND_DOMAIN]
                },
                "multiline_secret": {
                    "reference": "env:ARIA_MULTILINE_SECRET",
                    "domains": [BOUND_DOMAIN]
                }
            }
        }),
    );
    let mut settings_base = base;
    settings_base.insert("timeout".to_owned(), json!({ "action": 500 }));
    let settings = proving_ground_settings(&proving_ground, settings_base);
    let bound_url = proving_ground.url(BOUND_HOST, "/");

    let (page_snap_bytes, locator_snap_bytes, ambiguous_err_bytes) = real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": SECRET_RUN, "settings": settings }),
                )
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": SECRET_RUN }))
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();
            let page = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            client
                .call("page.goto", &json!({ "page_id": page_id, "url": bound_url }))
                .await;
            client
                .call(
                    "session.add_cookies",
                    &json!({
                        "session_id": session_id,
                        "cookies": [{
                            "name": "sid",
                            "value": cookie_canary,
                            "url": bound_url,
                        }]
                    }),
                )
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => {
                            document.body.innerHTML = `
                                <main>
                                    <label for=\"token\">API Token</label>
                                    <input id=\"token\" type=\"text\">
                                    <label for=\"q-in\">Quote In</label>
                                    <input id=\"q-in\" type=\"text\">
                                    <label for=\"cq-in\">Colon Quote In</label>
                                    <input id=\"cq-in\" type=\"text\">
                                    <label for=\"pem\">PEM Secret</label>
                                    <textarea id=\"pem\"></textarea>
                                    <h1 id=\"key-heading\"></h1>
                                    <button id=\"secret-btn\">Go</button>
                                    <button class=\"secret-dup\"></button>
                                    <button class=\"secret-dup\">Other</button>
                                </main>
                            `;
                        }"
                    }),
                )
                .await;
            for (selector, secret_name) in [
                ("#token", "site_token"),
                ("#q-in", "quote_secret"),
                ("#cq-in", "colon_quote_secret"),
                ("#pem", "multiline_secret"),
            ] {
                client
                    .call(
                        "locator.fill",
                        &json!({
                            "locator": { "page_id": page_id, "selector": selector },
                            "value": "",
                            "secret": secret_name,
                        }),
                    )
                    .await;
            }
            // Mirror the resolved secrets into a YAML-quoted heading key, an
            // aria-label, and an ambiguous button whose secret straddles index 40.
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => {
                            const tok = document.getElementById('token').value;
                            const q = document.getElementById('q-in').value;
                            const cq = document.getElementById('cq-in').value;
                            document.getElementById('key-heading').textContent = 'API Key: ' + q;
                            document.getElementById('secret-btn').setAttribute('aria-label', cq);
                            document.querySelector('.secret-dup').textContent =
                                '01234567890123456789012345678901234' + tok;
                        }"
                    }),
                )
                .await;

            let page_snap = client
                .call("page.aria_snapshot", &json!({ "page_id": page_id }))
                .await;
            let page_text = page_snap["snapshot"].as_str().unwrap();
            assert!(
                page_text.contains("- textbox \"API Token\": \"%site_token%\""),
                "page.aria_snapshot must quote masked %placeholder% scalar for valid YAML 1.2:\n{page_text}"
            );
            assert!(
                page_text.contains("- 'heading \"API Key: %quote_secret%\" [level=1]'"),
                "page.aria_snapshot must mask single-quote secret inside YAML-quoted key:\n{page_text}"
            );
            assert!(
                page_text.contains("- button \"%colon_quote_secret%\""),
                "page.aria_snapshot must mask colon+quote secret in aria-label:\n{page_text}"
            );
            assert!(
                page_text.contains("- textbox \"PEM Secret\": \"%multiline_secret%\""),
                "page.aria_snapshot must mask multiline/whitespace/ZWSP secret in textarea:\n{page_text}"
            );
            for forbidden in [
                secret_value.as_str(),
                cookie_canary.as_str(),
                quote_secret,
                "p@ss",
                "w0rd99",
                colon_quote_secret,
                "my'secret",
                "12345_canary",
                multiline_secret,
                "line1-secret",
                "line2",
            ] {
                assert!(
                    !page_text.contains(forbidden),
                    "page.aria_snapshot leaked `{forbidden}`:\n{page_text}"
                );
            }

            let locator_snap = client
                .call(
                    "locator.aria_snapshot",
                    &json!({ "locator": { "page_id": page_id, "selector": "#token" } }),
                )
                .await;
            let locator_text = locator_snap["snapshot"].as_str().unwrap();
            assert!(
                locator_text.contains("- textbox \"API Token\": \"%site_token%\""),
                "locator.aria_snapshot must mask and YAML-quote the typed Secret canary:\n{locator_text}"
            );
            assert!(
                !locator_text.contains(&secret_value),
                "locator.aria_snapshot leaked the Secret canary!"
            );

            // Ambiguous locator with a secret straddling index 40 must mask
            // before truncation so no unmaskable prefix leaks in target_not_unique.
            let ambiguous = client
                .ask(
                    "locator.aria_snapshot",
                    &json!({ "locator": { "page_id": page_id, "selector": ".secret-dup" } }),
                )
                .await;
            assert_eq!(
                ambiguous["error"]["data"]["code"],
                json!("target_not_unique"),
                "expected target_not_unique on .secret-dup: {ambiguous}"
            );
            let ambiguous_json = ambiguous.to_string();
            let secret_prefix = &secret_value[..6];
            assert!(
                !ambiguous_json.contains(secret_prefix),
                "target_not_unique leaked straddling secret prefix `{secret_prefix}`: {ambiguous_json}"
            );

            client
                .call("run.finish", &json!({ "run_id": SECRET_RUN }))
                .await;
            client.close().await;
            (
                page_snap.to_string().into_bytes(),
                locator_snap.to_string().into_bytes(),
                ambiguous_json.into_bytes(),
            )
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("ARIA_SECRET_TOKEN".into(), secret_value.clone().into());
        deps.environment
            .insert("ARIA_QUOTE_SECRET".into(), quote_secret.into());
        deps.environment
            .insert("ARIA_COLON_QUOTE_SECRET".into(), colon_quote_secret.into());
        deps.environment
            .insert("ARIA_MULTILINE_SECRET".into(), multiline_secret.into());
        let (ended, out) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        out
    });

    let leaks = canaries
        .leaks(&[
            Output::Read {
                name: "page_aria_snapshot",
                bytes: &page_snap_bytes,
            },
            Output::Read {
                name: "locator_aria_snapshot",
                bytes: &locator_snap_bytes,
            },
            Output::Read {
                name: "locator_aria_snapshot_ambiguous",
                bytes: &ambiguous_err_bytes,
            },
        ])
        .expect("canary scan succeeds");
    assert!(
        leaks.is_empty(),
        "canary leaked in aria_snapshot: {leaks:?}"
    );
}

/// On a virtualized list of 1,000 rows (`aria-rowcount="1000"`), neither
/// `page.aria_snapshot` nor `locator.aria_snapshot` scrolls the window or the
/// list container, only rendered rows appear, and no `ai`-mode count line is
/// emitted (ADR 0121).
#[test]
fn aria_snapshot_does_not_scroll_virtualized_list() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/shadow").await;
        let page = program.page.clone();

        // Mount a 1,000-row virtualized grid that only renders rows near its
        // current scroll offset and declares `aria-rowcount="1000"`.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '';
                        const scroller = document.createElement('div');
                        scroller.id = 'scroller';
                        scroller.style.cssText = 'height: 240px; overflow-y: auto; border: 1px solid #ccc;';
                        const grid = document.createElement('div');
                        grid.id = 'vlist';
                        grid.setAttribute('role', 'grid');
                        grid.setAttribute('aria-rowcount', '1000');
                        grid.style.cssText = 'position: relative; height: 24000px;';
                        scroller.append(grid);
                        document.body.append(scroller);
                        const spacer = document.createElement('div');
                        spacer.style.height = '2000px';
                        document.body.append(spacer);
                        const ROW_HEIGHT = 24;
                        const render = () => {
                            const from = Math.max(0, Math.floor(scroller.scrollTop / ROW_HEIGHT));
                            const to = Math.min(1000, from + 12);
                            const rows = [];
                            for (let i = from; i < to; i += 1) {
                                const row = document.createElement('div');
                                row.setAttribute('role', 'row');
                                row.setAttribute('aria-rowindex', String(i + 1));
                                row.style.cssText = `position: absolute; top: ${i * ROW_HEIGHT}px; height: ${ROW_HEIGHT}px;`;
                                const cell = document.createElement('span');
                                cell.setAttribute('role', 'gridcell');
                                cell.textContent = `Row ${i + 1}`;
                                row.append(cell);
                                rows.push(row);
                            }
                            grid.replaceChildren(...rows);
                        };
                        scroller.addEventListener('scroll', render);
                        render();
                    }"
                }),
            )
            .await;

        let read_scroll = async |program: &mut crate::handler_page::Program| -> Value {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({ scrollY: window.scrollY, scrollTop: document.getElementById('scroller').scrollTop })"
                    }),
                )
                .await["result"]["value"]
                .clone()
        };

        // At scroll position (0, 0): read both page and locator snapshots.
        let before_top = read_scroll(program).await;
        assert_eq!(before_top, json!({ "scrollY": 0, "scrollTop": 0 }));

        let page_snap = program.on_page("page.aria_snapshot", json!({})).await;
        let page_text = page_snap["result"]["snapshot"].as_str().unwrap();
        assert!(
            page_text.contains("Row 1"),
            "expected top rendered row:\n{page_text}"
        );
        assert!(
            !page_text.contains("Row 500") && !page_text.contains("Row 1000"),
            "virtualized unrendered rows must not appear:\n{page_text}"
        );
        assert!(
            !page_text.contains("1000") && !page_text.contains("[ref="),
            "default mode must not include ai-mode count lines or refs:\n{page_text}"
        );
        assert_eq!(
            read_scroll(program).await,
            before_top,
            "page.aria_snapshot must not change scroll position at top"
        );

        let loc_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#vlist" } }),
            )
            .await;
        let loc_text = loc_snap["result"]["snapshot"].as_str().unwrap();
        assert!(
            loc_text.contains("Row 1"),
            "expected rendered row in locator snapshot:\n{loc_text}"
        );
        assert_eq!(
            read_scroll(program).await,
            before_top,
            "locator.aria_snapshot must not change scroll position at top"
        );

        // Now scroll both window and container to a non-zero offset and verify
        // both snapshots preserve the exact non-zero scroll coordinates.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        window.scrollTo(0, 120);
                        const scroller = document.getElementById('scroller');
                        scroller.scrollTop = 2400;
                        scroller.dispatchEvent(new Event('scroll'));
                    }"
                }),
            )
            .await;
        let before_mid = read_scroll(program).await;
        assert_eq!(before_mid, json!({ "scrollY": 120, "scrollTop": 2400 }));

        let mid_snap = program.on_page("page.aria_snapshot", json!({})).await;
        let mid_text = mid_snap["result"]["snapshot"].as_str().unwrap();
        assert!(
            mid_text.contains("Row 101"),
            "expected mid-window rendered row:\n{mid_text}"
        );
        assert_eq!(
            read_scroll(program).await,
            before_mid,
            "page.aria_snapshot must preserve non-zero scroll position"
        );

        let mid_loc = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#vlist" } }),
            )
            .await;
        assert!(
            mid_loc.get("result").is_some(),
            "mid locator snapshot failed: {mid_loc}"
        );
        assert_eq!(
            read_scroll(program).await,
            before_mid,
            "locator.aria_snapshot must preserve non-zero scroll position"
        );
    });
}

/// Regression tests for shadow DOM flat-tree traversal (unslotted light DOM
/// exclusion, closed-shadow `<slot>` ordering, hidden shadow host detection,
/// closed-shadow host subtree + cross-boundary strictness), password input
/// redaction under explicit `role="textbox"`, `contenteditable` textboxes, and
/// `depth: 0` suppression of depth-1 property/text lines (#2464).
#[test]
fn aria_snapshot_shadow_dom_controls_and_depth_zero() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/shadow").await;
        let page = program.page.clone();

        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '';

                        // 1. Open shadow host without <slot>: unslotted light-DOM child must not appear.
                        const openNoSlot = document.createElement('div');
                        openNoSlot.id = 'open-noslot';
                        openNoSlot.innerHTML = '<button>Invisible open unslotted</button>';
                        const openSr = openNoSlot.attachShadow({ mode: 'open' });
                        openSr.innerHTML = '<button>Visible open shadow</button>';
                        document.body.append(openNoSlot);

                        // 2. Closed shadow host without <slot>: subtree must appear on host locator,
                        //    unslotted light-DOM child must not appear.
                        const closedNoSlot = document.createElement('div');
                        closedNoSlot.id = 'closed-noslot';
                        closedNoSlot.innerHTML = '<button>Invisible closed unslotted</button>';
                        const closedSr = closedNoSlot.attachShadow({ mode: 'closed' });
                        closedSr.innerHTML = '<button>Visible closed shadow</button>';
                        document.body.append(closedNoSlot);

                        // 3. Closed shadow host with <slot>: slotted light DOM must appear in slot order.
                        const closedSlotted = document.createElement('div');
                        closedSlotted.id = 'closed-slotted';
                        closedSlotted.innerHTML = '<button>Slotted middle</button>';
                        const closedSlotSr = closedSlotted.attachShadow({ mode: 'closed' });
                        closedSlotSr.innerHTML = '<p>Before slot</p><slot></slot><p>After slot</p>';
                        document.body.append(closedSlotted);

                        // 4. Hidden shadow hosts (display:none, hidden, inert, aria-hidden) with direct ShadowRoot children.
                        for (const [id, hide] of [
                            ['hide-display', (el) => { el.style.display = 'none'; }],
                            ['hide-attr', (el) => { el.hidden = true; }],
                            ['hide-inert', (el) => { el.setAttribute('inert', ''); }],
                            ['hide-aria', (el) => { el.setAttribute('aria-hidden', 'true'); }],
                        ]) {
                            const host = document.createElement('div');
                            host.id = id;
                            hide(host);
                            const sr = host.attachShadow({ mode: id === 'hide-aria' ? 'closed' : 'open' });
                            sr.innerHTML = `<button id=\"${id}-btn\">Hidden shadow btn</button>`;
                            document.body.append(host);
                        }

                        // 5. <input type=\"password\" role=\"textbox\"> must not expose value.
                        const pw = document.createElement('input');
                        pw.id = 'pw-explicit';
                        pw.type = 'password';
                        pw.setAttribute('role', 'textbox');
                        pw.setAttribute('aria-label', 'Secret password');
                        pw.value = 'TopSecretPass123!';
                        document.body.append(pw);

                        // 6. Non-input role=\"textbox\" contenteditable must preserve text.
                        const ce = document.createElement('div');
                        ce.id = 'ce-box';
                        ce.setAttribute('role', 'textbox');
                        ce.setAttribute('contenteditable', 'true');
                        ce.setAttribute('aria-label', 'Editor');
                        ce.textContent = 'Hello contenteditable';
                        document.body.append(ce);

                        // 7. Cross-boundary strictness: 1 light match + 1 closed-shadow match.
                        const lightDup = document.createElement('button');
                        lightDup.className = 'cross-dup';
                        lightDup.textContent = 'Light dup';
                        document.body.append(lightDup);
                        const dupHost = document.createElement('div');
                        const dupSr = dupHost.attachShadow({ mode: 'closed' });
                        dupSr.innerHTML = '<button class=\"cross-dup\">Closed dup</button>';
                        document.body.append(dupHost);

                        // 8. depth: 0 test elements (link with href, textbox with placeholder + value).
                        const link = document.createElement('a');
                        link.id = 'd0-link';
                        link.href = 'https://example.test/manual';
                        link.textContent = 'Manual';
                        document.body.append(link);

                        const email = document.createElement('input');
                        email.id = 'd0-email';
                        email.type = 'text';
                        email.setAttribute('aria-label', 'Email');
                        email.setAttribute('placeholder', 'you@example.test');
                        email.value = 'alice@example.test';
                        document.body.append(email);
                    }"
                }),
            )
            .await;

        // 1. Open shadow host without <slot>.
        let open_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#open-noslot" } }),
            )
            .await;
        let open_text = open_snap["result"]["snapshot"].as_str().unwrap();
        assert_eq!(open_text, "- button \"Visible open shadow\"");

        // 2. Closed shadow host without <slot> (also proves host locator syncs closed subtree).
        let closed_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#closed-noslot" } }),
            )
            .await;
        let closed_text = closed_snap["result"]["snapshot"].as_str().unwrap();
        assert_eq!(closed_text, "- button \"Visible closed shadow\"");

        // 3. Closed shadow host with <slot>: exact flat-tree order, no duplicate.
        let slotted_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#closed-slotted" } }),
            )
            .await;
        let slotted_text = slotted_snap["result"]["snapshot"].as_str().unwrap();
        assert_eq!(
            slotted_text,
            concat!(
                "- paragraph: Before slot\n",
                "- button \"Slotted middle\"\n",
                "- paragraph: After slot"
            )
        );

        // 4. Direct children of hidden open & closed shadow hosts render empty.
        for btn_id in [
            "#hide-display-btn",
            "#hide-attr-btn",
            "#hide-inert-btn",
            "#hide-aria-btn",
        ] {
            let hidden_snap = program
                .call(
                    "locator.aria_snapshot",
                    &json!({ "locator": { "page_id": page, "selector": btn_id } }),
                )
                .await;
            assert_eq!(
                hidden_snap["result"]["snapshot"].as_str(),
                Some(""),
                "direct child {btn_id} of hidden shadow host must render empty: {hidden_snap}"
            );
        }

        // 5. <input type="password" role="textbox"> omits password value.
        let pw_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#pw-explicit" } }),
            )
            .await;
        let pw_text = pw_snap["result"]["snapshot"].as_str().unwrap();
        assert_eq!(pw_text, "- textbox \"Secret password\"");
        assert!(!pw_text.contains("TopSecretPass123!"));

        // 6. <div role="textbox" contenteditable="true"> preserves text.
        let ce_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#ce-box" } }),
            )
            .await;
        assert_eq!(
            ce_snap["result"]["snapshot"].as_str(),
            Some("- textbox \"Editor\": Hello contenteditable")
        );

        // 7. Cross-boundary strictness: 1 light match + 1 closed-shadow match -> target_not_unique.
        let cross_dup = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".cross-dup" } }),
            )
            .await;
        assert_eq!(
            cross_dup["error"]["data"]["code"],
            json!("target_not_unique"),
            "1 light + 1 closed-shadow match must raise target_not_unique: {cross_dup}"
        );

        // 8. depth: 0 suppresses depth-1 /url, /placeholder, and - text lines.
        let d0_link = program
            .call(
                "locator.aria_snapshot",
                &json!({
                    "locator": { "page_id": page, "selector": "#d0-link" },
                    "depth": 0
                }),
            )
            .await;
        assert_eq!(
            d0_link["result"]["snapshot"].as_str(),
            Some("- link \"Manual\"")
        );

        let d0_email = program
            .call(
                "locator.aria_snapshot",
                &json!({
                    "locator": { "page_id": page, "selector": "#d0-email" },
                    "depth": 0
                }),
            )
            .await;
        assert_eq!(
            d0_email["result"]["snapshot"].as_str(),
            Some("- textbox \"Email\": alice@example.test")
        );
    });
}
