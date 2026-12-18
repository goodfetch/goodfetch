//! The page suite's Consent prompt cases (ADR 0048, ticket #717) on the
//! Proving ground's `consent.test` pages, on Chromium: prompts modelled on
//! OneTrust, Cookiebot, Didomi, Usercentrics (in shadow DOM), Sourcepoint
//! (in a cross-origin frame), Quantcast, TrustArc, Google's consent page and
//! Axeptio are refused through trusted clicks; a prompt no rule knows is
//! refused in twelve languages, in the page and in a cross-origin frame,
//! when it appears late and on a route change; a notice with no refusal is
//! hidden by a sheet the page cannot list; the page's own
//! `HTMLElement.prototype.click` hook never sees the runner's clicks, and no
//! `autoconsent-*` element is ever put in a page; `Runtime` is never
//! enabled, a vendor's own API is called in the main world and an isolated
//! snippet never touches it; `consent.handling: detect` leaves prompts
//! alone; and under `consent.handling: off` nothing of the runner is
//! registered or started and no cosmetic rule acts, while the Filter lists
//! still block (#2434). Each is judged by the requests the pages report to the Proving
//! ground and by the Run trace the engine writes, its Provenance log
//! among it. The consent wall cases (tickets #718 and #859) are `walls`'.

use std::time::Duration;

use goodfetch_protocol::home::{RUN_TRACE_CDP_COMMANDS, RUN_TRACE_PROVENANCE};
use goodfetch_protocol::page::functions::PAGE_EVALUATE;
use goodfetch_protocol::page::session::{RUN_NEW_SESSION, SESSION_NEW_PAGE};
use goodfetch_protocol::page::{PAGE_FORMATS, PAGE_GOTO, PageOpened};
use goodfetch_protocol::run::RUN_FINISH;
use goodfetch_protocol::run::warning::GPC_FORCED;
use serde_json::{Value, json};

use super::clean_up::{self, AD, ANNOYANCE, TRACKER};
use super::navigation::call;
use super::run_trace::commands_logged;
use super::{Checks, Site, new_page, poll, run_trace, start_run};
use crate::protocol::connection::{Connection, Gone};

pub(super) mod walls;

/// The host the pages are served on.
pub(super) const HOST: &str = "consent.test";

/// The host of the framed prompts, another site.
pub(super) const FRAME_HOST: &str = "consent-frame.test";

/// How long a case waits for a page to report an answer.
const ANSWER_WAIT: Duration = Duration::from_secs(20);

/// The vendors whose prompts the pages model, each with the answer their
/// refusal reports: Cookiebot's is its own API's `withdraw()`.
const VENDORS: [(&str, &str); 10] = [
    ("onetrust", "reject"),
    ("cookiebot", "withdraw"),
    ("didomi", "reject"),
    ("usercentrics", "reject"),
    ("sourcepoint", "reject"),
    ("quantcast", "reject"),
    ("trustarc", "reject"),
    ("google", "reject"),
    ("axeptio", "reject"),
    ("tiktok", "reject"),
];

/// The languages of the prompt no rule knows.
const LANGUAGES: [&str; 12] = [
    "en", "fr", "de", "nl", "es", "it", "pl", "ru", "ja", "ca", "eu", "gl",
];

/// One Consent prompt case of the page suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    Vendors,
    Languages,
    LateAndRouteChange,
    Notice,
    Overrides,
    Worlds,
    Detect,
    Off,
    CookieLeftover,
    Gpc,
    Walls,
    WallsAtOnce,
    WallsDetect,
    Accepted,
    WallSettings,
    Offered,
}

