"""A program's pages and their responses, on the real engine.

The engine is Collie's executable of the same commit, three ways: async on
asyncio, async on Trio and through the sync `Collie`. It launches the
browser of the test's own Browser cache and reaches the test's Proving
ground (`with_browser`). `goto`, `reload`, `go_back`, `go_forward` and
`request` answer a `Response`, whose body reads, decodes and fails as ADRs
0085, 0118 and 0119 say. Rust's `tests/it/sdk/page.rs` and TypeScript's
`page.test.ts` are its twins.
"""

import json
import re
from collections.abc import Mapping
from datetime import timedelta
from pathlib import Path
from typing import cast
from urllib.parse import urljoin

import anyio
import anyio.to_thread
import pytest
from collie_calls import failure, locator_on, open_collie, response_on
from goodfetch_collie import (
    AsyncExchange,
    AsyncResponse,
    BodyUnavailableError,
    ClosedError,
    ResponseNotJSONError,
    ResponseTruncatedError,
    SelectorInvalidError,
    SettingInvalidError,
    TargetNotUniqueError,
    TargetUnsupportedError,
    TooManyRedirectsError,
)
from goodfetch_collie_client.generated.models import (
    FormatsRequest,
    PageField,
    SelectOption,
    UrlMatcher,
)
from goodfetch_test_support import ClientCaseRecord, ProvingGround, Way, three_ways

FETCH_EDGE = "fetch-edge.test"
"""The Proving ground's host of edge cases of the HTTP layer."""


@pytest.fixture
def proving_ground_seed() -> int:
    """The Proving ground's own seed for these tests."""
    return 3394


@pytest.fixture
def with_browser() -> bool:
    """The engine opens pages on the Browser cache laid out in the test's home."""
    return True


async def start_url(proving_ground: ProvingGround, task: str) -> str:
    """The URL the Proving ground's task `task` starts at, read off the event loop."""
    return await anyio.to_thread.run_sync(proving_ground.start_url, task)


