//! A Rust program's pages (issue 2803, Rust's part of issue 1236), on the
//! linked engine, which launches the browser of the Browser cache in the
//! test's Goodfetch home and reaches the test's own Proving ground through
//! its user configuration: the `page` and `page.request` client
//! conformance cases in Rust's mode, `linked` (Rust starts no Attached
//! engine), and the Response `goto`, `go_back`, `go_forward`, `request` and
//! `wait_for_request_finished` answer, whose body reads, decodes and fails as
//! ADRs 0085, 0118 and 0119 say.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use goodfetch_collie::settings::{Settings, browser, network, proxy, timeout};
use goodfetch_collie::{
    AriaRole, Collie, Count, Error, ErrorCode, FieldLocator, FieldTransform, LoadState, PageField,
    Response, RoleOptions, TextMatch, TextOptions, UnreadField, UnreadReason, ValueField, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::page::actions::SelectOption;
use goodfetch_protocol::page::emulation::{
    DeviceScaleFactor, Geolocation, NetworkThrottle, Viewport,
};
use goodfetch_protocol::page::{
    FormatsRequest, MarkdownContent, MarkdownFormat, MarkdownOptions, RedirectLimit,
    SelectorInvalidDetails, TargetNotUniqueDetails, TargetUnsupportedDetails,
    TooManyRedirectsDetails,
};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    ProvingGround, TestEnv, ToolStatus, browser_cache_in_home, case_logs, real_time_runtime,
};
use serde::Deserialize;
use serde_json::{Number, Value, json};

use super::options;

/// The Proving ground's own seed for these tests.
const SEED: u64 = 2803;

/// The Proving ground's host of edge cases of the HTTP layer.
const FETCH_EDGE: &str = "fetch-edge.test";

/// A Proving ground of the test's own, which the engine reaches
/// through the test's user configuration, launching the browser of the
/// Browser cache laid out in the test's Goodfetch home.
fn proving_ground(env: &TestEnv) -> ProvingGround {
    browser_cache_in_home(env).unwrap();
    let proving_ground = ProvingGround::start(env, SEED).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    proving_ground
}

/// The Error code of the engine's failure `result` is, and the failure.
fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> (String, Error) {
    let Err(failure) = result else {
        panic!("{result:?}");
    };
    (failure.code().to_string(), failure)
}

/// A value field of the element the CSS selector `selector` finds, read
/// as its text.
fn css(selector: &str) -> ValueField {
    ValueField {
        locator: FieldLocator::Css {
            selector: selector.to_owned(),
        },
        fallbacks: Vec::new(),
        attribute: None,
        matched: None,
        transform: FieldTransform::Text,
    }
}

/// The fields of the Proving ground's product page the `page-read-fields`
/// case reads, as the TypeScript SDK's test declares them: its ID, name
/// and price, a number read from an attribute, and a field no element
/// gives.
fn product_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([
        ("id".to_owned(), PageField::Value(css("span.id"))),
        ("name".to_owned(), PageField::Value(css("h1.name"))),
        (
            "price".to_owned(),
            PageField::Value(ValueField {
                attribute: Some("data-price".to_owned()),
                transform: FieldTransform::Number {
                    locale: "en".to_owned(),
                },
                ..css("span.price")
            }),
        ),
        (
            "missing".to_owned(),
            PageField::Value(css(".no-such-element")),
        ),
    ])
}

/// The product page's fields as a program's type reads them.
#[derive(Debug, Deserialize)]
struct Product {
    id: Option<String>,
    name: Option<String>,
    price: Option<Number>,
    missing: Option<String>,
}

impl Product {
    /// The Record the oracle judges: the fields the page gives.
    fn record(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "price": self.price })
    }
}

/// The `page-form-program` client conformance case, linked: a program
/// opens a page, sends it to the Proving ground's form page, fills a
/// field, clicks a box, presses Enter on the button, reads the page's
/// Markdown once it shows its end state, closes the page and finishes the
/// Run, as the TypeScript SDK's form program does.
/// Covers: `story:11-77`
#[test]
fn a_program_fills_the_proving_grounds_form_and_reads_its_markdown() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "page-form-program",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let form = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let navigated = page.goto(&form).await.unwrap();
        page.locator("#name").fill("Goodfetch").await.unwrap();
        page.locator("#consent").click().await.unwrap();
        page.locator("#submit").press("Enter").await.unwrap();
        page.locator("#done:not(:empty)").wait_for().await.unwrap();
        let formats = page
            .formats(FormatsRequest {
                markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                    content: MarkdownContent::Full,
                    numbered_links: false,
                })),
                ..FormatsRequest::default()
            })
            .await
            .unwrap();
        page.close().await.unwrap();
        let report = run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(navigated.map(|response| response.status()), Some(200));
        let markdown = formats.into_inner().markdown.unwrap_or_default();
        assert!(markdown.contains("done"), "{markdown}");
        assert_eq!(report.lifecycle, Lifecycle::Finished);
    });
}

/// The `goto-404-returns-the-response` client conformance case, linked: a
/// 404 is a value, the document's Response, which is not `ok`.
/// Covers: `story:11-84`
#[test]
fn goto_answers_the_response_of_a_404() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "goto-404-returns-the-response",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let start = proving_ground.start_url("statuses/1").unwrap();
    let missing = url::Url::parse(&start)
        .unwrap()
        .join("/errors/404")
        .unwrap()
        .to_string();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let navigated = page.goto(&missing).await.unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        let response = navigated.expect("a 404 is a response");
        assert_eq!(
            (response.status(), response.url(), response.ok()),
            (404, missing.as_str(), false)
        );
    });
}

