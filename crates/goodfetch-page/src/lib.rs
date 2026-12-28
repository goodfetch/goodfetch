//! Collie's pages, Sessions and the browsers behind them (spec #577): the
//! CDP module, whose driver drives Chromium-family browsers over their
//! debugging pipe through the CDP client, the Session-level driver every browser behind a
//! Session shares (ADR 0129), and the page API's operation handlers, which
//! the composition value [`contribution`] hands to the engine (ADR 0087),
//! and the pure functions both Products' code calls: the engine's one URL
//! matcher ([`url_pattern`]), robots.txt's group selection
//! ([`robots_txt`]) and the resolver of a page's main-content step
//! ([`extractor`]), and the interfaces Foxhound fills on the pages it
//! hands to handlers ([`page_value`]), and the seam its Product's Block
//! classification fills ([`blocks`]), and the Run trace's Provenance log
//! ([`provenance`]), which Foxhound's fetch tiers also write. Its own crate so that Foxhound's crates fill its
//! interfaces without reaching its internals (STYLE.md, reason 2); it never
//! names a Foxhound type.

mod access_mode;
mod approvals;
pub mod aria_snapshot;
#[doc(hidden)]
pub mod bench_api;
mod block_detection;
pub mod blocks;
mod browser_fetch;
mod browser_host;
mod browser_run;
mod cdp;
mod challenge_ladder;
mod clean_up_versions;
mod code_sources;
mod consent;
mod consent_walls;
mod convert;
mod dialogs;
pub mod document_request;
mod egress_relay;
mod emulation;
mod errors;
pub mod extractor;
pub mod fields;
mod fingerprint_method;
mod gesture_order;
mod guard;
mod hiding;
mod human_input;
mod identity_binding;
mod init_scripts;
mod input;
mod interception;
pub mod kept_tree;
mod lending;
#[cfg(test)]
mod live_run;
pub mod locator;
pub mod navigation_provenance;
pub mod noindex;
mod page_children;
mod page_events;
mod page_functions;
mod page_navigation;
mod page_owner;
mod page_reads;
pub mod page_value;
mod page_worlds;
mod pages;
mod paused_body;
mod placeholders;
mod pool;
mod profile_directory;
mod proxy;
mod proxy_provider;
mod proxy_status;
mod recovery;
pub mod robots_txt;
mod saved_identity;
mod sessions;
mod state_import;
mod sync;
mod trace;
pub mod turns;
mod uploads;
mod version_check;
mod wall_state;
mod walls;

pub use access_mode::{SigningPlan, run_signing_plan_for_sources};
pub use browser_run::BrowserRun;
pub use cdp::launch::{CdpEndpoint, Launcher};
pub use clean_up_versions::manifest_file;
pub use convert::map_convert_error;
pub use fingerprint_method::{WPT_IDENTITY_SEED, WptLaunchArgs, wpt_launch_args};
pub use goodfetch_engine::url_pattern;
pub use human_input::{BOGAZICI_NAME, CURSORY_NAME, bogazici_pin, cursory_pin};
pub use pages::{browser_host_contribution, contribution, contribution_with};
pub use placeholders::HeaderPlaceholders;
/// The proxy-or-site rule (spec #577): who answered a request sent through
/// a proxy, which Foxhound's fetch tiers apply to their own answers too
/// (spec #579).
pub use proxy::{Answer as ProxyAnswer, Party, party};
/// A Session's proxy as a fetch tier's own HTTP transport sends through
/// it (#1640), opened from the same settings and Proxy-provider driver as
/// a browser Session's.
pub use proxy::{
    OfferedProxyKind, ProxyRoute, TransportPermit, TransportProxy, offered_proxy_kinds,
};
pub use recovery::{is_login_path, is_login_redirect};
pub use sessions::open_signing_plan;
pub use trace::{provenance, provenance_with};

/// What every relay of a browser's connections holds to, which Foxhound's
/// light-browser bridge is one of: its deadlines and its accept loop.
pub use egress_relay::deadlines as relay_deadlines;
pub use proxy::accepting as relay_accepting;

/// Captures a browser build's ALPS payload when the build is pinned
/// (ADR 0042), for `pin-chrome-for-testing alps`.
pub use egress_relay::capture::capture_application_settings;

/// The egress relay's, state-file parsers', and human-input trajectory
/// parser's fuzz targets (ADR 0067), whose seeds and past crashers
/// `fuzz_replay!` replays on every OS.
pub use egress_relay::{
    fuzz_client_hello as fuzz_relay_client_hello, fuzz_request_head as fuzz_relay_request_head,
};
pub use human_input::fuzz_bogazici_csv;
pub use lending::fuzz_lent_cdp_frame;
pub use state_import::{fuzz_cookies_txt, fuzz_storage_state};