def _read_provenance_entries(home: str, run_id: str) -> list[dict[str, object]]:
    """Reads `trace/provenance.jsonl` for `run_id` under `home`."""
    provenance_path = next(Path(home).glob(f"**/runs/{run_id}/trace/provenance.jsonl"))
    return [
        cast("dict[str, object]", json.loads(line))
        for line in provenance_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


@pytest.mark.covers("story:11-84", "story:11-85", "operation:response.body")
@three_ways
async def test_a_navigations_response_gives_its_head_and_its_documents_text(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """Its text decodes the document as the browser did; a 200 is `ok`."""
    product = await start_url(proving_ground, "catalog/2")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    navigated = await page.goto(product)
    assert navigated is not None, "a document has a response"
    response = response_on(way, navigated)
    text = await response.text()
    body = await response.body()
    await run.finish()
    await collie.close()

    assert (response.status, response.url, response.ok) == (200, product, True)
    assert response.headers.get("content-type", "").startswith("text/html")
    assert response.encoding == "UTF-8"
    assert '<h1 class="name">' in text
    assert text == body.decode("utf-8", "replace")


@pytest.mark.covers("story:11-77")
@pytest.mark.client_case(id="page-form-program", mode="attached")
@three_ways
async def test_the_form_program_fills_and_sends_the_form_and_reads_its_markdown(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """A field filled, a box clicked, Enter pressed, the end state's Markdown read."""
    form = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    navigated = await page.goto(form)
    await locator_on(way, page, "#name").fill("Goodfetch")
    await locator_on(way, page, "#consent").click()
    await locator_on(way, page, "#submit").press("Enter")
    await locator_on(way, page, "#done:not(:empty)").wait_for()
    formats = await page.formats(
        FormatsRequest.model_validate({"markdown": {"content": "full"}})
    )
    await page.close()
    report = await run.finish()
    await collie.close()

    with client_case.check("goto answers the form page's document"):
        assert navigated is not None
        assert navigated.status == 200
    with client_case.check("the page reached its end state: the form was sent"):
        assert "done" in (formats.markdown or "")
    with client_case.check("the Run finished"):
        assert report.lifecycle == "finished"


@pytest.mark.covers("story:11-84")
@pytest.mark.client_case(id="goto-404-returns-the-response", mode="attached")
@three_ways
async def test_goto_answers_the_response_of_a_404(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """A 404 is a value, the document's response, which is not `ok`."""
    start = await start_url(proving_ground, "statuses/1")
    missing = urljoin(start, "/errors/404")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    navigated = await page.goto(missing)
    await run.finish()
    await collie.close()

    with client_case.check("a 404 is a value: the document's Response"):
        assert navigated is not None, "a 404 is a response"
        assert (navigated.status, navigated.url, navigated.ok) == (
            404,
            missing,
            False,
        )


@pytest.mark.covers("story:11-77")
@pytest.mark.client_case(id="second-new-page-in-the-default-session", mode="attached")
@three_ways
async def test_a_runs_second_page_opens_in_its_session_and_another_sessions_apart(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """The second page reads what the first stored; another Session's reads none."""
    form = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    first = await run.new_page()
    second = await run.new_page()
    session = await run.new_session()
    other = await session.new_page()
    for page in (first, second, other):
        await page.goto(form)

    await first.evaluate("localStorage.setItem('kept', 'by the first page')")
    shared = await second.evaluate("localStorage.getItem('kept')")
    apart = await other.evaluate("localStorage.getItem('kept')")
    await run.finish()
    await collie.close()

    with client_case.check("the second page reads what the first stored: one Session"):
        assert shared == "by the first page"
    with client_case.check("a page of another Session reads nothing of it"):
        assert apart is None


PRODUCT_FIELDS = {
    "id": PageField.model_validate({"locator": {"kind": "css", "selector": "span.id"}}),
    "name": PageField.model_validate(
        {"locator": {"kind": "css", "selector": "h1.name"}}
    ),
    "price": PageField.model_validate(
        {
            "locator": {"kind": "css", "selector": "span.price"},
            "attribute": "data-price",
            "transform": {"kind": "number", "locale": "en"},
        }
    ),
    "missing": PageField.model_validate(
        {"locator": {"kind": "css", "selector": ".no-such-element"}}
    ),
}
"""The fields of the Proving ground's product page, and one no element answers."""


@pytest.mark.covers("story:11-77", "operation:page.read")
@pytest.mark.client_case(id="page-read-fields", mode="attached")
@three_ways
async def test_reads_a_product_pages_fields_in_one_call(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """The oracle verifies the Record; a field with no element is `None`, with why."""
    product = await start_url(proving_ground, "catalog/2")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()
    await page.goto(product)

    read = await page.read(PRODUCT_FIELDS)
    await run.finish()
    await collie.close()
    record = {name: value for name, value in read.values.items() if name != "missing"}
    answer = await anyio.to_thread.run_sync(
        proving_ground.judge,
        {"task": "catalog/2", "status": "success", "records": [record]},
    )
    client_case.oracle_answer(answer)

    with client_case.check("the oracle verifies the Record the fields answer"):
        assert answer.outcome == "verified"
    with client_case.check("the number field answers a number"):
        assert isinstance(record["price"], float | int)
    with client_case.check("a field with no element is None, with its reason"):
        assert read.values["missing"] is None
        assert [(unread.field, unread.reason) for unread in read.unread or []] == [
            ("/missing", "no_element")
        ]


@pytest.mark.covers("story:11-77", "error:closed")
@pytest.mark.client_case(id="closed-page-raises-closed", mode="attached")
@three_ways
async def test_a_closed_page_and_a_locator_built_on_it_raise_closed(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """`goto` on the closed page and a click of its Locator raise `ClosedError`."""
    form = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()
    await page.goto(form)

    button = locator_on(way, page, "#submit")
    await page.close()
    navigation = await failure(page.goto(form))
    click = await failure(button.click())
    await run.finish()
    await collie.close()

    with client_case.check("goto on the closed page fails with closed"):
        assert isinstance(navigation, ClosedError)
        assert (navigation.code, navigation.group) == ("closed", "program")
    with client_case.check("a locator of the closed page fails with closed"):
        assert isinstance(click, ClosedError)
        assert (click.code, click.group) == ("closed", "program")


@pytest.mark.covers("story:11-84", "operation:page.goto")
@pytest.mark.client_case(
    id="goto-skips-a-redirects-retry-after-and-answers-none-for-a-file",
    mode="attached",
)
@three_ways
async def test_goto_skips_a_redirects_retry_after_and_answers_none_for_a_file(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """A program's own `goto` is outside Politeness, and a file is a download.

    The redirect's `Retry-After` asks for an hour, far past
    `timeout.navigation`, so its target answering is the proof, with no
    measured time (ADRs 0086, 0118). The PDF answers no response and the
    page keeps its document, which a reload loads again (ADR 0119).
    """
    redirect = proving_ground.url(FETCH_EDGE, "/retry-after/302/seconds/long")
    target = proving_ground.url(FETCH_EDGE, "/target")
    document = await start_url(proving_ground, "catalog/2")
    file = urljoin(await start_url(proving_ground, "files/2"), "/files/report.pdf")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    followed = await page.goto(redirect)
    await page.goto(document)
    downloaded = await page.goto(file)
    reloaded = await page.reload()
    await run.finish()
    await collie.close()

    with client_case.check(
        "a 302 whose Retry-After asks for an hour is followed at once"
    ):
        assert followed is not None
        assert (followed.status, followed.url) == (200, target)
    with client_case.check("a goto to a file the browser downloads answers None"):
        assert downloaded is None
    with client_case.check("the page keeps its document, which a reload loads again"):
        assert reloaded is not None
        assert (reloaded.status, reloaded.url) == (200, document)


@pytest.mark.covers(
    "story:11-85",
    "operation:page.request",
    "operation:response.body",
    "error:response_not_json",
)
@three_ways
async def test_text_honours_a_legacy_charset_and_json_ignores_a_bom(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """`Shift_JIS` from the `Content-Type`; JSON after a BOM; no JSON names the URL."""
    shift_jis = proving_ground.url(FETCH_EDGE, "/text/shift-jis")
    bom = proving_ground.url(FETCH_EDGE, "/json/bom")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    text_response = response_on(way, await page.request(shift_jis))
    japanese = await text_response.text()
    not_json = await failure(text_response.json())
    parsed = await response_on(way, await page.request(bom)).json()
    await run.finish()
    await collie.close()

    assert (japanese, parsed) == ("日本語", {"bom": True})
    assert isinstance(not_json, ResponseNotJSONError)
    assert not_json.url == shift_jis


@pytest.mark.covers(
    "story:11-85",
    "operation:page.goto",
    "operation:page.wait_for_request_finished",
    "operation:response.body",
)
@three_ways
async def test_navigation_and_finished_waiter_decode_browser_detected_document_charset(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """Browser-detected `document.characterSet` propagates to `BodyHandle.encoding`."""
    undeclared = proving_ground.url("1.encodings.test", "/pages/undeclared-legacy")
    then = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    plain = await page.goto(undeclared)
    assert plain is not None, "a document has a response"
    plain_response = response_on(way, plain)
    plain_encoding = plain_response.encoding
    plain_text = await plain_response.text()
    await page.goto(then)

    finished: list[AsyncExchange] = []
    navigated: list[AsyncResponse | None] = []
    matcher = UrlMatcher.model_validate(
        {"kind": "glob", "pattern": "**/pages/undeclared-legacy"}
    )

    async def wait_finished() -> None:
        finished.append(await page.wait_for_request_finished(url=matcher))

    async with anyio.create_task_group() as group:
        group.start_soon(wait_finished)
        await anyio.wait_all_tasks_blocked()
        navigated.append(await page.goto(undeclared))

    [exchange] = finished
    [went] = navigated
    assert went is not None, "a document has a response"
    went_response = response_on(way, went)
    went_encoding = went_response.encoding
    await page.goto(then)
    kept_text = await went_response.text()
    await run.finish()
    await collie.close()

    assert plain_encoding == "Shift_JIS"
    assert "日本語" in plain_text
    assert went_encoding == "Shift_JIS"
    assert (
        exchange.request.url,
        exchange.response.status,
        exchange.response.request_id,
    ) == (undeclared, 200, went_response.request_id)
    assert "日本語" in kept_text
    assert kept_text == plain_text


@pytest.mark.covers("story:11-85", "operation:page.request", "operation:response.body")
@three_ways
async def test_page_request_decodes_html_meta_and_xml_declaration(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """Late HTML `<meta>` and XML declarations decode from `BodyHandle.encoding`."""
    late_meta = proving_ground.url("1.encodings.test", "/pages/late-meta-in-head")
    xhtml = proving_ground.url("1.encodings.test", "/xhtml/declared")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    meta_response = response_on(way, await page.request(late_meta))
    meta_encoding = meta_response.encoding
    meta_text = await meta_response.text()

    xml_response = response_on(way, await page.request(xhtml))
    xml_encoding = xml_response.encoding
    xml_text = await xml_response.text()
    await run.finish()
    await collie.close()

    assert meta_encoding is None
    assert "Русский язык" in meta_text
    assert xml_encoding is None
    assert "Русский язык" in xml_text
    assert "Москва — столица России." in xml_text


@pytest.mark.covers(
    "story:11-85", "operation:response.body", "error:response_truncated"
)
@three_ways
async def test_a_cut_body_raises_response_truncated_from_body_text_and_json(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """A body cut mid-transfer is never read as whole."""
    cut = proving_ground.url(FETCH_EDGE, "/cut/content-length")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    response = response_on(way, await page.request(cut))
    failures = [
        await failure(response.body()),
        await failure(response.text()),
        await failure(response.json()),
    ]
    await run.finish()
    await collie.close()

    assert [type(failed) for failed in failures] == [ResponseTruncatedError] * 3


@pytest.mark.covers("story:11-85", "operation:response.body", "error:body_unavailable")
@three_ways
async def test_a_dropped_body_raises_body_unavailable_naming_the_waiter(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """The browser drops a document's body once the page navigates away."""
    first = await start_url(proving_ground, "catalog/2")
    then = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    left = await page.goto(first)
    assert left is not None, "a document has a response"
    await page.goto(then)
    dropped = await failure(response_on(way, left).text())
    await run.finish()
    await collie.close()

    assert isinstance(dropped, BodyUnavailableError)
    assert "wait_for_request_finished" in (dropped.fix or ""), dropped


@pytest.mark.covers(
    "story:11-84", "operation:page.go_back", "operation:page.go_forward"
)
@three_ways
async def test_back_and_forward_answer_the_documents_response_and_none_past_the_history(
    way: Way, env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """A cross-document entry loads and answers its document's response."""
    first = await start_url(proving_ground, "catalog/2")
    then = await start_url(proving_ground, "actionability/20")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()
    await page.goto(first)
    await page.goto(then)

    back = await page.go_back()
    forward = await page.go_forward()
    past = await page.go_forward()
    await run.finish()
    await collie.close()

    assert back is not None, "the first document's entry"
    assert forward is not None, "the second document's entry"
    assert (back.url, forward.url, past) == (first, then, None)


@pytest.mark.covers("story:11-87", "operation:page.request")
@pytest.mark.client_case(
    id="page-request-sends-the-sessions-cookie-through-its-proxy", mode="attached"
)
@three_ways
async def test_page_request_sends_the_sessions_cookie_through_its_proxy(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """On a Run whose `proxy.server` is the open proxy, as its record shows."""
    open_proxy = proving_ground.fixtures.proxies["open"]
    storage = proving_ground.url("scope.test", "/storage?mark=page-request")
    about = proving_ground.url("scope.test", "/about?by=page-request")
    collie = await open_collie(way, env)
    run = await collie.start(settings={"proxy": {"server": f"http://{open_proxy}"}})
    page = await run.new_page()
    await page.goto(storage)

    response = await page.request(about)
    await run.finish()
    await collie.close()
    observations = await anyio.to_thread.run_sync(proving_ground.observations)

    requests = cast("list[dict[str, object]]", observations["requests"])
    relays = cast("list[dict[str, object]]", observations.get("relays", []))
    with client_case.check("`page.request` from the Session answers 200"):
        assert response.status == 200
    with client_case.check("it sends the cookie a page of its Session got"):
        assert [
            request["cookies"]
            for request in requests
            if (request["host"], request["target"])
            == ("scope.test", "/about?by=page-request")
        ] == [[["mark", "page-request"]]]
    with client_case.check("it leaves through the Run's proxy"):
        assert any(
            relay["proxy"] == "open"
            and relay["outcome"] == "relayed"
            and str(relay["target"]).endswith("/about?by=page-request")
            for relay in relays
        ), relays


@pytest.mark.covers(
    "story:11-87",
    "operation:page.request",
    "error:too_many_redirects",
    "error:setting_invalid",
)
@pytest.mark.client_case(
    id="page-request-follows-its-max-redirects-and-refuses-a-count-above-19",
    mode="attached",
)
@three_ways
async def test_page_request_follows_its_max_redirects_and_refuses_a_count_above_19(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """On the Proving ground's chain of 5 redirects (ADR 0118)."""
    chain = proving_ground.url(FETCH_EDGE, "/redirect/hops/5")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    refused = await failure(page.request(chain, max_redirects=20))
    unfollowed = await page.request(chain, max_redirects=0)
    within = await page.request(chain, max_redirects=5)
    past = await failure(page.request(chain, max_redirects=3))
    await run.finish()
    await collie.close()

    with client_case.check("`max_redirects` 20 is refused, naming the option"):
        assert isinstance(refused, SettingInvalidError), refused
        assert refused.details.get("key") == "max_redirects", refused.details
    with client_case.check("`max_redirects` 0 answers the 3xx itself"):
        assert unfollowed.status == 302
        assert unfollowed.url.endswith("/redirect/hops/5"), unfollowed.url
        assert unfollowed.headers.get("location") == "/redirect/hops/4"
    with client_case.check("a chain within its count answers its last response"):
        assert within.status == 200
        assert within.url.endswith("/redirect/hops/0"), within.url
    with client_case.check(
        "past its count, `too_many_redirects` names the chain, its hops and the option"
    ):
        assert isinstance(past, TooManyRedirectsError), past
        hops = cast("list[str]", past.details["hops"])
        assert (past.url, len(hops), past.details["limit"]) == (
            chain,
            3,
            {"kind": "option", "name": "max_redirects", "count": 3},
        )


@pytest.mark.covers(
    "story:11-78",
    "story:11-79",
    "story:11-80",
    "operation:locator.select_option",
    "operation:locator.fill",
    "operation:locator.click",
    "operation:locator.count",
    "operation:locator.is_visible",
    "operation:locator.is_hidden",
    "error:target_not_unique",
    "error:target_unsupported",
    "error:selector_invalid",
)
@pytest.mark.client_case(id="locators-on-proving-ground-pages", mode="attached")
@three_ways
async def test_locators_on_proving_ground_pages(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """Semantic locators, instant queries, and locator errors across Proving ground."""
    search = await start_url(proving_ground, "quotes/1")
    action8 = await start_url(proving_ground, "actionability/8")
    action9 = await start_url(proving_ground, "actionability/9")
    action34 = await start_url(proving_ground, "actionability/34")
    action35 = await start_url(proving_ground, "actionability/35")
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()
    await page.goto(search)

    author = page.get_by_label("Author")
    await way.api(author, author).select_option([SelectOption(value="Cleo Marsh")])
    tag = page.get_by_label("Tag", exact=True)
    await way.api(tag, tag).select_option([SelectOption(value="inspirational")])
    confirm = page.get_by_label("Confirm the tag")
    await way.api(confirm, confirm).fill("inspirational")
    submit = page.get_by_role("button", name="Search")
    await way.api(submit, submit).click()

    alert = page.get_by_role("alert")
    alert_api = way.api(alert, alert)
    await alert_api.wait_for()
    alert_text = await alert_api.evaluate_all(
        "(els) => els[0]?.textContent?.trim() ?? ''"
    )
    assert isinstance(alert_text, str)
    match = re.fullmatch(r"Type (.+) to confirm the tag\.", alert_text)
    assert match is not None, f"unexpected alert text: {alert_text!r}"

    await way.api(confirm, confirm).fill(match.group(1))
    await way.api(submit, submit).click()

    heading = page.get_by_role("heading", name=re.compile(r"Quotes by Cleo Marsh"))
    await way.api(heading, heading).wait_for()

    quotes = locator_on(way, page, "ul.quotes li.quote")
    quote_count = await quotes.count()
    quote_items = await quotes.all()

    evaluated = await quotes.evaluate_all(
        "(els) => els.map((el) => ({ "
        "id: el.dataset.id, "
        "text: el.querySelector('.text')?.textContent ?? '', "
        "author: el.querySelector('.author')?.textContent ?? '', "
        "tag: el.querySelector('.tag')?.textContent ?? '' "
        "}))"
    )
    assert isinstance(evaluated, list)
    records = cast("list[dict[str, object]]", evaluated)

    # actionability/34: instant queries and immediate target_not_unique
    await page.goto(action34)
    items_raw = page.locator("#items li")
    items = way.api(items_raw, items_raw)
    items_count = await items.count()
    items_all = await items.all()
    first = way.api(items_raw.first, items_raw.first)
    last = way.api(items_raw.last, items_raw.last)
    first_visible = await first.is_visible()
    first_hidden = await first.is_hidden()
    last_visible = await last.is_visible()
    last_hidden = await last.is_hidden()
    absent = locator_on(way, page, "#does-not-exist")
    absent_visible = await absent.is_visible()
    absent_count = await absent.count()
    items_not_unique = await failure(items.is_visible())

    # actionability/35: semantic target_not_unique, target_unsupported, selector_invalid
    await page.goto(action35)
    save_buttons = page.get_by_role("button", name="save")
    role_not_unique = await failure(way.api(save_buttons, save_buttons).is_visible())
    unsupported = await failure(locator_on(way, page, "#text-wrap").fill("hi"))
    invalid_text_engine = await failure(
        locator_on(way, page, "text=Save Draft").click()
    )
    invalid_has_text = await failure(
        locator_on(way, page, "button:has-text('Save')").click()
    )

    await run.finish()

    # Short-timeout Run on the same Collie: deadline target_not_unique (actionability/9)
    # and force clicking through a cover with Provenance unguarded (actionability/8).
    short_run = await collie.start(
        settings={"timeout": {"action": timedelta(milliseconds=300)}}
    )
    short_page = await short_run.new_page()
    await short_page.goto(action9)
    deadline_not_unique = await failure(locator_on(way, short_page, "#target").click())
    await short_page.goto(action8)
    await locator_on(way, short_page, "#target").click(force=True)
    await short_run.finish()

    await collie.close()

    answer = await anyio.to_thread.run_sync(
        proving_ground.judge,
        {"task": "quotes/1", "status": "success", "records": records},
    )
    provenance_entries = await anyio.to_thread.run_sync(
        _read_provenance_entries, env["GOODFETCH_HOME"], short_run.id
    )

    with client_case.check(
        "quotes/1 dependent-fields form is filled without sleep and verified by oracle"
    ):
        assert quote_count >= 1
        assert len(quote_items) == quote_count
        assert answer.outcome == "verified", answer
    with client_case.check(
        "instant count, all, is_visible and is_hidden answer on actionability/34"
    ):
        assert items_count == 4
        assert len(items_all) == 4
        assert (first_visible, first_hidden, last_visible, last_hidden) == (
            True,
            False,
            False,
            True,
        )
        assert (absent_visible, absent_count) == (False, 0)
    with client_case.check(
        "target_not_unique carries matches in Python spelling with elapsed 0"
    ):
        assert isinstance(items_not_unique, TargetNotUniqueError), items_not_unique
        assert items_not_unique.typed_details is not None
        assert items_not_unique.typed_details.elapsed == 0
        assert items_not_unique.limit is None
        assert len(items_not_unique.typed_details.matches) == 4
        assert (
            items_not_unique.typed_details.matches[0].locator
            == 'page.locator("#items li").nth(0)'
        )

        assert isinstance(role_not_unique, TargetNotUniqueError), role_not_unique
        assert role_not_unique.typed_details is not None
        assert role_not_unique.typed_details.elapsed == 0
        assert len(role_not_unique.typed_details.matches) == 3
        assert (
            role_not_unique.typed_details.matches[0].locator
            == 'page.get_by_role("button", name="save").nth(0)'
        )
    with client_case.check(
        "waiting click hitting timeout.action raises target_not_unique in Python"
    ):
        assert isinstance(deadline_not_unique, TargetNotUniqueError), (
            deadline_not_unique
        )
        assert deadline_not_unique.typed_details is not None
        assert deadline_not_unique.typed_details.elapsed > 0
        assert deadline_not_unique.limit is not None
        assert deadline_not_unique.limit.key == "timeout.action"
        assert len(deadline_not_unique.typed_details.matches) == 2
        assert (
            deadline_not_unique.typed_details.matches[0].locator
            == 'page.locator("#target").nth(0)'
        )
    with client_case.check(
        "force click acts through cover and marks Provenance unguarded"
    ):
        assert any(
            entry.get("action") == "forced_action"
            and entry.get("operation") == "locator.click"
            and entry.get("unguarded") is True
            for entry in provenance_entries
        ), provenance_entries
    with client_case.check(
        "target_unsupported names action, accepts and found on actionability/35"
    ):
        assert isinstance(unsupported, TargetUnsupportedError), unsupported
        assert unsupported.typed_details is not None
        assert unsupported.typed_details.action == "locator.fill"
        assert unsupported.typed_details.accepts
        assert unsupported.typed_details.found.startswith("<div")
    with client_case.check(
        "selector_invalid rejects text= and :has-text() naming the locator method"
    ):
        assert isinstance(invalid_text_engine, SelectorInvalidError), (
            invalid_text_engine
        )
        assert invalid_text_engine.typed_details is not None
        assert invalid_text_engine.typed_details.selector == "text=Save Draft"
        assert invalid_text_engine.fix is not None
        assert "getByText" in invalid_text_engine.fix

        assert isinstance(invalid_has_text, SelectorInvalidError), invalid_has_text
        assert invalid_has_text.typed_details is not None
        assert invalid_has_text.typed_details.selector == "button:has-text('Save')"
        assert invalid_has_text.fix is not None
        assert "hasText" in invalid_has_text.fix


@pytest.mark.covers("story:11-44", "story:11-45", "story:11-46")
@pytest.mark.client_case(id="waiters-on-proving-ground-pages", mode="attached")
@three_ways
async def test_waiters_on_proving_ground_pages(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """App-state waiters across live Proving ground pages."""
    navigation1 = await start_url(proving_ground, "navigation/1")
    action27 = await start_url(proving_ground, "actionability/27")
    action34 = await start_url(proving_ground, "actionability/34")
    live1 = await start_url(proving_ground, "live/1")

    if way is Way.SYNC:

        def _play_sync() -> tuple[
            str, int, object, int, int, int, bytes, object, object
        ]:
            from goodfetch_collie import Collie

            collie = Collie.connect(env=env)
            run = collie.start()
            page = run.new_page()

            page.goto(navigation1)
            with page.expect_response("**/effects") as info:
                page.locator("#go").click()
            ex = info.value
            effects_method, effects_status = ex.request.method, ex.response.status
            page.wait_for_url("**/detail")
            done_text = page.locator("#done").wait_for_function(
                "(el) => (el.textContent === 'done' ? el.textContent : false)"
            )

            page.goto(action27)
            exact_count = page.locator("#target").wait_for_count(1)

            page.goto(action34)
            range_count = page.locator("#items li").wait_for_count({"min": 2, "max": 5})

            with page.expect_request_finished("**/updates/1") as fin_info:
                page.goto(live1)
            fin = fin_info.value
            update1_status = fin.response.status
            update1_bytes = fin.response.body()
            update1_json = fin.response.json()

            page.wait_for_load_state("networkidle")
            board_state = page.evaluate(
                "() => ({"
                " state: document.getElementById('state')?.textContent,"
                " updates: document.getElementById('updates')?.textContent,"
                " socket: document.getElementById('socket')?.textContent,"
                " events: document.getElementById('events')?.textContent"
                " })"
            )

            run.finish()
            collie.close()
            return (
                effects_method,
                effects_status,
                done_text,
                exact_count,
                range_count,
                update1_status,
                update1_bytes,
                update1_json,
                board_state,
            )

        (
            effects_method,
            effects_status,
            done_text,
            exact_count,
            range_count,
            update1_status,
            update1_bytes,
            update1_json,
            board_state,
        ) = await anyio.to_thread.run_sync(_play_sync)
    else:
        collie = await open_collie(way, env)
        run = await collie.start()
        page = await run.new_page()

        # navigation/1: arm expect_response across #go click, then wait_for_url.
        await page.goto(navigation1)
        async with page.expect_response("**/effects") as info:
            await locator_on(way, page, "#go").click()
        ex = await info.value
        effects_method, effects_status = ex.request.method, ex.response.status
        await page.wait_for_url("**/detail")
        done_text = await locator_on(way, page, "#done").wait_for_function(
            "(el) => (el.textContent === 'done' ? el.textContent : false)"
        )

        # actionability/27: 2x #target narrows to 1x after rerender.
        await page.goto(action27)
        exact_count = await locator_on(way, page, "#target").wait_for_count(1)

        # actionability/34: 4x #items li matches {min: 2, max: 5}.
        await page.goto(action34)
        range_count = await locator_on(way, page, "#items li").wait_for_count(
            {"min": 2, "max": 5}
        )

        # live/1: arm expect_request_finished across goto, then networkidle.
        async with page.expect_request_finished("**/updates/1") as fin_info:
            await page.goto(live1)
        fin = await fin_info.value
        update1_status = fin.response.status
        update1_bytes = await fin.response.body()
        update1_json = await fin.response.json()

        await page.wait_for_load_state("networkidle")
        board_state = await page.evaluate(
            "() => ({"
            " state: document.getElementById('state')?.textContent,"
            " updates: document.getElementById('updates')?.textContent,"
            " socket: document.getElementById('socket')?.textContent,"
            " events: document.getElementById('events')?.textContent"
            " })"
        )

        await run.finish()
        await collie.close()

    with client_case.check(
        "navigation/1 catches POST /effects (204) via armed expect_response"
        " and resolves SPA wait_for_url"
    ):
        assert effects_method == "POST"
        assert effects_status == 204
        assert done_text == "done"

    with client_case.check(
        "actionability/27 and actionability/34 resolve locator.wait_for_count"
        " for exact and range counts"
    ):
        assert exact_count == 1
        assert range_count == 4

    with client_case.check(
        "live/1 reads expect_request_finished body/json and resolves"
        " networkidle while WS and SSE stay open"
    ):
        assert update1_status == 200
        assert len(update1_bytes) > 0
        assert isinstance(update1_json, dict)
        parsed = cast("dict[str, object]", update1_json)
        assert parsed["update"] == 1
        reading = parsed["reading"]
        assert isinstance(reading, str) and reading.startswith("R-")
        assert isinstance(board_state, dict)
        board = cast("dict[str, object]", board_state)
        assert board["state"] == "settled"
        assert board["updates"] == "6"
        assert board["socket"] != "0"
        assert board["events"] != "0"