impl Case {
    /// The case a suite's case ID names.
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "prompts-modelled-on-each-vendor-are-refused-through-trusted-clicks" => Self::Vendors,
            "a-prompt-no-rule-knows-is-refused-in-twelve-languages-in-the-page-and-in-a-cross-origin-frame" => {
                Self::Languages
            }
            "a-prompt-that-appears-late-or-on-a-route-change-is-refused" => {
                Self::LateAndRouteChange
            }
            "a-prompt-with-no-refusal-that-leaves-the-content-readable-is-hidden" => Self::Notice,
            "the-pages-own-click-hook-never-sees-the-runners-clicks-and-no-autoconsent-element-is-left" => {
                Self::Overrides
            }
            "runtime-is-never-enabled-and-a-snippets-world-is-as-the-snippet-table-says" => {
                Self::Worlds
            }
            "consent-handling-detect-leaves-prompts-alone" => Self::Detect,
            "consent-handling-off-registers-no-runner-and-no-cosmetic-rule-acts" => Self::Off,
            "cookie-section-rules-remove-leftover-notices-from-extraction-without-blocking-or-live-hiding" => {
                Self::CookieLeftover
            }
            "global-privacy-control-follows-the-presented-browser-and-forces-only-with-its-own-browser" => {
                Self::Gpc
            }
            "a-notice-is-hidden-and-a-wall-raises-blocked-with-consent-required-and-is-never-answered" => {
                Self::Walls
            }
            "with-consent-handling-detect-the-wall-test-still-raises-blocked" => Self::WallsDetect,
            "a-walls-navigation-raises-it-before-any-call-reads-the-page-even-one-a-filter-list-would-hide" => {
                Self::WallsAtOnce
            }
            "on-a-domain-in-consent-domains-the-wall-is-accepted-and-provenance-records-the-acceptance" => {
                Self::Accepted
            }
            "a-run-widening-consent-domains-is-setting-locked-and-on-wall-ask-is-unavailable-until-the-human-pause" => {
                Self::WallSettings
            }
            "a-domain-whose-consent-wall-a-run-left-is-offered-in-needs-you-for-consent-domains" => {
                Self::Offered
            }
            _ => return None,
        })
    }

    /// Runs the case on the open Connection to the engine whose Goodfetch
    /// home is `home`, against `site`.
    pub(crate) fn run(
        self,
        connection: &mut Connection,
        home: Option<&str>,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        match self {
            Self::Vendors => vendors(connection, site, checks),
            Self::Languages => languages(connection, site, checks),
            Self::LateAndRouteChange => late_and_route_change(connection, site, checks),
            Self::Notice => notice(connection, home, site, checks),
            Self::Overrides => overrides(connection, site, checks),
            Self::Worlds => worlds(connection, home, site, checks),
            Self::Detect => detect(connection, home, site, checks),
            Self::Off => off(connection, home, site, checks),
            Self::CookieLeftover => cookie_leftover(connection, home, site, checks),
            Self::Gpc => gpc(connection, site, checks),
            Self::Walls => walls::walls(connection, home, site, checks),
            Self::WallsAtOnce => walls::walls_at_once(connection, site, checks),
            Self::WallsDetect => walls::walls_detect(connection, home, site, checks),
            Self::Accepted => walls::accepted(connection, home, site, checks),
            Self::WallSettings => walls::settings(connection, site, checks),
            Self::Offered => walls::offered(connection, site, checks),
        }
    }
}

/// The query parameters of each report the pages sent to `path`.
fn reports(site: &Site, path: &str) -> Vec<Vec<(String, String)>> {
    site.received_requests()
        .of_the_case()
        .filter(|request| [HOST, FRAME_HOST].contains(&request.host.as_str()))
        .filter_map(|request| {
            let (target, query) = request.target.split_once('?')?;
            (target == path).then(|| {
                query
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect()
            })
        })
        .collect()
}

/// How many reports to `path` carry every one of `wanted`.
fn count(site: &Site, path: &str, wanted: &[(&str, &str)]) -> usize {
    reports(site, path)
        .iter()
        .filter(|report| {
            wanted
                .iter()
                .all(|(name, value)| report.iter().any(|(n, v)| n == name && v == value))
        })
        .count()
}

/// Waits until more than `before` reports to `path` carry `wanted`, or
/// `wait` passes; whether they did.
fn arrives(
    site: &Site,
    path: &str,
    wanted: &[(&str, &str)],
    before: usize,
    wait: Duration,
) -> bool {
    let counted = poll::until(
        wait,
        Duration::from_millis(200),
        || count(site, path, wanted),
        |counted| *counted > before,
    );
    counted > before
}

/// Starts the Run `run_id` with `settings` and opens its page.
fn open(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    settings: &Value,
    checks: &mut Checks,
) -> Result<Option<PageOpened>, Gone> {
    start_run(connection, site, run_id, settings, checks)?;
    new_page(connection, run_id, checks)
}

