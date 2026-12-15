//! The driver's per-destination limit, shared by the engine's Notification senders.

pub use goodfetch_engine::notification::rate_limit::{BURST, INTERVAL, RateLimit};

#[cfg(test)]
mod tests;
