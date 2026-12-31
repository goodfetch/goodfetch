//! The major's Daemon as an Attached engine reaches it for the calls the
//! Daemon keeps, such as `schedule.*` (spec 589): the running Daemon, or
//! the pick this executable starts when none runs, as a relay reaches it
//! (ADR 0002).

use goodfetch_engine::DaemonReach;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::jsonrpc::ErrorObject;

use super::OwnedMachine;

/// What [`super::Machine`] holds, owned, for an engine that outlives `main`'s
/// borrows.
pub(in crate::executable) struct DaemonOfTheMajor {
    pub(in crate::executable) machine: OwnedMachine,
}

impl DaemonReach for DaemonOfTheMajor {
    fn running_or_started(&self) -> Result<(DaemonEndpoint, String), ErrorObject> {
        self.machine
            .as_machine()
            .reach_for_relay()
            .map(|(endpoint, token)| (endpoint, token.expose().to_owned()))
            .map_err(super::Failure::into_error)
    }
}
