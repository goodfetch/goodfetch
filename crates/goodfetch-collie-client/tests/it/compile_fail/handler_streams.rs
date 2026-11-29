//! Compile-fail & compile-pass checks for Rust SDK handler streams (ADRs 0081
//! and 0104; issue 1354): every generated `<Kind>Call` is `Send + 'static` and
//! an `EventStream<Call>` is not `Clone`.

#[test]
fn handler_calls_are_send_static_and_streams_are_not_clone() {
    let cases = trybuild::TestCases::new();
    cases.pass("tests/ui/handler_streams/call_is_send_static.rs");
    cases.compile_fail("tests/ui/handler_streams/stream_not_clone.rs");
}
