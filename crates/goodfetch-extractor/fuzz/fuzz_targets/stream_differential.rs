//! Differential fuzz target for the streaming HTML pass against the parsed
//! DOM tree across arbitrary byte splits and adversarial HTML5 (ADR 0067;
//! ADR 0138; spec #4191).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    goodfetch_extractor::fuzz_stream_differential(data);
});
