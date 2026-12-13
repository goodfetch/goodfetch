//! Bounded `PAYMENT-SIGNATURE` header and JSON decoder (ADRs 0045 and 0067).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    goodfetch_x402_wire::fuzz_payment_signature(data);
});
