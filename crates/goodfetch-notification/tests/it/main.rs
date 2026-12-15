//! `goodfetch-notification`'s channels against local receivers: an
//! `httpmock` server, or a socket that never answers, so each test binds
//! sockets and sits here rather than among the unit tests (TESTING.md,
//! Dependencies in tests).

mod chat;
mod email;
mod email_api;
mod sns;
mod subscriptions;
mod webhook;