/// The `goto-skips-a-redirects-retry-after-and-answers-none-for-a-file`
/// client conformance case, linked: a program's own `goto` is outside
/// Politeness, so it follows a 302 whose `Retry-After` asks for an hour, far
/// past `timeout.navigation`, at once (ADRs 0086, 0118); a `goto` to a PDF
/// answers no response and the page keeps its document, which a reload
/// loads again (ADR 0119).
/// Covers: `story:11-84`, `operation:page.goto`
#[test]
fn goto_skips_a_redirects_retry_after_and_answers_none_for_a_file() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "goto-skips-a-redirects-retry-after-and-answers-none-for-a-file",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let redirect = proving_ground.url(FETCH_EDGE, "/retry-after/302/seconds/long");
    let target = proving_ground.url(FETCH_EDGE, "/target");
    let document = proving_ground.start_url("catalog/2").unwrap();
    let file = url::Url::parse(&proving_ground.start_url("files/2").unwrap())
        .unwrap()
        .join("/files/report.pdf")
        .unwrap()
        .to_string();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let followed = page.goto(&redirect).await.unwrap();
        page.goto(&document).await.unwrap();
        let downloaded = page.goto(&file).await.unwrap();
        let reloaded = page.reload().await.unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        let head = |response: Option<Response>| {
            response.map(|response| (response.status(), response.url().to_owned()))
        };
        assert_eq!(head(followed), Some((200, target)));
        assert!(
            downloaded.is_none(),
            "a file the browser downloads answers no response"
        );
        assert_eq!(head(reloaded), Some((200, document)));
    });
}

/// The `second-new-page-in-the-default-session` client conformance case,
/// linked: a Run's second page shares the first's Session, its storage
/// included, and a page of a new Session reads none of it.
/// Covers: `story:11-77`
#[test]
fn a_runs_second_page_opens_in_its_session_and_a_new_sessions_page_in_another() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "second-new-page-in-the-default-session",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let form = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let first = run.new_page().await.unwrap();
        let second = run.new_page().await.unwrap();
        let session = run.new_session().await.unwrap();
        let other = session.new_page().await.unwrap();
        for page in [&first, &second, &other] {
            page.goto(&form).await.unwrap();
        }

        first
            .evaluate("localStorage.setItem('kept', 'by the first page')")
            .await
            .unwrap();
        let shared = second
            .evaluate("localStorage.getItem('kept')")
            .await
            .unwrap();
        let apart = other
            .evaluate("localStorage.getItem('kept')")
            .await
            .unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!((shared, apart), (Some(json!("by the first page")), None));
    });
}

/// The `page-read-fields` client conformance case, linked: `page.read`
/// answers the declared fields in one call, read into the program's type,
/// which the oracle verifies, a number field a number and a field no
/// element gives `None`, with why.
/// Covers: `story:11-77`, `operation:page.read`
#[test]
fn page_read_answers_the_declared_fields_typed_in_one_call() {
    let _case =
        ClientCaseRun::start(case_logs().as_deref(), "page-read-fields", RustMode::Linked).unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let product = proving_ground.start_url("catalog/2").unwrap();
    let read = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&product).await.unwrap();

        let read = page
            .read(product_fields())
            .typed::<Product>()
            .await
            .unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();
        read
    });

    let answer = proving_ground
        .judge_records("catalog/2", ToolStatus::Success, &[read.values.record()])
        .unwrap();
    assert_eq!(answer["outcome"], "verified", "{answer}");
    assert!(read.values.price.is_some(), "{read:?}");
    assert_eq!(read.values.missing, None);
    assert_eq!(
        read.unread,
        [UnreadField {
            field: "/missing".to_owned(),
            reason: UnreadReason::NoElement,
            text: None,
        }]
    );
}

/// The `page-read-fields` client conformance case through `blocking`:
/// the same fields, read into the same type, by a program without async.
/// Covers: `story:11-77`, `operation:page.read`
#[test]
fn page_read_answers_the_declared_fields_typed_through_blocking() {
    let _case =
        ClientCaseRun::start(case_logs().as_deref(), "page-read-fields", RustMode::Linked).unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let product = proving_ground.start_url("catalog/2").unwrap();
    let collie = blocking::Collie::connect(options(&env)).unwrap();
    let run = collie.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    page.goto(&product).send().unwrap();

    let read = page
        .read(product_fields())
        .typed::<Product>()
        .send()
        .unwrap();
    run.finish().send().unwrap();
    collie.close().unwrap();

    let answer = proving_ground
        .judge_records("catalog/2", ToolStatus::Success, &[read.values.record()])
        .unwrap();
    assert_eq!(answer["outcome"], "verified", "{answer}");
    assert_eq!(read.values.missing, None);
    assert_eq!(read.unread.len(), 1, "{read:?}");
}

/// The `closed-page-raises-closed` client conformance case, linked: a
/// closed page, and a Locator built on it before, refuse their calls with
/// `closed` before sending them.
/// Covers: `story:11-77`, `story:11-17`
#[test]
fn a_closed_page_and_its_locators_refuse_their_calls_with_closed() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "closed-page-raises-closed",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let form = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&form).await.unwrap();
        let button = page.locator("#submit");
        page.close().await.unwrap();

        let navigation = page.goto(&form).await;
        let click = button.click().await;
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert!(
            matches!(&navigation, Err(error) if error.code() == ErrorCode::CLOSED),
            "{navigation:?}"
        );
        assert!(
            matches!(&click, Err(error) if error.code() == ErrorCode::CLOSED),
            "{click:?}"
        );
    });
}