/// `page.goto` on `page` to `path` on the pages' host; whether it answered.
fn visit(
    connection: &mut Connection,
    site: &Site,
    page: &PageOpened,
    path: &str,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let url = site.named_url(HOST, path);
    let answer = call(
        connection,
        PAGE_GOTO.name,
        &json!(page.page_id),
        &json!({ "url": url }),
    )?;
    checks.check(
        format!("the `goto` to {path} answers its response"),
        answer["result"]["response"]["status"] == json!(200),
    );
    Ok(())
}

/// Lets the Run `run_id` finish.
fn finish(connection: &mut Connection, run_id: &str) -> Result<(), Gone> {
    let id = connection.request(RUN_FINISH.name, &json!({ "run_id": run_id }))?;
    connection.browser_answer(id).map(drop)
}

/// Visits `path` and checks that the prompt reporting as `vendor` is
/// refused with `answer` through a trusted click, or its own API, and never
/// accepted.
fn refused(
    connection: &mut Connection,
    site: &Site,
    page: &PageOpened,
    (path, vendor, answer): (&str, &str, &str),
    checks: &mut Checks,
) -> Result<(), Gone> {
    let wanted: &[(&str, &str)] = if answer == "reject" {
        &[("vendor", vendor), ("answer", answer), ("trusted", "true")]
    } else {
        &[("vendor", vendor), ("answer", answer)]
    };
    let before = count(site, "/consent/answered", wanted);
    visit(connection, site, page, path, checks)?;
    checks.check(
        format!("{vendor}'s prompt at {path} is refused ({answer})"),
        arrives(site, "/consent/answered", wanted, before, ANSWER_WAIT),
    );
    checks.check(
        format!("{vendor}'s prompt is never accepted"),
        count(
            site,
            "/consent/answered",
            &[("vendor", vendor), ("answer", "accept")],
        ) == 0,
    );
    Ok(())
}

/// Each vendor's prompt is refused: OneTrust's, Didomi's, Quantcast's,
/// TrustArc's, Google's and Axeptio's by a trusted click on their refusal,
/// Usercentrics' and TikTok's in a shadow root, Sourcepoint's in a
/// cross-origin frame, and Cookiebot's through its own API.
fn vendors(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-consent-vendors";
    let Some(page) = open(connection, site, run_id, &json!({}), checks)? else {
        return finish(connection, run_id);
    };
    for (vendor, answer) in VENDORS {
        refused(
            connection,
            site,
            &page,
            (&format!("/vendor/{vendor}"), vendor, answer),
            checks,
        )?;
    }
    finish(connection, run_id)
}

/// The prompt no rule knows is refused in each of twelve languages, in the
/// page and from a cross-origin frame.
fn languages(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-consent-languages";
    let Some(page) = open(connection, site, run_id, &json!({}), checks)? else {
        return finish(connection, run_id);
    };
    for language in LANGUAGES {
        refused(
            connection,
            site,
            &page,
            (
                &format!("/heuristic/{language}"),
                &format!("heuristic-{language}"),
                "reject",
            ),
            checks,
        )?;
        refused(
            connection,
            site,
            &page,
            (
                &format!("/framed/{language}"),
                &format!("framed-{language}"),
                "reject",
            ),
            checks,
        )?;
    }
    finish(connection, run_id)
}

/// A prompt shown 3 s after the page loaded, and one shown on a single-page
/// app's next route, are refused.
fn late_and_route_change(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-late";
    let Some(page) = open(connection, site, run_id, &json!({}), checks)? else {
        return finish(connection, run_id);
    };
    refused(connection, site, &page, ("/late", "late", "reject"), checks)?;
    refused(connection, site, &page, ("/spa", "spa", "reject"), checks)?;
    finish(connection, run_id)
}

