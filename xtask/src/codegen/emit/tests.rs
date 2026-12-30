use rstest::rstest;
use serde_json::json;

use goodfetch_protocol::catalog::Product;

use super::emit;
use crate::codegen::projection::project;

#[test]
fn the_bundle_holds_the_schema_of_the_releases_file() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["files"]["compat/releases.toml"],
        json!({ "$ref": "#/$defs/ReleasesFile" })
    );
    assert_eq!(
        emitted.bundle["$defs"]["ReleasesFile"]["properties"]["release"]["items"],
        json!({ "$ref": "#/$defs/Release" })
    );
}

/// A format of the registry at version 0.1 that no hello names, as the
/// bundle writes it: `name`, its `storage`, its `rule` and the schema of
/// its `definition` in the bundle's `$defs`.
fn stored_format(name: &str, storage: &str, rule: &str, definition: &str) -> serde_json::Value {
    json!({
        "name": name,
        "version": "0.1",
        "storage": storage,
        "rule": rule,
        "hello_from": [],
        "schema": { "$ref": format!("#/$defs/{definition}") },
    })
}

/// The formats of the registry that are no settings file, as the bundle
/// writes them.
fn file_formats() -> serde_json::Value {
    json!([
        {
            "name": "protocol",
            "version": "0.1",
            "storage": "transcript",
            "rule": "default",
            "hello_from": ["client", "browser_host"],
            "schema": { "$ref": "#/$defs/Message" },
        },
        stored_format("browser-cache", "json", "default", "BrowserCacheEntry"),
        stored_format("clean-up-rules", "json", "newest_readable", "CleanUpRulesManifest"),
        stored_format("run-index", "sqlite", "shared_store", "RunIndexRow"),
        stored_format("accounts-store", "sqlite", "default", "StoredAccounts"),
        stored_format("run-state", "sqlite", "default", "RunStateRow"),
        stored_format("installed-executables", "json", "frozen_major", "InstalledExecutables"),
        stored_format("usage-ledger", "sqlite", "frozen_major", "Limit"),
        stored_format("politeness-file", "sqlite", "frozen_major", "PermitRow"),
        stored_format("politeness-store", "json", "frozen_major", "PolitenessStoreLayout"),
        stored_format("audit-log", "sqlite", "frozen_major", "AuditEntry"),
        stored_format("known-certificates", "sqlite", "frozen_major", "CertificatePin"),
        stored_format("response-cache", "sqlite", "run_without", "ResponseCacheEntry"),
        {
            "name": "export",
            "version": "0.1",
            "storage": "json",
            "rule": "default",
            "hello_from": [],
            "schema": { "type": "array", "items": true },
        },
        stored_format("session-export", "json", "default", "SessionExport"),
        stored_format("recipe-manifest", "toml", "default", "RecipeManifest"),
        stored_format("plugin-protocol", "transcript", "lower_minor", "Message"),
        stored_format("plugin-manifest", "json", "default", "PluginManifest"),
        {
            "name": "peer-protocol",
            "version": "0.1",
            "storage": "transcript",
            "rule": "lower_minor",
            "hello_from": ["group_member"],
            "schema": { "$ref": "#/$defs/Message" },
        },
        stored_format("plugin-lockfile", "toml", "default", "PluginLockfile"),
        stored_format("notification-payload", "json", "frozen_major", "NotificationPayload"),
        {
            "name": "warc",
            "version": "0.1",
            "storage": "warc",
            "rule": "default",
            "hello_from": [],
            "schema": true,
        },
        stored_format("published-catalog", "json", "default", "PublishedCatalog"),
        stored_format("group-backup", "json", "default", "GroupBackupDocument"),
    ])
}

/// The formats of the registry that are settings files, by name.
const SETTINGS_FILES: [&str; 2] = ["operator-policy", "user-configuration"];

