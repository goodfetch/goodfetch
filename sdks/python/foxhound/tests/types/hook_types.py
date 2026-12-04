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

from typing import TYPE_CHECKING, assert_type

if TYPE_CHECKING:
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

    # Misspelled Label handle fails type-checking
    crawl.before_request(labels=[boook])  # type: ignore[name-defined]  # noqa: F821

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

    del sync_before, sync_after, sync_ready, sync_rec
