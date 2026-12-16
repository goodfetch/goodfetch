//! Blocking Hook contexts (ADRs 0081 and 0104): plain-function twins of
//! [`crate::BeforeRequestContext`], [`crate::AfterResponseContext`],
//! [`crate::PageHookContext`] and [`crate::BeforeRecordCommitContext`].

use std::collections::BTreeMap;

use goodfetch_collie_client::{BoxError, blocking};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::AttemptError;
use serde_json::Value;

use super::AttemptRun;

/// What a blocking `before_request` Hook receives, as
/// [`crate::BeforeRequestContext`].
#[derive(Debug)]
pub struct BeforeRequestContext<P> {
    inner: crate::BeforeRequestContext<P>,
}

impl<P> BeforeRequestContext<P> {
    pub(crate) fn new(inner: crate::BeforeRequestContext<P>) -> Self {
        Self { inner }
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        self.inner.label()
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        self.inner.payload()
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.inner.depth()
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.inner.attempt()
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> AttemptRun {
        AttemptRun::new(
            self.inner.run().clone(),
            blocking::ClientConnection::from(self.inner.connection().clone()),
        )
    }

    /// The Fetch tier about to fetch this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.inner.tier()
    }

    /// The HTTP method the request was enqueued with.
    pub fn method(&self) -> &HttpMethod {
        self.inner.method()
    }

    /// The HTTP body the request was enqueued with, if any.
    pub fn body(&self) -> Option<&HttpBody> {
        self.inner.body()
    }

    /// The request headers built so far.
    pub fn headers(&self) -> &BTreeMap<String, String> {
        self.inner.headers()
    }

    /// The error of the attempt before; `None` on the first attempt.
    pub fn previous_error(&self) -> Option<&AttemptError> {
        self.inner.previous_error()
    }

    /// Ends the request `skipped` with reason `hook` and `message`, as
    /// [`crate::BeforeRequestContext::skip`].
    #[must_use = "a skip is returned from the Hook: `return Err(ctx.skip(…))`"]
    pub fn skip(&self, message: impl Into<String>) -> BoxError {
        self.inner.skip(message)
    }
}

/// What a blocking `after_response` Hook receives, as
/// [`crate::AfterResponseContext`].
#[derive(Debug)]
pub struct AfterResponseContext<P> {
    inner: crate::AfterResponseContext<P>,
}

impl<P> AfterResponseContext<P> {
    // Blocking hook contexts intentionally expose the same inherent request-metadata
    // accessors as `BeforeRequestContext` without requiring a trait import (ADRs 0095, 0099, and 0104).
    // jscpd:ignore-start
    pub(crate) fn new(inner: crate::AfterResponseContext<P>) -> Self {
        Self { inner }
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        self.inner.label()
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        self.inner.payload()
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.inner.depth()
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.inner.attempt()
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> AttemptRun {
        AttemptRun::new(
            self.inner.run().clone(),
            blocking::ClientConnection::from(self.inner.connection().clone()),
        )
    }

    /// The Fetch tier running this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.inner.tier()
    }
    // jscpd:ignore-end

    /// The final response after redirects.
    pub fn response(&self) -> blocking::Response {
        blocking::Response::from_async(self.inner.response().clone())
    }

    /// Ends the attempt `blocked` with `cause` and optional `message`, as
    /// [`crate::AfterResponseContext::block`].
    #[must_use = "a block is returned from the Hook: `return Err(ctx.block(…))`"]
    pub fn block(&self, cause: BlockCause, message: Option<&str>) -> BoxError {
        self.inner.block(cause, message)
    }

    /// Ends the attempt with `retry_requested` and `message`, as
    /// [`crate::AfterResponseContext::retry`].
    #[must_use = "a retry is returned from the Hook: `return Err(ctx.retry(…))`"]
    pub fn retry(&self, message: impl Into<String>) -> BoxError {
        self.inner.retry(message)
    }
}

/// What a blocking `before_navigation`, `after_navigation` or `page_ready`
/// Hook receives, as [`crate::PageHookContext`].
#[derive(Debug)]
pub struct PageHookContext<P> {
    inner: crate::PageHookContext<P>,
}

impl<P> PageHookContext<P> {
    // Blocking hook contexts intentionally expose the same inherent request-metadata
    // accessors as `BeforeRequestContext` without requiring a trait import (ADRs 0095, 0099, and 0104).
    // jscpd:ignore-start
    pub(crate) fn new(inner: crate::PageHookContext<P>) -> Self {
        Self { inner }
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        self.inner.label()
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        self.inner.payload()
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.inner.depth()
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.inner.attempt()
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> AttemptRun {
        AttemptRun::new(
            self.inner.run().clone(),
            blocking::ClientConnection::from(self.inner.connection().clone()),
        )
    }

    /// The Fetch tier running this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.inner.tier()
    }
    // jscpd:ignore-end

    /// Which page stage this Hook is running at.
    pub fn stage(&self) -> &CrawlHookStage {
        self.inner.stage()
    }

    /// Collie's page for this attempt.
    pub fn page(&self) -> blocking::Page {
        blocking::Page::from(self.inner.page().clone())
    }
}

/// What a blocking `before_record_commit` Hook receives, as
/// [`crate::BeforeRecordCommitContext`].
#[derive(Debug)]
pub struct BeforeRecordCommitContext<T> {
    inner: crate::BeforeRecordCommitContext<T>,
}

impl<T> BeforeRecordCommitContext<T> {
    // Blocking hook contexts intentionally expose the same inherent request-metadata
    // accessors as `BeforeRequestContext` without requiring a trait import (ADRs 0095, 0099, and 0104).
    // jscpd:ignore-start
    pub(crate) fn new(inner: crate::BeforeRecordCommitContext<T>) -> Self {
        Self { inner }
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        self.inner.url()
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        self.inner.label()
    }

    /// The request's Payload as JSON.
    pub fn payload(&self) -> &Value {
        self.inner.payload()
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.inner.depth()
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.inner.attempt()
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> AttemptRun {
        AttemptRun::new(
            self.inner.run().clone(),
            blocking::ClientConnection::from(self.inner.connection().clone()),
        )
    }
    // jscpd:ignore-end

    /// The Dataset the Record is about to commit into.
    pub fn dataset(&self) -> &str {
        self.inner.dataset()
    }

    /// The Record about to commit, typed by the Hook's Dataset scope.
    pub fn record(&self) -> &T {
        self.inner.record()
    }

    /// Consumes the context and returns the owned Record, as
    /// [`crate::BeforeRecordCommitContext::into_record`].
    pub fn into_record(self) -> T {
        self.inner.into_record()
    }

    /// Drops this Record under `reason`, as
    /// [`crate::BeforeRecordCommitContext::drop_record`].
    #[must_use = "a drop is returned from the Hook: `return Err(ctx.drop_record(…))`"]
    pub fn drop_record(&self, reason: impl Into<String>) -> BoxError {
        self.inner.drop_record(reason)
    }

    /// Rejects this Record under `reason`, as
    /// [`crate::BeforeRecordCommitContext::reject`].
    #[must_use = "a reject is returned from the Hook: `return Err(ctx.reject(…))`"]
    pub fn reject(&self, reason: impl Into<String>) -> BoxError {
        self.inner.reject(reason)
    }
}