/// The `page-request-sends-the-sessions-cookie-through-its-proxy` client
/// conformance case, linked: on a Run whose `proxy.server` is the Proving
/// ground's open proxy, `page.request` sends the cookie a page of its
/// Session got, and leaves through that proxy, as the Proving ground's
/// record shows (ADR 0085).
/// Covers: `story:11-87`, `operation:page.request`
#[test]
fn page_request_sends_the_sessions_cookie_through_its_proxy() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "page-request-sends-the-sessions-cookie-through-its-proxy",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let open_proxy = proving_ground.description().fixtures.proxies["open"].clone();
    let storage = proving_ground.url("scope.test", "/storage?mark=page-request");
    let about = proving_ground.url("scope.test", "/about?by=page-request");
    let status = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie
            .start()
            .settings(Settings::new().set(proxy::SERVER, format!("http://{open_proxy}")))
            .await
            .unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&storage).await.unwrap();

        let status = page.request(&about).await.unwrap().status();
        run.finish().await.unwrap();
        collie.close().await.unwrap();
        status
    });

    assert_eq!(status, 200);
    let sent: Vec<Vec<(String, String)>> = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| {
            request.host == "scope.test" && request.target == "/about?by=page-request"
        })
        .map(|request| request.cookies.clone())
        .collect();
    assert_eq!(sent, [vec![("mark".to_owned(), "page-request".to_owned())]]);
    let observations = proving_ground.observations().unwrap();
    let relayed = observations["relays"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|relay| {
            relay["proxy"] == json!("open")
                && relay["outcome"] == json!("relayed")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.ends_with("/about?by=page-request"))
        });
    assert!(relayed, "{}", observations["relays"]);
}

/// The `page-request-follows-its-max-redirects-and-refuses-a-count-above-19`
/// client conformance case, linked, on the Proving ground's chain of 5
/// redirects: `max_redirects` 20 is refused with `setting_invalid` naming
/// the option, 0 answers the 3xx itself, 5 answers the chain's end, and 3
/// raises `too_many_redirects` naming the chain, its 3 hops and the option
/// with its count (ADR 0118).
/// Covers: `story:11-87`, `operation:page.request`, `error:too_many_redirects`, `error:setting_invalid`
#[test]
fn page_request_follows_its_max_redirects_and_refuses_a_count_above_19() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "page-request-follows-its-max-redirects-and-refuses-a-count-above-19",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let chain = proving_ground.url(FETCH_EDGE, "/redirect/hops/5");
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let refused = page.request(&chain).max_redirects(20).await;
        let unfollowed = page.request(&chain).max_redirects(0).await.unwrap();
        let within = page.request(&chain).max_redirects(5).await.unwrap();
        let past = page.request(&chain).max_redirects(3).await;
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        let (code, refused) = failure(refused);
        assert_eq!(code, "setting_invalid");
        assert_eq!(
            refused
                .details::<SettingInvalidDetails>()
                .map(|details| details.key),
            Some("max_redirects".to_owned()),
            "{refused:?}"
        );
        assert_eq!(unfollowed.status(), 302);
        assert!(
            unfollowed.url().ends_with("/redirect/hops/5"),
            "{unfollowed:?}"
        );
        assert_eq!(
            unfollowed.headers().get("location").map(String::as_str),
            Some("/redirect/hops/4")
        );
        assert_eq!(within.status(), 200);
        assert!(within.url().ends_with("/redirect/hops/0"), "{within:?}");
        let (code, past) = failure(past);
        assert_eq!(code, "too_many_redirects");
        let details = past
            .details::<TooManyRedirectsDetails>()
            .expect("too_many_redirects details");
        assert_eq!(
            (details.url, details.hops.len(), details.limit),
            (
                chain,
                3,
                RedirectLimit::Option {
                    name: "max_redirects".to_owned(),
                    count: 3,
                }
            )
        );
    });
}

/// A navigation's Response gives its head, and its text decodes the
/// document with the encoding the browser decoded it with; `ok` is true
/// for a 200.
/// Covers: `story:11-84`, `story:11-85`, `operation:response.body`
#[test]
fn a_navigations_response_gives_its_head_and_its_documents_text() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let product = proving_ground.start_url("catalog/2").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let response = page.goto(&product).await.unwrap().expect("a document");
        let text = response.text().await.unwrap();
        let body = response.body().await.unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(
            (response.status(), response.url(), response.ok()),
            (200, product.as_str(), true)
        );
        let content_type = response
            .headers()
            .get("content-type")
            .cloned()
            .unwrap_or_default();
        assert!(content_type.starts_with("text/html"), "{content_type}");
        assert_eq!(response.encoding(), Some("UTF-8"));
        assert!(text.contains("<h1 class=\"name\">"), "{text}");
        assert_eq!(text, String::from_utf8_lossy(&body));
    });
}

/// `text()` honours a legacy charset, here `Shift_JIS` from the
/// `Content-Type`, and `json()` ignores a leading BOM, on the Responses
/// `page.request` answers; `json()` of a body that is no JSON fails with
/// `response_not_json`, naming the response's URL.
/// Covers: `story:11-85`, `operation:page.request`, `operation:response.body`
#[test]
fn text_honours_a_legacy_charset_and_json_ignores_a_bom() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let shift_jis = proving_ground.url(FETCH_EDGE, "/text/shift-jis");
    let bom = proving_ground.url(FETCH_EDGE, "/json/bom");
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let text_response = page.request(&shift_jis).await.unwrap();
        let japanese = text_response.text().await;
        let not_json = text_response.json::<Value>().await;
        let json = page.request(&bom).await.unwrap().json::<Value>().await;
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(japanese.unwrap(), "日本語");
        assert_eq!(json.unwrap(), json!({ "bom": true }));
        assert!(
            matches!(&not_json, Err(error) if error.code() == ErrorCode::RESPONSE_NOT_JSON && error.url() == Some(shift_jis.as_str())),
            "{not_json:?}"
        );
    });
}