/// A notice with only an acknowledgement is no longer shown, though the
/// page's `document.styleSheets` lists no sheet, and nothing answers it;
/// the runner's rule and live hiding's share the document's one hiding
/// sheet, made by a single `CSS.createStyleSheet`.
fn notice(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-notice";
    let Some(page) = open(connection, site, run_id, &commands_logged(), checks)? else {
        return finish(connection, run_id);
    };
    let hidden: &[(&str, &str)] = &[("vendor", "notice"), ("visible", "false"), ("sheets", "0")];
    let before = count(site, "/consent/notice", hidden);
    visit(connection, site, &page, "/notice", checks)?;
    checks.check(
        "the notice is hidden by a sheet the page's `document.styleSheets` does not list",
        arrives(site, "/consent/notice", hidden, before, ANSWER_WAIT),
    );
    checks.check(
        "nothing answered the notice",
        count(site, "/consent/answered", &[("vendor", "notice")]) == 0,
    );
    let formats = call(
        connection,
        PAGE_FORMATS.name,
        &json!(page.page_id),
        &json!({ "formats": { "markdown": true } }),
    )?;
    let markdown = formats["result"]["markdown"].as_str().unwrap_or_default();
    checks.check(
        "the hidden notice's text is absent from the page's Markdown, and its own text is there",
        !markdown.contains("This website uses cookies") && markdown.contains("The article's text"),
    );
    finish(connection, run_id)?;
    let made = checks
        .run_trace(run_trace::lines(home, run_id, RUN_TRACE_CDP_COMMANDS))
        .iter()
        .filter(|line| line["method"] == json!("CSS.createStyleSheet"))
        .count();
    checks.check(
        format!(
            "the notice's document has one hiding sheet, live hiding's and the runner's ({made} made)"
        ),
        made == 1,
    );
    Ok(())
}

/// TikTok's rule clicks its refusal with `element.click()`, which the
/// runner's override in its own world sends to the guard: the click is
/// trusted and the page's own `HTMLElement.prototype.click` hook never sees
/// it, nor any other runner click; and no page was ever given an
/// `autoconsent-*` element.
fn overrides(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-consent-overrides";
    let Some(page) = open(connection, site, run_id, &json!({}), checks)? else {
        return finish(connection, run_id);
    };
    refused(
        connection,
        site,
        &page,
        ("/vendor/tiktok", "tiktok", "reject"),
        checks,
    )?;
    checks.check(
        "no page's own click hook saw a click of the runner",
        reports(site, "/consent/hooked").is_empty(),
    );
    checks.check(
        "no page was given an `autoconsent-*` element",
        reports(site, "/consent/leftover").is_empty(),
    );
    finish(connection, run_id)
}

/// Cookiebot's refusal calls its own `Cookiebot.withdraw()`, a page
/// global, in the main world through `DOM.resolveNode`; Moove's snippet
/// unticks its performance cookies from the isolated world, where the
/// page's own `checked` setter never runs; `Runtime` is never enabled;
/// and the Run trace records both refusals with their rules.
fn worlds(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-worlds";
    let Some(page) = open(connection, site, run_id, &commands_logged(), checks)? else {
        return finish(connection, run_id);
    };
    let closed = count(site, "/consent/closed", &[("vendor", "cookiebot")]);
    refused(
        connection,
        site,
        &page,
        ("/vendor/cookiebot", "cookiebot", "withdraw"),
        checks,
    )?;
    checks.check(
        "Cookiebot's own `hide()` closed its dialog, from the main world",
        arrives(
            site,
            "/consent/closed",
            &[("vendor", "cookiebot")],
            closed,
            ANSWER_WAIT,
        ),
    );
    let saved: &[(&str, &str)] = &[
        ("vendor", "moove"),
        ("answer", "save"),
        ("trusted", "true"),
        ("performance", "false"),
        ("hooks", "0"),
    ];
    let before = count(site, "/consent/answered", saved);
    visit(connection, site, &page, "/vendor/moove", checks)?;
    checks.check(
        "Moove's snippet unticked its performance cookies from the isolated world, the page's own setter never running",
        arrives(site, "/consent/answered", saved, before, ANSWER_WAIT),
    );
    finish(connection, run_id)?;
    let commands = checks.run_trace(run_trace::lines(home, run_id, RUN_TRACE_CDP_COMMANDS));
    let sent = |method: &str| commands.iter().any(|line| line["method"] == json!(method));
    checks.check("`Runtime.enable` was never sent", !sent("Runtime.enable"));
    checks.check(
        "the main-world snippet went through `DOM.resolveNode`",
        sent("DOM.resolveNode"),
    );
    let outcomes = checks.run_trace(run_trace::lines(home, run_id, RUN_TRACE_PROVENANCE));
    for rule in ["Cybotcookiebot", "Moove"] {
        checks.check(
            format!("Provenance records {rule}'s prompt refused"),
            outcomes.iter().any(|line| {
                line["action"] == json!("consent")
                    && line["rule"] == json!(rule)
                    && line["answer"] == json!("refused")
            }),
        );
    }
    Ok(())
}