#[test]
fn the_bundle_registers_each_format_with_its_rule_and_schema() {
    let emitted = emit();
    let (settings_files, formats): (Vec<serde_json::Value>, Vec<serde_json::Value>) = emitted
        .bundle["formats"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .partition(|format| SETTINGS_FILES.contains(&format["name"].as_str().unwrap()));
    let settings_files: Vec<serde_json::Value> = settings_files
        .into_iter()
        .map(|format| {
            json!({
                "name": format["name"],
                "version": format["version"],
                "storage": format["storage"],
                "rule": format["rule"],
                "hello_from": format["hello_from"],
                "tables": format["schema"]["properties"].as_object().unwrap().keys().collect::<Vec<_>>(),
            })
        })
        .collect();

    assert_eq!(
        settings_files,
        [
            json!({
                "name": "operator-policy",
                "version": "0.1",
                "storage": "toml",
                "rule": "shared_store",
                "hello_from": [],
                "tables": ["cap", "clear", "group_member", "lock", "lowest_minor", "managed", "settings", "version"],
            }),
            json!({
                "name": "user-configuration",
                "version": "0.1",
                "storage": "toml",
                "rule": "shared_store",
                "hello_from": [],
                "tables": ["clear", "group_member", "lowest_minor", "settings", "version"],
            }),
        ]
    );
    assert_eq!(serde_json::Value::Array(formats), file_formats());
}

#[test]
fn every_event_an_operation_names_is_in_the_catalog() {
    let catalog = emit().catalog;

    let listed: Vec<&str> = catalog["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    let unlisted: Vec<&str> = catalog["operations"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|operation| operation["events"].as_array().unwrap())
        .map(|event| event.as_str().unwrap())
        .filter(|event| !listed.contains(event))
        .collect();
    assert_eq!(unlisted, Vec::<&str>::new());
}

#[test]
fn the_bundle_holds_the_schemas_of_the_result_document_and_the_case_log_entry() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["documents"],
        json!({
            "result_document": { "$ref": "#/$defs/ResultDocument" },
            "case_log_entry": { "$ref": "#/$defs/CaseLogEntry" },
        })
    );
}

#[test]
fn the_bundle_holds_the_schemas_of_a_model_call() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["model_provider"],
        json!({
            "request": { "$ref": "#/$defs/ModelRequest" },
            "response_part": { "$ref": "#/$defs/ModelResponsePart" },
        })
    );
}

#[test]
fn the_bundle_holds_the_live_view_channels_messages() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["live_view"],
        json!({
            "path": "/live-view",
            "viewer": { "$ref": "#/$defs/LiveViewViewerMessage" },
            "engine": { "$ref": "#/$defs/LiveViewEngineMessage" },
        })
    );
}