/// `goto`, `wait_for_response` and `wait_for_request_finished` keep the
/// served `Shift_JIS` wire bytes rather than the browser's decoded UTF-8
/// text, so `encoding()` is `Some("Shift_JIS")`, `body()` equals the served
/// `Shift_JIS` bytes, and `text()` decodes to `"日本語"` (ADRs 0118 and
/// 0119, issue #2919).
/// Covers: `story:11-85`, `operation:page.goto`, `operation:page.wait_for_response`, `operation:page.wait_for_request_finished`, `operation:response.body`
#[test]
fn goto_and_waiters_keep_shift_jis_wire_bytes_and_decode_text() {
    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let shift_jis = proving_ground.url(FETCH_EDGE, "/text/shift-jis");
    let shift_jis_kept = proving_ground.url(FETCH_EDGE, "/text/shift-jis?kept=1");
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let (responded, went) = page
            .wait_for_response("**/text/shift-jis")
            .during(page.goto(&shift_jis))
            .await
            .unwrap();
        let went = went.unwrap();

        let goto_encoding = went.encoding().map(str::to_owned);
        let goto_body = went.body().await.unwrap();
        let goto_text = went.text().await.unwrap();
        let waited_response_body = responded.response().body().await.unwrap();
        let waited_response_text = responded.response().text().await.unwrap();

        let (finished, _) = page
            .wait_for_request_finished("**/text/shift-jis?kept=1")
            .during(page.goto(&shift_jis_kept))
            .await
            .unwrap();
        let waited_finished_body = finished.response().body().await.unwrap();
        let waited_finished_text = finished.response().text().await.unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(goto_encoding.as_deref(), Some("Shift_JIS"));
        assert_eq!(goto_body, SHIFT_JIS);
        assert_eq!(goto_text, "日本語");
        assert_eq!(waited_response_body, SHIFT_JIS);
        assert_eq!(waited_response_text, "日本語");
        assert_eq!(waited_finished_body, SHIFT_JIS);
        assert_eq!(waited_finished_text, "日本語");
    });
}

/// The response `wait_for_request_finished` answers keeps its body once
/// the page has navigated away, where the navigation's own Response's
/// body is dropped: the waiter armed before the action catches its
/// request, and gives that request beside its response.
/// Covers: `story:11-85`, `operation:page.wait_for_request_finished`, `operation:response.body`
#[test]
fn a_finished_requests_response_reads_whole_after_the_page_moves_on() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let product = proving_ground.start_url("catalog/2").unwrap();
    let then = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let (exchange, _) = page
            .wait_for_request_finished(&product)
            .during(page.goto(&product))
            .await
            .unwrap();
        page.goto(&then).await.unwrap();
        let text = exchange.response().text().await;
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(
            (
                exchange.request().url.as_str(),
                exchange.request().method.as_str()
            ),
            (product.as_str(), "GET")
        );
        assert_eq!(exchange.response().status(), 200);
        let text = text.unwrap();
        assert!(text.contains("<h1 class=\"name\">"), "{text}");
    });
}

/// On an unlabelled legacy page with neither a `Content-Type` charset nor a
/// `<meta>`, Chrome's detected `document.characterSet` propagates to
/// `BodyHandle.encoding` so both `goto().text()` and a concurrently armed
/// `wait_for_request_finished().response().text()` (read after navigating
/// away) decode the document identically (ADR 0119).
/// Covers: `story:11-85`, `operation:page.goto`, `operation:page.wait_for_request_finished`, `operation:response.body`
#[test]
fn navigation_and_finished_waiter_decode_browser_detected_document_charset() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let undeclared = proving_ground.url("1.encodings.test", "/pages/undeclared-legacy");
    let then = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let (finished, went) = page
            .wait_for_request_finished("**/pages/undeclared-legacy")
            .during(page.goto(&undeclared))
            .await
            .unwrap();
        let went = went.expect("a document");

        let goto_encoding = went.encoding().map(str::to_owned);
        let goto_text = went.text().await.unwrap();
        page.goto(&then).await.unwrap();
        let finished_text = finished.response().text().await.unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(goto_encoding.as_deref(), Some("Shift_JIS"));
        assert!(goto_text.contains("日本語"), "{goto_text}");
        assert!(finished_text.contains("日本語"), "{finished_text}");
    });
}

/// `page.request` responses whose encoding is declared only in a late HTML
/// `<meta>` past 1,024 bytes or in an XML declaration are decoded through the
/// Engine-resolved `BodyHandle.encoding` while `encoding()` remains `None`
/// (ADR 0119).
/// Covers: `story:11-85`, `operation:page.request`, `operation:response.body`
#[test]
fn page_request_decodes_html_meta_prescan_and_xml_declaration_through_the_engine() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let late_meta = proving_ground.url("1.encodings.test", "/pages/late-meta-in-head");
    let xhtml = proving_ground.url("1.encodings.test", "/xhtml/declared");
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let meta_response = page.request(&late_meta).await.unwrap();
        let meta_encoding = meta_response.encoding().map(str::to_owned);
        let meta_text = meta_response.text().await.unwrap();

        let xml_response = page.request(&xhtml).await.unwrap();
        let xml_encoding = xml_response.encoding().map(str::to_owned);
        let xml_text = xml_response.text().await.unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(meta_encoding, None);
        assert!(meta_text.contains("Русский язык"), "{meta_text}");
        assert_eq!(xml_encoding, None);
        assert!(xml_text.contains("Русский язык"), "{xml_text}");
        assert!(xml_text.contains("Москва — столица России."), "{xml_text}");
    });
}