/// With `consent.handling: detect`, the runner only looks: Provenance
/// records OneTrust's prompt left, a state the engine names, and no answer
/// came, read once the Run finished, which ends its pages, never after a
/// fixed wait. The wall test, which still runs, is `walls`'.
fn detect(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-detect";
    let settings = json!({ "consent": { "handling": "detect" } });
    let Some(page) = open(connection, site, run_id, &settings, checks)? else {
        return finish(connection, run_id);
    };
    let before = count(site, "/consent/answered", &[("vendor", "onetrust")]);
    visit(connection, site, &page, "/vendor/onetrust", checks)?;
    let left = checks.run_trace(walls::recorded(
        home,
        run_id,
        &page,
        ("/vendor/onetrust", "left"),
    ));
    finish(connection, run_id)?;
    checks.check(
        "with `consent.handling: detect`, Provenance records OneTrust's prompt left",
        left.is_some(),
    );
    checks.check(
        "with `consent.handling: detect`, nothing answered the prompt",
        count(site, "/consent/answered", &[("vendor", "onetrust")]) == before,
    );
    Ok(())
}

/// The CDP methods the `off` case counts in a Run's command log: the
/// page's new-document scripts, where the runner's bundle is registered;
/// the runner's start in each new document, its world, its binding and its
/// call; and the `DOM` and `CSS` domains, which live hiding and the
/// runner's hiding enable.
const OFF_METHODS: [&str; 6] = [
    "Page.addScriptToEvaluateOnNewDocument",
    "Page.createIsolatedWorld",
    "Runtime.addBinding",
    "Runtime.callFunctionOn",
    "DOM.enable",
    "CSS.enable",
];

/// With `consent.handling: off`, nothing of the runner is registered or
/// started, no cosmetic rule acts and the Filter lists still block (#2434):
/// what the browser is sent ([`off_sends`]), and what a wall then shows
/// ([`off_wall`]).
fn off(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    off_sends(connection, home, site, checks)?;
    off_wall(connection, home, site, checks)
}

/// Two Runs open the Clean-up `/ads` page alike, the first under `detect`
/// as the control: under `off` the page's opening registers no more
/// new-document scripts than under `detect` (only the guard marker when
/// `detect` combines the guard marker with the runner bundle per #4054, or
/// one fewer when registered separately), no document adds the runner's
/// binding, makes its world or calls its start, neither `DOM` nor `CSS` is enabled, and the
/// ad, the tracker and the annoyance still never reach the Proving ground.
fn off_sends(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let mut sent = [[0; OFF_METHODS.len()]; 2];
    for (handling, counted) in ["detect", "off"].into_iter().zip(&mut sent) {
        let run_id = format!("conformance-consent-off-{handling}");
        let mut settings = commands_logged();
        settings["consent"] = json!({ "handling": handling });
        let Some(page) = open(connection, site, &run_id, &settings, checks)? else {
            return finish(connection, &run_id);
        };
        let before = clean_up::counts(site, [AD, TRACKER, ANNOYANCE]);
        let (_, answer) = clean_up::visit(connection, site, &page, "/ads")?;
        checks.check(
            format!("under `{handling}`, the `goto` to the ads page answers its response"),
            answer["result"]["response"]["status"] == json!(200),
        );
        checks.check(
            format!(
                "under `{handling}`, neither the ad, the tracker nor the annoyance reached the Proving ground"
            ),
            clean_up::counts(site, [AD, TRACKER, ANNOYANCE]) == before,
        );
        finish(connection, &run_id)?;
        let commands = checks.run_trace(run_trace::lines(home, &run_id, RUN_TRACE_CDP_COMMANDS));
        *counted = OFF_METHODS.map(|method| {
            commands
                .iter()
                .filter(|line| line["method"] == json!(method))
                .count()
        });
    }
    let [
        [scripts, worlds, bindings, calls, dom, _],
        [
            off_scripts,
            off_worlds,
            off_bindings,
            off_calls,
            off_dom,
            off_css,
        ],
    ] = sent;
    checks.check(
        format!(
            "under `detect`, the runner started in a document and live hiding enabled `DOM` (control: {bindings} bindings, {dom} enables)"
        ),
        bindings > 0 && dom > 0,
    );
    checks.check(
        format!(
            "under `off`, the page's opening registers no more new-document scripts than under `detect` ({off_scripts} against {scripts})"
        ),
        scripts >= 1 && off_scripts <= scripts,
    );
    checks.check(
        format!(
            "under `off`, no document adds the runner's binding, makes an extra world or calls its start ({off_bindings} bindings; {off_worlds} worlds and {off_calls} calls against {worlds} and {calls} under `detect`, {bindings} of each the runner's starts)"
        ),
        off_bindings == 0 && off_worlds <= worlds && off_calls + bindings <= calls,
    );
    checks.check(
        format!("under `off`, neither `DOM` nor `CSS` is enabled ({off_dom} and {off_css})"),
        off_dom == 0 && off_css == 0,
    );
    Ok(())
}

