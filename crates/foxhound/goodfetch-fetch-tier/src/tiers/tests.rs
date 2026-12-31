//! Unit and in-memory integration tests for [`super::FetchTiers`],
//! organized by domain with shared fixtures in [`fixtures`].
//!
//! Covers: `story:4-108`

mod attempt_lifecycle;
mod backend_and_warc;
mod body_encoding;
mod fixtures;
mod light_browser;
mod replayed_tests;
mod serve_and_cookies;
mod sessions_and_chain;
mod strict_http_and_docs;

pub(in crate::tiers) use fixtures::LiveRun;