/// A Run's model Usage is one object on the wire, its counts beside
/// `by_model`, as ADR 0101 names them, so every SDK reads `usage.calls`.
#[test]
fn a_model_usages_counts_are_its_own_properties() {
    let emitted = emit();

    let mut properties: Vec<&String> = emitted.bundle["$defs"]["ModelUsage"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    properties.sort_unstable();

    assert_eq!(
        properties,
        [
            "by_model",
            "cache_read_tokens",
            "cache_write_tokens",
            "calls",
            "input_tokens",
            "output_tokens",
            "price",
            "reasoning_tokens",
            "tokens",
        ]
    );
}

/// Covers: `story:3-86`, `story:3-142`, `setting:network.resolve`
#[rstest]
#[case::a_key_collie_carries("network.resolve", json!(["collie", "foxhound"]), "every")]
#[case::a_key_only_foxhound_carries("crawl.retry.max", json!(["foxhound"]), "every")]
#[case::a_key_only_the_machine_sets(
    "browser_cache.max_unused_age",
    json!(["collie", "foxhound"]),
    "machine"
)]
fn the_catalog_records_each_settings_products_from_its_mark_and_its_authority(
    #[case] key: &str,
    #[case] products: serde_json::Value,
    #[case] authority: &str,
) {
    let catalog = emit().catalog;

    let entry = catalog["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|setting| setting["name"] == key)
        .unwrap();

    assert_eq!(
        (&entry["products"], entry["authority"].as_str()),
        (&products, Some(authority))
    );
}

/// The weakening direction the API breakage check reads (issue 148).
#[rstest]
#[case::a_choice("consent.handling", json!({ "values": ["off"] }))]
#[case::a_count_off_at_zero("storage.low_free", json!({ "toward": "lower" }))]
#[case::a_map_with_no_order("tls.accept_invalid_certs", serde_json::Value::Null)]
#[case::a_setting_that_never_weakens("timeout.navigation", serde_json::Value::Null)]
fn a_settings_entry_says_which_way_its_values_weaken(
    #[case] key: &str,
    #[case] weakening: serde_json::Value,
) {
    let catalog = emit().catalog;

    let entry = catalog["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|setting| setting["name"] == key)
        .unwrap();

    assert_eq!(entry["weakening"], weakening);
}

#[test]
fn a_settings_entry_carries_its_values_schema_and_default() {
    let catalog = emit().catalog;

    let entry = catalog["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|setting| setting["name"] == "timeout.navigation")
        .unwrap();

    assert_eq!(
        (
            &entry["value"],
            &entry["default"],
            &entry["clearable"],
            &entry["weakens"]
        ),
        (
            &json!({ "type": "integer", "minimum": 0, "description": "A duration in milliseconds." }),
            &json!(30_000),
            &json!(false),
            &json!(false),
        )
    );
}

#[test]
fn a_settings_files_schema_nests_each_key_by_its_segments() {
    let emitted = emit();
    let policy = emitted.bundle["formats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|format| format["name"] == "operator-policy")
        .unwrap();

    let resolve =
        &policy["schema"]["properties"]["lock"]["properties"]["network"]["properties"]["resolve"];

    assert_eq!(
        (&resolve["type"], &resolve["additionalProperties"]["items"]),
        (
            &json!("object"),
            &json!({ "type": "string", "format": "ip" })
        )
    );
}

/// Each command's `--json` output is a type of the bundle (ADR 0069),
/// under the command's path.
#[test]
fn the_bundle_holds_each_commands_json_output() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["outputs"],
        json!({
            "browser.clean": { "$ref": "#/$defs/BrowserCleaned" },
            "browser.install": { "$ref": "#/$defs/BrowserInstalled" },
            "config.explain": { "$ref": "#/$defs/SettingsExplanation" },
            "daemon.health": { "$ref": "#/$defs/DaemonHealthOutput" },
            "daemon.http-listener-token": { "$ref": "#/$defs/HttpListenerToken" },
            "daemon.install": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.restart": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.rotate-token": { "$ref": "#/$defs/TokenRotated" },
            "daemon.run": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.start": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.status": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.stop": { "$ref": "#/$defs/DaemonStatus" },
            "daemon.uninstall": { "$ref": "#/$defs/DaemonUninstallOutput" },
            "doctor": { "$ref": "#/$defs/DoctorReport" },
            "init": { "$ref": "#/$defs/InitResult" },
            "init.deploy": { "$ref": "#/$defs/InitDeployResult" },
            "plugin.test": { "$ref": "#/$defs/ResultDocument" },
            "recipe.digest": { "$ref": "#/$defs/RecipeDigestOutput" },
            "runs.adopt": { "$ref": "#/$defs/RunsAdoptOutput" },
            "runs.reindex": { "$ref": "#/$defs/RunsReindexOutput" },
            "skill.install": { "$ref": "#/$defs/SkillsInstalled" },
            "upgrade-files": { "$ref": "#/$defs/FilesUpgraded" },
        })
    );
}

#[rstest]
#[case::round_trip("sample.echo", "round_trip")]
#[case::opener("run.start", "opener")]
#[case::sequence("events.subscribe", "sequence")]
fn the_catalog_declares_each_operations_kind(#[case] operation: &str, #[case] kind: &str) {
    let catalog = emit().catalog;

    let entry = catalog["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == operation)
        .unwrap();
    assert_eq!(entry["kind"], json!(kind));
}

#[rstest]
#[case::engine_info("engine.info")]
#[case::page_body("page.body")]
fn the_catalog_declares_each_operations_reach(#[case] operation: &str) {
    let catalog = emit().catalog;

    let entry = catalog["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == operation)
        .unwrap();
    assert_eq!(entry["reach"], json!("all_surfaces"));
}

#[test]
fn the_bundle_holds_the_type_a_failed_command_prints_under_json() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["command_failed"],
        json!({ "$ref": "#/$defs/CommandFailed" })
    );
    assert_eq!(
        emitted.bundle["$defs"]["CommandError"]["required"],
        json!(["code", "group", "retryable", "message"])
    );
}

/// An Error code whose details the SDKs read typed names its details type
/// (ADR 0079), a group-named one too; a code without details names none.
#[rstest]
#[case::typed("call_cancelled", Some(json!({ "$ref": "#/$defs/CallCancelledDetails" })))]
#[case::typed_through_the_wire_table(
    "not_verified",
    Some(json!({ "$ref": "#/$defs/NotVerifiedDetails" }))
)]
#[case::group_named(
    "deadline_exceeded",
    Some(json!({ "$ref": "#/$defs/DeadlineExceededDetails" }))
)]
#[case::without_details("client_gone", None)]
fn an_error_code_names_the_details_type_the_sdks_read_typed(
    #[case] code: &str,
    #[case] details: Option<serde_json::Value>,
) {
    let emitted = emit();

    let entry = emitted.catalog["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == code)
        .unwrap();

    assert_eq!(entry.get("details").cloned(), details);
}

#[rstest]
#[case::success("success", 0)]
#[case::a_groups_row("refused", 4)]
#[case::an_error_codes_own_row("limit_reached", 16)]
#[case::a_stopped_run("run_stopped", 20)]
#[case::sigterm("terminated", 143)]
fn the_catalog_lists_the_exit_code_tables_rows(#[case] name: &str, #[case] code: u64) {
    let emitted = emit();

    let row = emitted.catalog["exit_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .map(|row| (row["code"].clone(), row["product"].clone()));

    assert_eq!(row, Some((json!(code), json!("collie"))));
}

/// The name of each type the params of a request take: every operation's,
/// handler request's and Plugin method's, and `hello`'s.
fn request_params(emitted: &super::Emitted) -> Vec<String> {
    let name = |params: &serde_json::Value| {
        params["$ref"]
            .as_str()
            .and_then(|reference| reference.strip_prefix("#/$defs/"))
            .unwrap()
            .to_owned()
    };
    let catalog = &emitted.catalog;
    let entries = ["operations", "handler_requests"]
        .into_iter()
        .flat_map(|section| catalog[section].as_array().unwrap())
        .map(|entry| name(&entry["params"]));
    let methods = catalog["plugin_kinds"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|kind| kind["methods"].as_array().unwrap())
        .map(|method| name(&method["params"]));
    let plugin = &emitted.bundle["plugin"];
    let hellos = [
        name(&emitted.bundle["connection"]["hello"]["params"]),
        name(&plugin["hello"]["params"]),
        name(&plugin["ping"]["params"]),
    ];
    entries.chain(methods).chain(hellos).collect()
}

/// The plugin protocol's own types, outside the catalog, and the manifest a
/// Plugin ships, each refer to its type in the bundle.
///
/// Covers: `story:7-77`, `story:7-100`
#[test]
fn the_bundle_holds_the_plugin_protocols_types_and_the_plugin_manifest() {
    let emitted = emit();
    let plugin = &emitted.bundle["plugin"];
    let reference = |name: &str| json!({ "$ref": format!("#/$defs/{name}") });

    assert_eq!(
        plugin,
        &json!({
            "hello": {
                "params": reference("PluginHelloParams"),
                "result": reference("PluginHelloResult"),
            },
            "cancel": { "params": reference("PluginCancelParams") },
            "ping": {
                "params": reference("PluginPingParams"),
                "result": reference("PluginPingResult"),
            },
            "net_fetch": {
                "params": reference("NetFetchParams"),
                "result": reference("NetFetchResult"),
            },
            "usage_report": {
                "params": reference("UsageReportParams"),
                "result": reference("UsageReportResult"),
            },
            "manifest": reference("PluginManifest"),
        })
    );
    assert_eq!(
        emitted.bundle["$defs"]["PluginCancelParams"]["properties"].get("_meta"),
        None
    );
}

/// Covers: `story:3-146`
#[test]
fn every_requests_params_may_hold_its_trace_context_and_raw_mark_in_meta() {
    let emitted = emit();
    let definitions = &emitted.bundle["$defs"];

    for params in request_params(&emitted) {
        assert_eq!(
            definitions[&params]["properties"]["_meta"],
            json!({ "$ref": "#/$defs/RequestMeta", "arrived_in": "0.1" }),
            "{params}"
        );
    }
    assert_eq!(
        emitted.bundle["connection"]["meta"],
        json!({ "$ref": "#/$defs/RequestMeta" })
    );
    let request_meta = &definitions["RequestMeta"];
    assert_eq!(request_meta["additionalProperties"], json!(false));
    let mut keys: Vec<&String> = request_meta["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "acting_for_model",
            "form",
            "raw",
            "traceparent",
            "tracestate"
        ]
    );
    assert_eq!(request_meta.get("required"), None);
}

/// `_meta` joins a request's params type in place, so no params type may
/// be another type's member, where it would take `_meta` too.
#[test]
fn no_requests_params_type_is_a_member_of_another_type() {
    let emitted = emit();
    let params = request_params(&emitted);
    let definitions = serde_json::to_string(&emitted.bundle["$defs"]).unwrap();
    let outputs = serde_json::to_string(&json!([
        emitted.bundle["outputs"],
        emitted.bundle["documents"],
        emitted.bundle["files"],
        emitted.bundle["formats"],
    ]))
    .unwrap();

    for name in params {
        let reference = format!("\"#/$defs/{name}\"");
        assert!(
            !definitions.contains(&reference) && !outputs.contains(&reference),
            "{name} is a member of another type"
        );
    }
}

#[test]
fn the_bundle_holds_the_block_cause_type_with_every_cause() {
    let emitted = emit();

    assert_eq!(
        emitted.bundle["shared_types"]["block_cause"],
        json!({ "$ref": "#/$defs/BlockCause" })
    );
    let mut values: Vec<&str> = emitted.bundle["$defs"]["BlockCause"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value["const"].as_str().unwrap())
        .collect();
    values.sort_unstable();
    assert_eq!(
        values,
        [
            "captcha",
            "challenge",
            "consent_required",
            "decoy",
            "ip_block",
            "payment_required",
            "rate_limit"
        ]
    );
}

#[test]
fn the_bundle_holds_every_products_notification_events() {
    let emitted = emit();

    let values: Vec<&str> = emitted.bundle["$defs"]["NotificationEvent"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value["const"].as_str().unwrap())
        .collect();
    assert!(values.contains(&"run_failed"), "Collie event missing");
    assert!(values.contains(&"sink_failed"), "Foxhound event missing");
    assert!(
        values.contains(&"records_changed"),
        "Foxhound event missing"
    );
    assert_eq!(values.len(), 25);
}

/// The types a crawl's `run.progress` value holds, which only Foxhound's
/// SDKs type (ADR 0102).
const CRAWL_PROGRESS_TYPES: [&str; 5] = [
    "CrawlRunProgress",
    "RequestProgress",
    "WaitGroup",
    "InFlightRequest",
    "CrawlConcurrency",
];

#[test]
fn the_catalog_lists_a_crawls_parts_of_run_progress_which_only_foxhound_reaches() {
    let emitted = emit();

    assert_eq!(
        emitted.catalog["kind_parts"],
        json!([{
            "name": "run.progress",
            "product": "foxhound",
            "kind": "crawl",
            "description": emitted.catalog["kind_parts"][0]["description"],
            "type": { "$ref": "#/$defs/CrawlRunProgress" },
            "arrived_in": "0.1",
        }])
    );
    let foxhound = project(&emitted.catalog, &emitted.bundle, Product::Foxhound).unwrap();
    let collie = project(&emitted.catalog, &emitted.bundle, Product::Collie).unwrap();
    for name in CRAWL_PROGRESS_TYPES {
        assert!(
            foxhound["$defs"].get(name).is_some(),
            "Foxhound reaches {name}"
        );
        assert!(collie["$defs"].get(name).is_none(), "Collie reaches {name}");
    }
    assert_eq!(collie["kind_parts"], json!([]));
}

/// The `"x-goodfetch-personal"` keyword is accepted in JSON Schema Draft
/// 2020-12 and by the schema bundle / codegen annotation walkers, and both
/// Products carry `personal_data_notice` in `audit_kind` and
/// `run_warning_code` (ADR 0016; ticket 673).
///
/// Covers: `story:4-78`
#[test]
fn the_bundle_and_codegen_accept_the_personal_data_keyword() {
    let emitted = emit();
    for product in [Product::Collie, Product::Foxhound] {
        let projected = project(&emitted.catalog, &emitted.bundle, product).unwrap();
        let has = |shared_type: &str, name: &str| {
            projected["shared_type_values"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["type"] == shared_type && entry["name"] == name)
        };
        assert!(has("audit_kind", "personal_data_notice"));
        assert!(has("run_warning_code", "personal_data_notice"));
    }

    let annotated = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "required": ["email"],
        "properties": {
            "email": {
                "type": "string",
                "x-goodfetch-personal": true
            }
        }
    });
    let validator = jsonschema::validator_for(&annotated).unwrap();
    assert!(validator.is_valid(&json!({ "email": "ada@example.test" })));
    assert!(!validator.is_valid(&json!({ "email": 42 })));
    assert_eq!(
        goodfetch_protocol::site_preferences::personal_fields(&annotated),
        vec!["email"]
    );
}
