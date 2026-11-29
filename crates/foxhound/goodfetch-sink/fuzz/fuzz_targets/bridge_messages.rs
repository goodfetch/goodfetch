#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    goodfetch_sink::fuzz_bridge_messages(data);
});
