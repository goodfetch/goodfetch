//! Compile-fail & compile-pass checks for Rust SDK handler streams (ADRs 0081
//! and 0104; issue 1354): every generated `<Kind>Call` is `Send + 'static` and
//! an `EventStream<Call>` is not `Clone`.

use goodfetch_collie_client::plugins::{
    BrowserCall, ChallengeCall, CodeCall, DecisionCall, ExtractCall, ModelCall, NotificationCall,
    ProxyCall, SearchCall, SecretCall,
};

fn assert_send_static<T: Send + 'static>() {}

#[test]
fn handler_calls_are_send_static() {
    assert_send_static::<BrowserCall>();
    assert_send_static::<ChallengeCall>();
    assert_send_static::<CodeCall>();
    assert_send_static::<DecisionCall>();
    assert_send_static::<ExtractCall>();
    assert_send_static::<ModelCall>();
    assert_send_static::<NotificationCall>();
    assert_send_static::<ProxyCall>();
    assert_send_static::<SearchCall>();
    assert_send_static::<SecretCall>();
}

#[test]
fn handler_calls_are_send_static_and_streams_are_not_clone() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/handler_streams/stream_not_clone.rs");
}