/// A Run under `off` visits the wall a Filter list's cosmetic rule
/// matches: its `goto` answers, the wall stays shown on the live page and
/// stays in the Markdown with the article behind it, no Provenance entry
/// records a Consent prompt, and the Run report lists `consent.handling`
/// in `weakened`.
fn off_wall(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-off-wall";
    let settings = json!({ "consent": { "handling": "off" } });
    let Some(page) = open(connection, site, run_id, &settings, checks)? else {
        return finish(connection, run_id);
    };
    visit(connection, site, &page, "/hidden-wall", checks)?;
    let shown = call(
        connection,
        PAGE_EVALUATE.name,
        &json!(page.page_id),
        &json!({ "function": "() => document.getElementById('grow-consent-modal')?.checkVisibility() ?? false" }),
    )?;
    checks.check(
        "under `off`, the wall a cosmetic rule matches stays shown on the live page, and the page's next call answers",
        shown["result"]["value"] == json!(true),
    );
    let formats = call(
        connection,
        PAGE_FORMATS.name,
        &json!(page.page_id),
        &json!({ "formats": { "markdown": true, "html": { "kind": "cleaned" } } }),
    )?;
    // The extractor's own boilerplate pass drops a dialog from the main
    // content whatever the setting, so the wall is looked for in the
    // document after the cosmetic rules, which no rule acted on.
    let cleaned = formats["result"]["html"].as_str().unwrap_or_default();
    checks.check(
        "under `off`, no cosmetic rule removes the wall from the document after the Clean-up rules",
        cleaned.contains("grow-consent-modal")
            && cleaned.contains("We use cookies and similar technologies"),
    );
    let markdown = formats["result"]["markdown"].as_str().unwrap_or_default();
    checks.check(
        "under `off`, the article the wall covers is in the page's Markdown",
        markdown.contains("The article's text, which a reader came for"),
    );
    let report = clean_up::finish(connection, run_id)?;
    checks.check(
        "under `off`, the Run report lists `consent.handling` in `weakened`",
        report["result"]["weakened"]
            .as_array()
            .is_some_and(|weakened| {
                weakened.iter().any(|entry| {
                    entry["key"] == json!("consent.handling") && entry["value"] == json!("off")
                })
            }),
    );
    let prompts = checks
        .run_trace(run_trace::lines(home, run_id, RUN_TRACE_PROVENANCE))
        .iter()
        .filter(|line| line["action"] == json!("consent"))
        .count();
    checks.check(
        format!("under `off`, no Provenance entry records a Consent prompt ({prompts})"),
        prompts == 0,
    );
    Ok(())
}

