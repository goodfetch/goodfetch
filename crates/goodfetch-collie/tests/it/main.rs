//! Collie's executable, driven as its Clients drive it (spec #213's Seam 1),
//! each test with its own Goodfetch home and a cleared environment, the
//! executable found through `CARGO_BIN_EXE_goodfetch-collie` (ADRs 0059, 0062
//! and 0094).
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]

/// Collie's executable, which every test drives.
const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The `hello` these tests say to a Daemon, or to an Attached engine's
/// private endpoint: the TypeScript SDK's, needing Collie, with `token`.
fn daemon_hello(token: &str) -> goodfetch_test_client::Hello {
    goodfetch_test_client::Hello::needing(goodfetch_protocol::catalog::Product::Collie)
        .surface(goodfetch_protocol::connection::Surface::SdkTypescript)
        .token(token)
}

/// A Client of the Daemon `found` names, past that `hello`.
fn daemon_client(
    found: &goodfetch_test_support::RuntimeFile,
) -> goodfetch_test_client::DaemonClient {
    goodfetch_test_client::DaemonClient::opened(&found.endpoint, &daemon_hello(&found.token))
}

mod accounts;
mod advisories;
mod ai_work;
mod attached;
mod audit;
#[cfg(unix)]
mod background_traffic;
mod block_classification;
#[cfg(unix)]
mod borrowed_browser;
mod browser;
mod browser_pool;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod browser_sandbox;
mod canaries;
mod certificate_exceptions;
mod certs;
#[cfg(target_os = "macos")]
mod checkpoint;
#[cfg(target_os = "linux")]
mod checkpoint_object_storage;
mod clean_up_rules;
mod client_conformance;
mod command_line;
mod commands;
mod config;
#[cfg(unix)]
mod cookies_and_storage;
mod daemon;
mod daemon_commands;
mod daemon_kills;
mod daemon_log;
mod daemon_run;
mod docs_samples;
mod doctor;
#[cfg(unix)]
mod domain_bounds_and_approvals;
mod domain_narrowing;
mod egress_relay;
mod endpoint;
mod engine_choice;
mod events;
mod exit_codes;
mod exposed_cdp_url;
mod extra_loopback;
mod extractor_suite;
#[cfg(target_os = "linux")]
mod governor;
mod group;
mod group_erasure;
mod group_limits;
mod help;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod hooks;
mod http_listener;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod huge_pages;
#[cfg(unix)]
mod human_input;
mod human_output;
#[cfg(unix)]
mod identified;
mod init;
mod install_docs;
#[cfg(unix)]
mod installed_browser_import;
mod invalid_calls;
mod journeys;
mod key_value_store;
#[cfg(unix)]
mod launch;
#[cfg(unix)]
mod launch_switches;
mod layout;
#[cfg(target_os = "linux")]
mod lazyfs;
#[cfg(unix)]
mod lending;
#[cfg(unix)]
mod live_view;
#[cfg(unix)]
mod live_view_grants;
#[cfg(unix)]
mod live_view_input;
mod locator;
mod log;
mod mcp;
mod mcp_matrix;
mod mcp_stdio;
mod navigation_egress;
mod needs_you;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod no_console;
mod no_telemetry;
mod notification_suite;
mod operations_guide;
mod ops;
mod other_product;
mod page;
#[cfg(unix)]
mod page_ends;
mod page_events;
mod parent_death;
mod plugin;
mod plugin_approval;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod plugin_extractor;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod plugin_host;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod plugin_kinds;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod plugin_shim;
mod plugin_test;
mod private_endpoint;
mod private_ranges;
#[cfg(unix)]
mod profile_and_imports;
mod protocol_counts;
mod proxy;
#[cfg(unix)]
mod proxy_limits;
mod recipe;
#[cfg(unix)]
mod recovery_ladder;
mod relay_fingerprint;
mod release_suite;
#[cfg(any(target_os = "macos", windows))]
mod renderer_sandbox;
mod request_kinds;
mod request_secrets;
mod run;
mod running_browser;
mod rust_client;
mod saved_identities;
mod schedules;
mod sdk;
mod sdk_handlers;
mod secret_suite;
mod secrets;
mod security_controls;
mod service_manager;
mod session_emulation;
mod session_permissions;
mod sessions;
mod settings_flags;
mod setup;
#[cfg(unix)]
mod shedding;
mod signing_key;
mod site_preferences;
mod skill_examples;
mod skill_install;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod source_build;
mod stealth_methods;
#[cfg(target_os = "linux")]
mod storage;
#[cfg(target_os = "linux")]
mod threads;
mod tls;
#[cfg(unix)]
mod turns;
mod upgrade_files;
mod upstream;
mod usage;
mod views;
#[cfg(target_os = "linux")]
mod virtual_display;
mod websocket;
mod writer_lock;