/// A body cut mid-transfer raises `response_truncated` from `body()`,
/// `text()` and `json()`, never read as whole.
/// Covers: `story:11-85`, `operation:response.body`, `error:response_truncated`
#[test]
fn a_cut_body_raises_response_truncated_from_body_text_and_json() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let cut = proving_ground.url(FETCH_EDGE, "/cut/content-length");
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let response = page.request(&cut).await.unwrap();
        let codes = [
            failure(response.body().await).0,
            failure(response.text().await).0,
            failure(response.json::<Value>().await).0,
        ];
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(codes, ["response_truncated"; 3]);
    });
}

/// A body the browser dropped once the page navigated away raises
/// `body_unavailable`, whose fix names `page.wait_for_request_finished`.
/// Covers: `story:11-85`, `operation:response.body`, `error:body_unavailable`
#[test]
fn a_dropped_body_raises_body_unavailable_naming_the_waiter() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let first = proving_ground.start_url("catalog/2").unwrap();
    let then = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let left = page.goto(&first).await.unwrap().expect("a document");
        page.goto(&then).await.unwrap();
        let (code, error) = failure(left.text().await);
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        assert_eq!(code, "body_unavailable");
        let fix = error.fix().unwrap_or_default();
        assert!(fix.contains("wait_for_request_finished"), "{error:?}");
    });
}

/// Back and forward answer the document's Response, and none at the end
/// of the history.
/// Covers: `story:11-84`, `operation:page.go_back`, `operation:page.go_forward`
#[test]
fn back_and_forward_answer_the_documents_response_and_none_past_the_history() {
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let first = proving_ground.start_url("catalog/2").unwrap();
    let then = proving_ground.start_url("actionability/20").unwrap();
    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&first).await.unwrap();
        page.goto(&then).await.unwrap();

        let back = page.go_back().await.unwrap();
        let forward = page.go_forward().await.unwrap();
        let past = page.go_forward().await.unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();

        let url = |response: Option<Response>| response.map(|response| response.url().to_owned());
        assert_eq!(
            (url(back), url(forward), past.is_none()),
            (Some(first), Some(then), true)
        );
    });
}

/// The Session browser-setup settings observed by
/// `session_browser_setup_is_observed_on_a_proving_ground_page`.
fn browser_setup_settings() -> Settings {
    Settings::new()
        .set(
            browser::VIEWPORT,
            Some(Viewport {
                width: 800,
                height: 600,
            }),
        )
        .set(
            browser::DEVICE_SCALE_FACTOR,
            DeviceScaleFactor::new(2.0).unwrap(),
        )
        .set(browser::LOCALE, Some("fr-FR".to_owned()))
        .set(browser::TIMEZONE_ID, Some("Europe/Paris".to_owned()))
        .set(browser::COLOR_SCHEME, browser::ColorScheme::Dark)
        .set(
            browser::GEOLOCATION,
            Some(Geolocation {
                latitude: 48.8566,
                longitude: 2.3522,
                accuracy: Some(10.0),
            }),
        )
        .set(
            browser::PERMISSIONS,
            vec![browser::PermissionsItem::Geolocation],
        )
        .set(browser::HEADLESS, true)
        .set(
            browser::BLOCK_RESOURCES,
            vec![browser::BlockResourcesItem::Image],
        )
        .set(browser::SERVICE_WORKERS, browser::ServiceWorkers::Block)
        .set(
            network::THROTTLE,
            Some(NetworkThrottle {
                offline: false,
                latency: 40,
                download_bytes_per_second: Some(500_000),
                upload_bytes_per_second: Some(250_000),
            }),
        )
}

/// Browser setup settings given where a Session opens are observed on a
/// Proving ground page (viewport, scale factor, locale, time zone, colour
/// scheme, permissions and network throttle; issue 1305).
/// Covers: `story:11-89`, `setting:browser.viewport`, `setting:browser.device_scale_factor`, `setting:browser.locale`, `setting:browser.timezone_id`, `setting:browser.color_scheme`, `setting:browser.geolocation`, `setting:browser.permissions`, `setting:browser.headless`, `setting:browser.block_resources`, `setting:browser.service_workers`, `setting:network.throttle`
#[test]
fn session_browser_setup_is_observed_on_a_proving_ground_page() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "session-browser-setup-observed-on-a-page",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let product = proving_ground.start_url("catalog/2").unwrap();
    let (observed, offline_failed) = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let session = run
            .new_session()
            .settings(browser_setup_settings())
            .await
            .unwrap();
        let page = session.new_page().await.unwrap();
        page.goto(&product).await.unwrap();

        let observed: Value = page
            .evaluate(
                r#"async () => ({
                  width: window.innerWidth,
                  height: window.innerHeight,
                  dpr: window.devicePixelRatio,
                  locale: navigator.language,
                  timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
                  dark: window.matchMedia("(prefers-color-scheme: dark)").matches,
                  geoPermission: (await navigator.permissions.query({ name: "geolocation" })).state,
                })"#,
            )
            .await
            .unwrap()
            .expect("evaluate returns observed object");

        let offline_session = run
            .new_session()
            .settings(Settings::new().set(
                network::THROTTLE,
                Some(NetworkThrottle {
                    offline: true,
                    latency: 0,
                    download_bytes_per_second: None,
                    upload_bytes_per_second: None,
                }),
            ))
            .await
            .unwrap();
        let offline_page = offline_session.new_page().await.unwrap();
        let offline_failed = offline_page.goto(&product).await.is_err();

        offline_session.close().await.unwrap();
        session.close().await.unwrap();
        run.finish().await.unwrap();
        collie.close().await.unwrap();
        (observed, offline_failed)
    });

    case.check(
        "viewport, scale factor, locale, time zone, colour scheme and permissions are observed",
        || {
            assert_eq!(
                observed,
                json!({
                    "width": 800,
                    "height": 600,
                    "dpr": 2,
                    "locale": "fr-FR",
                    "timeZone": "Europe/Paris",
                    "dark": true,
                    "geoPermission": "granted",
                })
            );
        },
    );
    case.check("network.throttle offline prevents navigation", || {
        assert!(offline_failed, "offline navigation must fail");
    });
}

