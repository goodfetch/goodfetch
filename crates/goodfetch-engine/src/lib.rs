//! The engine both Products' executables run (ADR 0087): a library each
//! executable crate composes, at start, from the contributions of the
//! domain crates it links, and runs as an Attached engine over stdio, and
//! later as a Daemon. It is its own crate because both Products'
//! executables and their published SDK crates link it, and V8 must stay out
//! of a crate built without the `executable` feature (STYLE.md, reason 2).
//! It never names a Foxhound type: where Foxhound adds behaviour, it fills
//! an interface defined here, such as a Run's driver and the tables it keeps
//! in run state.

pub mod accounts;
mod active_effects;
pub mod admission;
pub mod age_notice;
mod attached;
pub mod audit;
mod audit_operations;
pub mod aws_signing;
pub mod blocking_off;
mod body;
pub mod browser_cache;
mod cache_operations;
pub mod call_error;
mod certs_operations;
pub mod checkpoint;
pub mod checkpoint_storage;
pub mod children;
pub mod client;
pub mod clock;
pub mod code_source_endpoint;
mod composition;
mod config;
pub mod control_state;
pub mod controls;
pub mod crash_report;
pub mod daemon;
pub mod deadline;
pub mod dns;
pub mod durable;
pub mod effect;
pub mod egress;
pub mod endpoint;
mod engine;
mod engine_context;
pub mod entropy;
pub mod events;
pub mod executables;
mod forward;
pub mod framing;
pub mod governor;
pub mod group;
pub mod happy_eyeballs;
pub mod heap;
pub mod home;
pub mod host_name;
pub mod hostile_input;
pub mod http_client;
pub mod http_listener;
mod info;
pub mod installed;
mod kept_by_the_daemon;
pub mod key_value_store;
pub mod known_certificates;
pub mod lease;
pub mod ledger;
pub mod live_view;
pub mod local_addresses;
pub mod log;
pub mod lowest_minor;
pub mod mask;
pub mod metrics;
pub mod needs_you;
mod needs_you_operations;
pub mod net_error;
pub mod notification;
pub mod notification_endpoint;
pub mod object_storage;
pub mod ops;
pub mod otlp;
pub mod parsed_url;
pub mod pinned_download;
pub mod plugin_add;
pub mod plugin_bundle;
pub mod plugin_convert;
pub mod plugin_gate;
pub mod plugin_host;
pub mod plugin_index;
pub mod plugin_index_operations;
pub mod plugin_install;
pub mod plugin_kinds;
pub mod plugin_lockfile;
pub mod plugin_manage;
pub mod plugin_oci;
pub mod plugin_provenance;
pub mod plugin_runtime;
pub mod plugin_setup;
pub mod plugin_shim;
pub mod plugin_store;
pub mod plugin_update;
pub mod politeness;
mod product;
pub mod proxy_party;
pub mod recipe;
pub mod request_signing;
pub mod response_cache;
pub mod response_limits;
pub mod response_recording;
pub mod retry_after;
pub mod robots_txt;
pub mod rpc;
pub mod rule_sources;
pub mod run;
pub mod run_files;
pub mod run_files_operations;
pub mod run_identity;
mod run_index;
pub use run_index::CONSENT_WALL_NOTIFICATION;
pub mod run_key;
pub mod run_state;
pub mod run_trace;
pub mod run_warnings;
pub mod runs;
pub mod sandbox_probe;
pub mod saved_identities;
mod sdk_handlers;
pub mod secret_endpoint;
pub mod secrets;
pub mod session_bundle;
pub mod session_transfer;
pub mod settings;
mod settings_editor;
pub mod settings_error;
pub mod signed_set;
mod signing_key_operations;
pub mod site_preferences;
pub mod sqlite_store;
pub mod sqlite_wal;
pub mod staging;
mod stored_time;
pub mod sync;
pub mod tasks;
pub mod tls;
pub mod tls_provider;
pub mod trace;
pub mod transition;
pub mod transport;
pub mod upgrade;
pub mod url_pattern;
mod usage;
pub mod user_store;
pub mod waits;
pub mod warc;
pub mod webhook_signing;
pub mod websub;
pub mod wire;

pub use call_error::{CallError, named};
pub use composition::{
    AdoptHookOutcome, AdoptPeerClient, Answered, CallContext, CallInput, CallStream, Composition,
    CompositionError, Contribution, Driver, Enclose, GroupHostHandles, GroupMembershipContext,
    GroupMembershipHook, Guard, GuardAnswer, Handler, LimitScopeReader, LocalRunCoordinator,
    Params, PeerExtensionAnswer, PeerExtensionContext, PeerExtensionHandler, ReadParams,
    RunAdoptHook, RunOfCall, SampledFolderResolver, SessionSettingsAnswer, SessionSettingsInfo,
    StorageHolds,
};
pub use engine::{AttachedFailure, Dependencies, Engine};
pub use engine_context::{
    BrowserRoots, CALLER, CapturedTracePage, CodeSourceWebhookHandler, EngineContext, GroupPeer,
    ResumePurpose, TracePageCapturer,
};
pub use forward::DaemonReach;
pub use info::{browser_host_contribution, contribution};
pub use kept_by_the_daemon::kept_by_the_daemon;
pub use needs_you_operations::allow_consent_domain_for_context;
pub use parsed_url::ParsedUrl;
pub use product::{Channel, Identity, Requested};
pub use run_index::{RefetchStopped, RunIndex};
pub use stored_time::StoredTime;
pub use usage::give_scoped_limits;
