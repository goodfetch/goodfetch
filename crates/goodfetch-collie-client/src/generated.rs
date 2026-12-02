//! The handles a program holds of Collie's values, which `xtask codegen`
//! writes from the catalog (ADR 0099): one form per declared kind, never
//! edited by hand. The crate re-exports them at its root; their blocking
//! twins, which it writes beside them, are [`crate::blocking`]'s, and the
//! marker types their `events` read events by are [`crate::events`].

pub mod events;
pub(crate) mod handles;
pub mod plugins;

impl handles::Page {
    /// Wraps a [`goodfetch_protocol::page::PageResponse`] belonging to this
    /// page as a [`crate::Response`] whose body is read through this page's
    /// host (ADR 0110).
    #[doc(hidden)]
    #[must_use]
    pub fn response_of(&self, response: goodfetch_protocol::page::PageResponse) -> crate::Response {
        crate::Response::new(self.host.clone(), response)
    }
}
