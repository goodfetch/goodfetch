//! Boğaziçi mouse trajectory CSV parser fuzz target (ADR 0067; #5008).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    goodfetch_page::fuzz_bogazici_csv(data);
});