/// On a page whose cookie notice the Consent prompt runner leaves alone
/// (`/cookie-leftover`), EasyList Cookie's network rule (`-cookie-banner-$script`)
/// never blocks its script, its cosmetic rule (`.gdpr-cookie-notice`) never
/// hides the notice on the live page, and `page.formats` removes the notice
/// from extracted content and names `.gdpr-cookie-notice` in Provenance
/// (ADR 0047, issue 2379).
fn cookie_leftover(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-consent-cookie-leftover";
    let Some(page) = open(connection, site, run_id, &json!({}), checks)? else {
        return finish(connection, run_id);
    };
    visit(connection, site, &page, "/cookie-leftover", checks)?;
    let observed = call(
        connection,
        PAGE_EVALUATE.name,
        &json!(page.page_id),
        &json!({
            "function": "() => { const frame = document.querySelector('.gdpr-cookie-notice iframe'); const inner = frame && frame.contentDocument && frame.contentDocument.querySelector('.gdpr-cookie-notice'); return { display: getComputedStyle(document.querySelector('.gdpr-cookie-notice')).display, frameDisplay: inner ? getComputedStyle(inner).display : null, script: window.__cookieBannerScriptLoaded === true }; }",
        }),
    )?;
    checks.check(
        "no cookie-section rule hides the notice on the live page or inside its iframe",
        observed["result"]["value"]["display"]
            .as_str()
            .is_some_and(|display| display != "none")
            && observed["result"]["value"]["frameDisplay"]
                .as_str()
                .is_some_and(|display| display != "none"),
    );
    let script_loaded = observed["result"]["value"]["script"] == json!(true)
        && site.received_requests().of_the_case().any(|request| {
            request.host == HOST && request.target == "/js/site-cookie-banner-notice.js"
        });
    checks.check(
        "no cookie-section network rule blocks the page's cookie-banner script",
        script_loaded,
    );
    let formats = call(
        connection,
        PAGE_FORMATS.name,
        &json!(page.page_id),
        &json!({ "formats": { "markdown": true, "html": { "kind": "cleaned" } } }),
    )?;
    let markdown = formats["result"]["markdown"].as_str().unwrap_or_default();
    let cleaned = formats["result"]["html"].as_str().unwrap_or_default();
    checks.check(
        "the cookie notice is removed from `page.formats` output while the article stays",
        markdown.contains("The article's text")
            && !markdown.contains("Unknown vendor cookie notice left by the runner")
            && !cleaned.contains("gdpr-cookie-notice"),
    );
    finish(connection, run_id)?;
    let provenance = checks.run_trace(run_trace::lines(home, run_id, RUN_TRACE_PROVENANCE));
    let removed_named = provenance.iter().any(|line| {
        line["action"] == json!("formats")
            && line["removed"].as_array().is_some_and(|removed| {
                removed.iter().any(|entry| {
                    entry["rule"] == json!(".gdpr-cookie-notice")
                        && entry["list"] == json!("annoyances")
                })
            })
    });
    checks.check(
        "Provenance names `.gdpr-cookie-notice` under `annoyances` in the `formats` entry",
        removed_named,
    );
    Ok(())
}

/// Opens a Session with `settings` in `run_id` and opens one page in it.
fn session_page(
    connection: &mut Connection,
    run_id: &str,
    settings: &Value,
    checks: &mut Checks,
) -> Result<Option<PageOpened>, Gone> {
    let id = connection.request(
        RUN_NEW_SESSION.name,
        &json!({ "run_id": run_id, "settings": settings }),
    )?;
    let opened_session = connection.browser_answer(id)?.message;
    let Some(session_id) = opened_session["result"]["session_id"].as_str() else {
        checks.check(
            format!("`run.new_session` opens a Session ({opened_session})"),
            false,
        );
        return Ok(None);
    };
    let id = connection.request(SESSION_NEW_PAGE.name, &json!({ "session_id": session_id }))?;
    let opened_page = connection.browser_answer(id)?.message;
    let page: Option<PageOpened> = serde_json::from_value(opened_page["result"].clone()).ok();
    checks.check(
        format!("`session.new_page` opens a page ({opened_page})"),
        page.is_some(),
    );
    Ok(page)
}

