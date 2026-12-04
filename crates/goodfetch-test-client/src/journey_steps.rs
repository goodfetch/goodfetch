//! Shared Journey step runners used by both Collie and Foxhound CLI Journey
//! integration suites (ADRs 0062, 0063 and 0094; #4234).

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_test_support::{DaemonEndpoint, TestEnv};

use crate::{DaemonClient, Hello, HomeLayout};

pub mod j009;
pub mod j015;
pub mod j027;
pub mod j029;
pub mod j051;
pub mod j075;
pub mod j167;

/// Loopback on port 0 so the Daemon binds a free port of its own.
pub(super) const ANY_PORT: &str = "127.0.0.1:0";

/// Connects a `DaemonClient` to a foreground Daemon using its persistent token.
#[expect(
    clippy::disallowed_methods,
    reason = "foreground Daemon tests read the persistent token file written to the test home"
)]
pub(super) fn opened(env: &TestEnv, endpoint: &DaemonEndpoint) -> DaemonClient {
    let token = std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::Token))
        .expect("foreground Daemon wrote its persistent token");
    let hello = Hello::needing(Product::Collie)
        .surface(Surface::SdkTypescript)
        .token(&token);
    DaemonClient::opened(endpoint, &hello)
}
