//! `goodfetch-collie-client` through its public interface, against a
//! Collie engine with only the engine's own operations (ADR 0062): over
//! area 3's in-memory network, and over a Unix socket the test listens on.
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]

#[cfg(unix)]
mod attached;
mod browser_setup;
mod call_cancelled;
mod caller_secret_resolution;
mod calls_in_flight;
mod cancellation;
mod cdp_url_errors;
mod closing;
mod compile_fail;
mod complete_error_details;
mod connection;
mod cookies_and_storage;
#[cfg(unix)]
mod daemon;
mod daemon_group;
mod effects;
mod ending_a_run;
mod errors_and_outcomes;
mod events;
mod file_saving;
mod frame_logs;
mod handler_requests;
mod handlerless_starts;
mod human_pause;
mod identities;
mod limits;
mod logging;
mod navigations;
mod partial_results;
mod plugin_handler_streams;
mod points_in_time;
mod product_and_provisioning;
mod proxy_and_credentials;
mod reconnect;
mod response_recordings;
mod results;
mod run_view_and_copies;
mod scripted_daemon;
mod sdk_handlers_conformance;
mod session_events;
mod sessions;
mod settings;
mod start;
mod start_options;
mod unknown_values;
mod web_socket;