/// Visits `/gpc?case=<label>` on `page` and verifies via the Proving
/// ground's server-side observations that the `Sec-GPC` header (on both the
/// document request and the `/consent/gpc` beacon) and
/// `navigator.globalPrivacyControl` agree with `expected_gpc`.
fn check_gpc_case(
    connection: &mut Connection,
    site: &Site,
    page: &PageOpened,
    label: &str,
    expected_gpc: bool,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let doc_path = format!("/gpc?case={label}");
    let before = count(site, "/consent/gpc", &[("case", label)]);
    visit(connection, site, page, &doc_path, checks)?;
    let reported = arrives(
        site,
        "/consent/gpc",
        &[("case", label)],
        before,
        ANSWER_WAIT,
    );
    checks.check(
        format!("the `{label}` page reported its `navigator.globalPrivacyControl` observation"),
        reported,
    );
    let requests = site.received_requests();
    let doc_request = requests
        .of_the_case()
        .find(|request| request.host == HOST && request.target == doc_path);
    let expected_header = expected_gpc.then_some("1");
    checks.check(
        format!(
            "server-side observation for `{label}` document has Sec-GPC = {expected_header:?} (got {:?})",
            doc_request.and_then(|request| request.header("sec-gpc"))
        ),
        doc_request.is_some_and(|request| request.header("sec-gpc") == expected_header),
    );
    let expected_has = if expected_gpc { "true" } else { "false" };
    let expected_val = if expected_gpc { "true" } else { "undefined" };
    let beacon = requests.of_the_case().find(|request| {
        request.host == HOST
            && request
                .target
                .starts_with(&format!("/consent/gpc?case={label}&"))
    });
    let expected_beacon_target =
        format!("/consent/gpc?case={label}&has={expected_has}&val={expected_val}");
    checks.check(
        format!(
            "server-side observation for `{label}` beacon confirms header and JS property agree (expected {expected_beacon_target} with Sec-GPC = {expected_header:?}, got {:?} / {:?})",
            beacon.map(|request| request.target.as_str()),
            beacon.and_then(|request| request.header("sec-gpc")),
        ),
        beacon.is_some_and(|request| {
            request.target == expected_beacon_target && request.header("sec-gpc") == expected_header
        }),
    );
    Ok(())
}

/// Global Privacy Control (`consent.gpc`, ADR 0048, issue 758):
/// - under `auto` (default on stock Chrome), neither `Sec-GPC` nor
///   `navigator.globalPrivacyControl` is exposed, and no `gpc_forced`
///   warning is emitted;
/// - under `on`, the Session gets its own browser with
///   `GlobalPrivacyControlApi` and `Browser.setGlobalPrivacyControl`,
///   sending `Sec-GPC: 1` and exposing `navigator.globalPrivacyControl === true`,
///   and the Run report carries a `gpc_forced` warning;
/// - a sibling `auto` Session in the same Run does not share the `on`
///   browser and sends neither;
/// - under `off`, neither is sent.
fn gpc(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    // Run 1: default `auto` alone must emit no `gpc_forced` warning.
    let auto_run = "conformance-consent-gpc-auto";
    start_run(connection, site, auto_run, &json!({}), checks)?;
    if let Some(page) = session_page(connection, auto_run, &json!({}), checks)? {
        check_gpc_case(connection, site, &page, "auto", false, checks)?;
    }
    let id = connection.request(RUN_FINISH.name, &json!({ "run_id": auto_run }))?;
    let auto_finished = connection.browser_answer(id)?.message;
    let auto_warned = auto_finished["result"]["warnings"]
        .as_array()
        .is_some_and(|warnings| {
            warnings
                .iter()
                .any(|warning| warning["code"] == json!(GPC_FORCED))
        });
    checks.check(
        "`consent.gpc: auto` on stock Chrome emits no `gpc_forced` warning",
        !auto_warned,
    );

    // Run 2: `on` gets its own browser; sibling `auto` and `off` Sessions in
    // the same Run share no GPC browser and expose neither signal.
    let forced_run = "conformance-consent-gpc-forced";
    start_run(connection, site, forced_run, &json!({}), checks)?;
    if let Some(on_page) = session_page(
        connection,
        forced_run,
        &json!({ "consent.gpc": "on" }),
        checks,
    )? {
        check_gpc_case(connection, site, &on_page, "on", true, checks)?;
    }
    if let Some(sibling_page) = session_page(connection, forced_run, &json!({}), checks)? {
        check_gpc_case(
            connection,
            site,
            &sibling_page,
            "sibling-auto",
            false,
            checks,
        )?;
    }
    if let Some(off_page) = session_page(
        connection,
        forced_run,
        &json!({ "consent.gpc": "off" }),
        checks,
    )? {
        check_gpc_case(connection, site, &off_page, "off", false, checks)?;
    }
    let id = connection.request(RUN_FINISH.name, &json!({ "run_id": forced_run }))?;
    let forced_finished = connection.browser_answer(id)?.message;
    let forced_warned = forced_finished["result"]["warnings"]
        .as_array()
        .is_some_and(|warnings| {
            warnings
                .iter()
                .any(|warning| warning["code"] == json!(GPC_FORCED))
        });
    checks.check(
        "`consent.gpc: on` on stock Chrome records a `gpc_forced` warning in the Run report",
        forced_warned,
    );
    Ok(())
}
