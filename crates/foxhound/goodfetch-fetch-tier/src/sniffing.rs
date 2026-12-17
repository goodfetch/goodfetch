//! Re-exports Chromium's bounded MIME sniffer (`MAX_BYTES_TO_SNIFF = 1,024`)
//! from `goodfetch_encoding` so crawl admission and offline conversion share
//! one canonical implementation (ADR 0119).

pub(crate) use goodfetch_encoding::MAX_BYTES_TO_SNIFF;
pub use goodfetch_encoding::sniff;

#[cfg(test)]
mod tests;