fn select_value(value: &str) -> SelectOption {
    SelectOption {
        value: Some(value.to_owned()),
        label: None,
        index: None,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads Run trace Provenance file once the engine stopped"
)]
fn provenance_entries(home: &Path, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(run_id, RUN_TRACE_PROVENANCE);
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

struct ProvingGroundLocatorsOutcome {
    quote_count: u64,
    quote_items_len: usize,
    records: Vec<Value>,
    items_count: u64,
    items_all_len: usize,
    first_vis_hid: (bool, bool),
    last_vis_hid: (bool, bool),
    absent_visible: bool,
    absent_count: u64,
    items_not_unique: Error,
    role_not_unique: Error,
    unsupported: Error,
    invalid_text_engine: Error,
    invalid_has_text: Error,
    deadline_not_unique: Error,
    short_run_id: String,
}

/// The `locators-on-proving-ground-pages` client conformance case (ADR 0085):
/// fills and reads the dependent-fields `quotes/1` form without a sleep and
/// passes the Proving ground oracle, checks immediate `target_not_unique`
/// (with matches in Rust's spelling) and instant `is_visible`/`is_hidden`/
/// `count`/`all` on `actionability/34`, and checks `target_unsupported` and
/// `selector_invalid` on `actionability/35`.
/// Covers: `story:11-78`, `story:11-79`, `story:11-80`, `operation:locator.select_option`, `operation:locator.fill`, `operation:locator.click`, `operation:locator.count`, `operation:locator.is_visible`, `operation:locator.is_hidden`, `error:target_not_unique`, `error:target_unsupported`, `error:selector_invalid`
#[test]
fn locators_on_proving_ground_pages() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "locators-on-proving-ground-pages",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let quotes_url = proving_ground.start_url("quotes/1").unwrap();
    let action8_url = proving_ground.start_url("actionability/8").unwrap();
    let action9_url = proving_ground.start_url("actionability/9").unwrap();
    let action34_url = proving_ground.start_url("actionability/34").unwrap();
    let action35_url = proving_ground.start_url("actionability/35").unwrap();

    let outcome = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        page.goto(&quotes_url).await.unwrap();

        page.get_by_label("Author", TextOptions::default())
            .select_option(vec![select_value("Cleo Marsh")])
            .await
            .unwrap();
        page.get_by_label("Tag", TextOptions::default().exact(true))
            .select_option(vec![select_value("inspirational")])
            .await
            .unwrap();
        page.get_by_label("Confirm the tag", TextOptions::default())
            .fill("inspirational")
            .await
            .unwrap();
        page.get_by_role(AriaRole::Button, RoleOptions::default().name("Search"))
            .click()
            .await
            .unwrap();

        let alert = page.get_by_role(AriaRole::Alert, RoleOptions::default());
        alert.wait_for().await.unwrap();
        let alert_text = alert
            .evaluate_all("(els) => els[0]?.textContent?.trim() ?? ''")
            .await
            .unwrap()
            .and_then(|v| v.as_str().map(str::to_owned))
            .expect("alert text");
        let code = alert_text
            .strip_prefix("Type ")
            .and_then(|rest| rest.strip_suffix(" to confirm the tag."))
            .unwrap_or_else(|| panic!("unexpected alert text: {alert_text}"));

        page.get_by_label("Confirm the tag", TextOptions::default())
            .fill(code)
            .await
            .unwrap();
        page.get_by_role(AriaRole::Button, RoleOptions::default().name("Search"))
            .click()
            .await
            .unwrap();

        page.get_by_role(
            AriaRole::Heading,
            RoleOptions::default().name(TextMatch::regex("Quotes by Cleo Marsh")),
        )
        .wait_for()
        .await
        .unwrap();

        let quotes = page.locator("ul.quotes li.quote");
        let quote_count = quotes.count().await.unwrap();
        let quote_items_len = quotes.all().await.unwrap().len();
        let records_value = quotes
            .evaluate_all(
                "(els) => els.map((el) => ({ \
                    id: el.dataset.id, \
                    text: el.querySelector('.text')?.textContent ?? '', \
                    author: el.querySelector('.author')?.textContent ?? '', \
                    tag: el.querySelector('.tag')?.textContent ?? '' \
                }))",
            )
            .await
            .unwrap()
            .expect("quote records");
        let records = records_value
            .as_array()
            .cloned()
            .expect("quote records array");

        // actionability/34: instant queries and immediate target_not_unique
        page.goto(&action34_url).await.unwrap();
        let items = page.locator("#items li");
        let items_count = items.count().await.unwrap();
        let items_all_len = items.all().await.unwrap().len();
        let first_visible = items.first().is_visible().await.unwrap();
        let first_hidden = items.first().is_hidden().await.unwrap();
        let last_visible = items.last().is_visible().await.unwrap();
        let last_hidden = items.last().is_hidden().await.unwrap();
        let absent = page.locator("#does-not-exist");
        let absent_visible = absent.is_visible().await.unwrap();
        let absent_count = absent.count().await.unwrap();
        let (_, items_not_unique) = failure(items.is_visible().await);

        // actionability/35: semantic target_not_unique, target_unsupported, selector_invalid
        page.goto(&action35_url).await.unwrap();
        let (_, role_not_unique) = failure(
            page.get_by_role(AriaRole::Button, RoleOptions::default().name("save"))
                .is_visible()
                .await,
        );
        let (_, unsupported) = failure(page.locator("#text-wrap").fill("hi").await);
        let (_, invalid_text_engine) = failure(page.locator("text=Save Draft").click().await);
        let (_, invalid_has_text) = failure(page.locator("button:has-text('Save')").click().await);

        run.finish().await.unwrap();

        // Short-timeout Run on the same Collie: deadline target_not_unique (actionability/9)
        // and force clicking through a cover with Provenance unguarded (actionability/8).
        let short_run = collie
            .start()
            .settings(Settings::new().set(timeout::ACTION, Duration::from_millis(300)))
            .await
            .unwrap();
        let short_run_id = short_run.id().to_string();
        let short_page = short_run.new_page().await.unwrap();
        short_page.goto(&action9_url).await.unwrap();
        let (_, deadline_not_unique) = failure(short_page.locator("#target").click().await);
        short_page.goto(&action8_url).await.unwrap();
        short_page
            .locator("#target")
            .click()
            .force(true)
            .await
            .unwrap();
        short_run.finish().await.unwrap();

        collie.close().await.unwrap();
        ProvingGroundLocatorsOutcome {
            quote_count,
            quote_items_len,
            records,
            items_count,
            items_all_len,
            first_vis_hid: (first_visible, first_hidden),
            last_vis_hid: (last_visible, last_hidden),
            absent_visible,
            absent_count,
            items_not_unique,
            role_not_unique,
            unsupported,
            invalid_text_engine,
            invalid_has_text,
            deadline_not_unique,
            short_run_id,
        }
    });

    case.check(
        "quotes/1 dependent-fields form is filled without sleep and verified by the oracle",
        || {
            assert!(outcome.quote_count >= 1, "expected at least one quote");
            assert_eq!(
                u64::try_from(outcome.quote_items_len).unwrap(),
                outcome.quote_count,
                "`all()` returns one locator per `count()` match"
            );
            let answer = proving_ground
                .judge_records("quotes/1", ToolStatus::Success, &outcome.records)
                .unwrap();
            assert_eq!(answer["outcome"], "verified", "{answer}");
        },
    );
    case.check(
        "instant count, all, is_visible and is_hidden answer immediately on actionability/34",
        || {
            assert_eq!(outcome.items_count, 4);
            assert_eq!(outcome.items_all_len, 4);
            assert_eq!(outcome.first_vis_hid, (true, false));
            assert_eq!(outcome.last_vis_hid, (false, true));
            assert!(!outcome.absent_visible);
            assert_eq!(outcome.absent_count, 0);
        },
    );
    case.check(
        "target_not_unique carries matches in Rust spelling with elapsed 0",
        || {
            assert_eq!(
                outcome.items_not_unique.code(),
                ErrorCode::TARGET_NOT_UNIQUE
            );
            let items_details: TargetNotUniqueDetails = outcome.items_not_unique.details().unwrap();
            assert_eq!(items_details.elapsed, 0);
            assert!(items_details.limit.is_none());
            assert_eq!(items_details.matches.len(), 4);
            assert_eq!(
                items_details.matches[0].locator,
                "page.locator(\"#items li\").nth(0)"
            );

            assert_eq!(outcome.role_not_unique.code(), ErrorCode::TARGET_NOT_UNIQUE);
            let role_details: TargetNotUniqueDetails = outcome.role_not_unique.details().unwrap();
            assert_eq!(role_details.elapsed, 0);
            assert_eq!(role_details.matches.len(), 3);
            assert_eq!(
                role_details.matches[0].locator,
                "page.get_by_role(\"button\", { name: \"save\" }).nth(0)"
            );
        },
    );
    case.check(
        "waiting click hitting timeout.action on two matches raises target_not_unique with limit and Rust spelling",
        || {
            assert_eq!(
                outcome.deadline_not_unique.code(),
                ErrorCode::TARGET_NOT_UNIQUE
            );
            let details: TargetNotUniqueDetails = outcome.deadline_not_unique.details().unwrap();
            assert!(details.elapsed > 0, "expected elapsed > 0, got {}", details.elapsed);
            assert_eq!(
                details.limit.as_ref().map(|l| l.key.as_str()),
                Some("timeout.action")
            );
            assert_eq!(details.matches.len(), 2);
            assert_eq!(
                details.matches[0].locator,
                "page.locator(\"#target\").nth(0)"
            );
        },
    );
    case.check(
        "force click acts through cover on actionability/8 and marks Provenance unguarded",
        || {
            let entries = provenance_entries(env.home(), &outcome.short_run_id);
            assert!(
                entries.iter().any(|entry| {
                    entry["action"] == "forced_action"
                        && entry["operation"] == "locator.click"
                        && entry["unguarded"] == json!(true)
                }),
                "expected forced_action unguarded entry in provenance.jsonl, got {entries:?}"
            );
        },
    );
    case.check(
        "target_unsupported names action, accepts and found on actionability/35",
        || {
            assert_eq!(outcome.unsupported.code(), ErrorCode::TARGET_UNSUPPORTED);
            let details: TargetUnsupportedDetails = outcome.unsupported.details().unwrap();
            assert_eq!(details.action, "locator.fill");
            assert_ne!(details.accepts, "");
            assert!(details.found.starts_with("<div"), "{}", details.found);
        },
    );
    case.check(
        "selector_invalid rejects text= and :has-text() naming the locator method",
        || {
            assert_eq!(
                outcome.invalid_text_engine.code(),
                ErrorCode::SELECTOR_INVALID
            );
            let text_details: SelectorInvalidDetails =
                outcome.invalid_text_engine.details().unwrap();
            assert_eq!(text_details.selector, "text=Save Draft");
            assert!(
                text_details.fix.contains("getByText"),
                "{}",
                text_details.fix
            );

            assert_eq!(outcome.invalid_has_text.code(), ErrorCode::SELECTOR_INVALID);
            let has_text_details: SelectorInvalidDetails =
                outcome.invalid_has_text.details().unwrap();
            assert_eq!(has_text_details.selector, "button:has-text('Save')");
            assert!(
                has_text_details.fix.contains("hasText"),
                "{}",
                has_text_details.fix
            );
        },
    );
}

