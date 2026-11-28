//! Lent page CDP JSON-RPC framing fuzz target (ADR 0067, ADR 0089; ticket #750).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    goodfetch_page::fuzz_lent_cdp_frame(data);
});
