"""Type tests for Python Crawl Hooks in code (ADR 0104; stories 11-1041, 11-1042).

Checked by pyright and mypy --strict:
- Single-Label Hooks receive a typed Payload on `ctx.request.payload`.
- Mixed-Label lists collapse to `object` (accessing a Label-specific field fails).
- Unscoped Hooks receive `object`.
- Misspelled Label handles fail to type-check.
- `before_record_commit` types `ctx.record` by a single Dataset handle, collapsing
  mixed lists and unscoped Hooks to `object`.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, NoReturn, assert_type

from goodfetch_collie_client.generated.models import HookFailedDetails

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.errors import HookFailedError
    from goodfetch_foxhound import (
        AfterResponseContext,
        AsyncAfterResponseContext,
        AsyncBeforeRecordCommitContext,
        AsyncBeforeRequestContext,
        AsyncCrawl,
        AsyncPageHookContext,
        BeforeRecordCommitContext,
        BeforeRequestContext,
        Crawl,
        PageHookContext,
        RequestChange,
        ResponseChange,
    )
    from pydantic import BaseModel

    class Book(BaseModel):
        """Book Payload."""

        shelf: int

    class Author(BaseModel):
        """Author Payload."""

        code: str

    class BookRecord(BaseModel):
        """Book Record."""

        title: str

    class ReviewRecord(BaseModel):
        """Review Record."""

        rating: int


def async_hook_scoping(crawl: AsyncCrawl) -> None:
    """AsyncCrawl Hook decorators type Payloads and Records from handles."""
    book = crawl.label("book", payload=Book)
    author = crawl.label("author", payload=Author)
    titles = crawl.dataset("titles", schema=BookRecord)
    reviews = crawl.dataset("reviews", schema=ReviewRecord)

    @crawl.before_request(labels=[book], name="one_book")
    async def one_book(ctx: AsyncBeforeRequestContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")
        _shelf: int = ctx.request.payload.shelf
        del _shelf

    @crawl.before_request(labels=[book, author], name="mixed")
    async def mixed(ctx: AsyncBeforeRequestContext[object]) -> None:
        assert_type(ctx.request.payload, object)
        _bad = ctx.request.payload.shelf  # type: ignore[attr-defined]
        del _bad

    @crawl.after_response
    async def all_responses(ctx: AsyncAfterResponseContext[object]) -> None:
        assert_type(ctx.request.payload, object)
        _status: int = ctx.response.status
        del _status

    @crawl.before_navigation(labels=[book])
    async def before_nav(ctx: AsyncPageHookContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")
        _stage = ctx.stage
        del _stage

    @crawl.after_navigation(labels=[book])
    async def after_nav(ctx: AsyncPageHookContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")

    @crawl.page_ready(labels=[book])
    async def ready(ctx: AsyncPageHookContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")

    @crawl.before_record_commit(datasets=[titles], labels=[book])
    async def check_title(ctx: AsyncBeforeRecordCommitContext[BookRecord]) -> None:
        assert_type(ctx.record, "BookRecord")
        _title: str = ctx.record.title
        del _title

    @crawl.before_record_commit(datasets=[titles, reviews])
    async def mixed_records(ctx: AsyncBeforeRecordCommitContext[object]) -> None:
        assert_type(ctx.record, object)
        _bad = ctx.record.title  # type: ignore[attr-defined]
        del _bad

    # Undefined Label handle fails type-checking
    crawl.before_request(labels=[missing_label])  # type: ignore[name-defined]  # noqa: F821

    del (
        one_book,
        mixed,
        all_responses,
        before_nav,
        after_nav,
        ready,
        check_title,
        mixed_records,
    )


def sync_hook_scoping(crawl: Crawl) -> None:
    """Sync Crawl Hook decorators type Payloads and Records identically."""
    book = crawl.label("book", payload=Book)
    titles = crawl.dataset("titles", schema=BookRecord)

    @crawl.before_request(labels=[book])
    def sync_before(ctx: BeforeRequestContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")

    @crawl.after_response(labels=[book])
    def sync_after(ctx: AfterResponseContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")

    @crawl.page_ready(labels=[book])
    def sync_ready(ctx: PageHookContext[Book]) -> None:
        assert_type(ctx.request.payload, "Book")

    @crawl.before_record_commit(datasets=[titles])
    def sync_rec(ctx: BeforeRecordCommitContext[BookRecord]) -> None:
        assert_type(ctx.record, "BookRecord")

    # Ending calls are typed `NoReturn` (story:11-1044)
    @crawl.before_request(labels=[book])
    def skip_req(ctx: BeforeRequestContext[Book]) -> NoReturn:
        ctx.skip("done")

    @crawl.after_response(labels=[book])
    def block_or_retry(ctx: AfterResponseContext[Book]) -> NoReturn:
        if ctx.response.status == 429:
            ctx.block("rate_limit", "soft")
        ctx.retry("again")

    @crawl.before_record_commit(datasets=[titles])
    def drop_or_reject(ctx: BeforeRecordCommitContext[BookRecord]) -> NoReturn:
        if ctx.record.title == "":
            ctx.drop("empty")
        ctx.reject("invalid")

    # Valid typed stage returns (story:11-1043)
    @crawl.before_request(labels=[book])
    def valid_before(ctx: BeforeRequestContext[Book]) -> RequestChange:
        del ctx
        return {"url": "https://catalog.test/2", "headers": {"X-A": "1", "X-B": None}}

    @crawl.after_response(labels=[book])
    def valid_after(ctx: AfterResponseContext[Book]) -> ResponseChange:
        del ctx
        return {"body": "<html></html>"}

    @crawl.before_record_commit(datasets=[titles])
    def valid_rec(ctx: BeforeRecordCommitContext[BookRecord]) -> BookRecord:
        return ctx.record

    # Cross-stage return types fail type-checking (story:11-1043)
    def wrong_before(ctx: BeforeRequestContext[Book]) -> ResponseChange:
        del ctx
        return {"body": "<html></html>"}

    def wrong_after(ctx: AfterResponseContext[Book]) -> RequestChange:
        del ctx
        return {"url": "https://catalog.test/2"}

    def wrong_page(ctx: PageHookContext[Book]) -> RequestChange:
        del ctx
        return {"url": "https://catalog.test/2"}

    def wrong_rec(ctx: BeforeRecordCommitContext[BookRecord]) -> RequestChange:
        del ctx
        return {"url": "https://catalog.test/2"}

    crawl.before_request(labels=[book])(wrong_before)  # type: ignore[arg-type]
    crawl.after_response(labels=[book])(wrong_after)  # type: ignore[arg-type]
    crawl.page_ready(labels=[book])(wrong_page)  # type: ignore[arg-type]
    crawl.before_record_commit(datasets=[titles])(wrong_rec)  # type: ignore[arg-type]

    # No SDK member registers `request_ended` or a failed-request handler (11-1048)
    _ = crawl.request_ended  # type: ignore[attr-defined]
    _ = crawl.on_failed_request  # type: ignore[attr-defined]
    _ = crawl.failed_request_handler  # type: ignore[attr-defined]

    # HookFailedError and HookFailedDetails live in goodfetch_collie_client (11-1046)
    def check_hook_failed(err: HookFailedError) -> None:
        assert_type(err.typed_details, HookFailedDetails | None)

    del (
        check_hook_failed,
        sync_before,
        sync_after,
        sync_ready,
        sync_rec,
        skip_req,
        block_or_retry,
        drop_or_reject,
        valid_before,
        valid_after,
        valid_rec,
    )