/// Collected observations from `waiters_on_proving_ground_pages`.
struct ProvingGroundWaitersOutcome {
    effects_method: String,
    effects_status: u16,
    done_text: Option<Value>,
    exact_count: u64,
    range_count: u64,
    update1_status: u16,
    update1_bytes_len: usize,
    update1_json: Value,
    board_state: Option<Value>,
}

/// The `waiters-on-proving-ground-pages` client conformance case, linked:
/// exercises `page.wait_for_response` armed across `#go.click()` and
/// `page.wait_for_url` on `navigation/1`, `locator.wait_for_count` with exact
/// and range bounds on `actionability/27` and `actionability/34`, and
/// `page.wait_for_request_finished` + `page.wait_for_load_state(NetworkIdle)`
/// on `live/1` while WebSocket and SSE streams stay open (ADRs 0080 and 0081;
/// issue #1299).
///
/// Covers: `story:11-44`, `story:11-45`, `story:11-46`
#[test]
fn waiters_on_proving_ground_pages() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "waiters-on-proving-ground-pages",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let proving_ground = proving_ground(&env);
    let navigation1 = proving_ground.start_url("navigation/1").unwrap();
    let action27 = proving_ground.start_url("actionability/27").unwrap();
    let action34 = proving_ground.start_url("actionability/34").unwrap();
    let live1 = proving_ground.start_url("live/1").unwrap();

    let outcome = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        // navigation/1: arm wait_for_response across #go click, then wait_for_url on SPA pushState.
        page.goto(&navigation1).await.unwrap();
        let (effects_exchange, _clicked) = page
            .wait_for_response("**/effects")
            .during(page.locator("#go").click())
            .await
            .unwrap();
        let effects_method = effects_exchange.request().method.clone();
        let effects_status = effects_exchange.response().status();
        page.wait_for_url("**/detail").await.unwrap();
        let done_text = page
            .locator("#done")
            .wait_for_function("(el) => (el.textContent === 'done' ? el.textContent : false)")
            .await
            .unwrap();

        // actionability/27: 2x #target narrows to 1x after rerender.
        page.goto(&action27).await.unwrap();
        let exact_count = page
            .locator("#target")
            .wait_for_count(Count::exact(1))
            .await
            .unwrap();

        // actionability/34: 4x #items li matches { min: 2, max: 5 }.
        page.goto(&action34).await.unwrap();
        let range_count = page
            .locator("#items li")
            .wait_for_count(Count {
                min: Some(2),
                max: Some(5),
            })
            .await
            .unwrap();

        // live/1: arm wait_for_request_finished across goto to read body/json, then networkidle settles.
        let (update1, _navigated) = page
            .wait_for_request_finished("**/updates/1")
            .during(page.goto(&live1))
            .await
            .unwrap();
        let update1_status = update1.response().status();
        let update1_bytes_len = update1.response().body().await.unwrap().len();
        let update1_json: Value = update1.response().json().await.unwrap();
        page.wait_for_load_state()
            .state(LoadState::NetworkIdle)
            .await
            .unwrap();
        let board_state = page
            .evaluate(
                "() => ({ \
                    state: document.getElementById('state')?.textContent, \
                    updates: document.getElementById('updates')?.textContent, \
                    socket: document.getElementById('socket')?.textContent, \
                    events: document.getElementById('events')?.textContent \
                })",
            )
            .await
            .unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();

        ProvingGroundWaitersOutcome {
            effects_method,
            effects_status,
            done_text,
            exact_count,
            range_count,
            update1_status,
            update1_bytes_len,
            update1_json,
            board_state,
        }
    });

    case.check(
        "navigation/1 catches POST /effects (204) via armed wait_for_response and resolves SPA wait_for_url",
        || {
            assert_eq!(outcome.effects_method, "POST");
            assert_eq!(outcome.effects_status, 204);
            assert_eq!(outcome.done_text, Some(json!("done")));
        },
    );
    case.check(
        "actionability/27 and actionability/34 resolve locator.wait_for_count for exact and range counts",
        || {
            assert_eq!(outcome.exact_count, 1);
            assert_eq!(outcome.range_count, 4);
        },
    );
    case.check(
        "live/1 reads wait_for_request_finished body/json and resolves networkidle while WS and SSE stay open",
        || {
            assert_eq!(outcome.update1_status, 200);
            assert!(outcome.update1_bytes_len > 0);
            assert_eq!(outcome.update1_json["update"], json!(1));
            assert!(
                outcome.update1_json["reading"]
                    .as_str()
                    .is_some_and(|reading| reading.starts_with("R-")),
                "{}",
                outcome.update1_json
            );
            let board = outcome.board_state.as_ref().expect("board state");
            assert_eq!(board["state"], json!("settled"));
            assert_eq!(board["updates"], json!("6"));
            assert_ne!(board["socket"], json!("0"));
            assert_ne!(board["events"], json!("0"));
        },
    );
}
