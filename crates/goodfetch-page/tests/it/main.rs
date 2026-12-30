//! goodfetch-page's integration tests: its pure functions through the
//! crate's public interface, in process, and the call sites of the page's
//! value and response observer through a Recording gate on an in-process
//! engine's pages (spec #578's Testing Decisions; ADR 0125), and on those
//! pages a locator action's wait for the navigation it starts and a `goto`
//! the page's own navigation interrupts (ADR 0085), the guard's
//! interception listener beside the page's own events (ADR 0019), and an
//! installed browser's document request, read from the version its
//! executable prints (issue 2532), the decodes of a call the Product
//! answers on a page it serves (issue 2617), the burst a Gesture's input
//! goes out in (issue 3259), and the tasks a recycled browser leaves
//! (issue 3264).

mod borrow;
mod browser_recycle;
mod cdp_session;
mod code_sources;
mod effect_window;
mod gesture_input;
mod gesture_navigation;
mod guard_isolation;
mod guard_listener;
mod handler_page;
mod hop_page_reuse;
mod human_pause;
mod input_no_target;
mod installed_browser;
mod lending;
mod listener_arming;
mod locator_fill;
mod locator_handlers;
mod locator_reads;
mod navigation_gate;
mod page_close;
mod page_events_lost;
mod page_navigation;
mod page_request;
mod page_reuse;
mod profile_directory;
mod proxy_challenge;
mod recovery_consent;
mod robots_txt;
mod root_events_lost;
mod run_only_imports;
mod saved_identities;
mod secrets_and_auth;
mod served_calls;
mod session_counts;
mod session_end;
mod table_grids_and_selectors;
mod turns;
mod url_pattern;
mod version_check;
mod wall_allowance;
