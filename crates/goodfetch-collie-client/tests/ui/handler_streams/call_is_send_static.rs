// Every generated `<Kind>Call` is `Send + 'static` so a program can move it
// across tasks or threads (ADRs 0081 and 0104; issue 1354).
use goodfetch_collie_client::plugins::{
    BrowserCall, ChallengeCall, CodeCall, DecisionCall, ExtractCall, ModelCall, NotificationCall,
    ProxyCall, SearchCall, SecretCall,
};

fn assert_send_static<T: Send + 'static>() {}

fn main() {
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
