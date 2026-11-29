// An `EventStream` of SDK handler calls has one reader and is not `Clone`
// (ADRs 0081 and 0104; issue 1354).
use goodfetch_collie_client::EventStream;
use goodfetch_collie_client::plugins::{ExtractCall, ProxyCall};

fn require_clone<T: Clone>() {}

fn main() {
    require_clone::<EventStream<ExtractCall>>();
    require_clone::<EventStream<ProxyCall>>();
}
