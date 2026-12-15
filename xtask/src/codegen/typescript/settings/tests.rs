use serde_json::{Value, json};

use super::{foxhound_settings_files, settings_files};
use crate::codegen::layer::Setting;
use crate::codegen::settings_tree::scope_type;

fn setting(name: &str, value: Value, clearable: bool, scopes: &[&str]) -> Setting {
    Setting {
        name: name.to_owned(),
        description: format!("What `{name}` shapes."),
        value,
        default: Value::Null,
        clearable,
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        deprecated: None,
    }
}

/// The text of the interface `name` in `module`.
fn interface<'a>(module: &'a str, name: &str) -> &'a str {
    let start = module
        .find(&format!("export interface {name} {{"))
        .unwrap_or_else(|| panic!("no interface {name} in:\n{module}"));
    let end = module[start..].find("\n}\n").unwrap() + start;
    &module[start..end]
}

/// Each scope types the settings its code sets, and the spelling knows
/// every setting, one only a file sets included, so that the engine
/// refuses that key by its wire name naming the file (ADR 0083).
#[test]
fn each_scope_types_the_settings_it_sets_by_their_camel_case_segments() {
    let settings = [
        setting(
            "timeout.navigation",
            json!({ "type": "integer", "minimum": 0 }),
            false,
            &["connection", "run"],
        ),
        setting(
            "content.extractor",
            json!({ "enum": ["dom_smoothie", "trafilatura"] }),
            false,
            &["connection", "run", "session", "page"],
        ),
        setting(
            "proxy.base_url",
            json!({ "type": "string", "pattern": "^x" }),
            true,
            &["connection", "run", "session"],
        ),
        setting(
            "tls.trusted_cas",
            json!({ "type": "array", "items": { "type": "string" } }),
            false,
            &[],
        ),
    ];

    let files = settings_files(&settings).unwrap();

    let page = interface(&files.types, "PageSettings");
    assert!(
        page.contains("readonly extractor?: \"dom_smoothie\" | \"trafilatura\";"),
        "{page}"
    );
    assert!(
        !page.contains("proxy") && !page.contains("timeout"),
        "{page}"
    );
    let session = interface(&files.types, "SessionSettings");
    assert!(
        session.contains("readonly baseURL?: string | null;"),
        "{session}"
    );
    assert!(!session.contains("timeout"), "{session}");
    let run = interface(&files.types, "RunSettings");
    assert!(run.contains("readonly navigation?: number;"), "{run}");
    assert!(
        ["Settings", "RunSettings", "SessionSettings", "PageSettings"]
            .iter()
            .all(|name| !interface(&files.types, name).contains("trustedCas")),
        "{}",
        files.types
    );
    assert!(
        files
            .runtime
            .contains("export type * from \"./settings-types.ts\";"),
        "{}",
        files.runtime
    );
    assert!(
        files
            .runtime
            .contains("tls: [\"tls\", {\n    trustedCas: \"trusted_cas\",\n  }],"),
        "{}",
        files.runtime
    );
    assert!(
        files
            .runtime
            .contains("proxy: [\"proxy\", {\n    baseURL: \"base_url\",\n  }],"),
        "{}",
        files.runtime
    );
}

#[test]
fn a_value_schema_types_its_objects_lists_and_alternatives() {
    let settings = [setting(
        "proxy.providers",
        json!({
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string", "format": "uri" },
                    "kinds": { "type": "array", "items": { "enum": ["a", "b"] } },
                    "price": { "oneOf": [{ "type": "integer" }, { "const": "free" }] },
                },
                "additionalProperties": false,
            },
        }),
        false,
        &["connection", "run"],
    )];

    let files = settings_files(&settings).unwrap();

    assert!(
        files.types.contains("readonly providers?: { readonly [key: string]: { readonly kinds?: readonly (\"a\" | \"b\")[]; readonly price?: number | \"free\"; readonly url: string } };"),
        "{}",
        files.types
    );
}

#[test]
fn a_value_schema_keyword_without_a_typescript_form_is_refused() {
    let settings = [setting(
        "x.y",
        json!({ "type": "string", "$ref": "#/$defs/Y" }),
        false,
        &["run"],
    )];

    let error = settings_files(&settings).unwrap_err();

    assert!(format!("{error:#}").contains("`$ref`"), "{error:#}");
}

#[test]
fn only_a_scope_that_takes_settings_has_a_settings_type() {
    assert_eq!(scope_type("session").unwrap(), "SessionSettings");
    assert!(scope_type("locator").is_err());
}

#[test]
fn a_crawl_types_collie_and_foxhound_run_settings_and_a_label_only_its_own() {
    let settings = [
        setting(
            "fetch.tier",
            json!({ "enum": ["auto", "http", "browser"] }),
            false,
            &["connection", "run", "label"],
        ),
        setting(
            "politeness.domain.concurrency",
            json!({ "type": "integer", "minimum": 1 }),
            false,
            &["connection", "run"],
        ),
        setting(
            "content.extractor",
            json!({ "enum": ["dom_smoothie", "trafilatura"] }),
            false,
            &["connection", "run", "label", "session", "page"],
        ),
        setting(
            "proxy.base_url",
            json!({ "type": "string" }),
            true,
            &["connection", "run", "session"],
        ),
    ];

    let files = foxhound_settings_files(&settings).unwrap();

    let crawl = interface(&files.types, "CrawlSettings");
    for typed in [
        "readonly tier?:",
        "readonly concurrency?: number;",
        "readonly extractor?:",
        "readonly baseURL?: string | null;",
    ] {
        assert!(crawl.contains(typed), "{typed} in {crawl}");
    }
    let label = interface(&files.types, "LabelSettings");
    assert!(
        label.contains("readonly tier?: \"auto\" | \"http\" | \"browser\";")
            && label.contains("readonly extractor?:"),
        "{label}"
    );
    assert!(
        !label.contains("politeness") && !label.contains("proxy"),
        "{label}"
    );
    assert!(
        files
            .runtime
            .contains("from \"@goodfetch/collie-client/runtime\";"),
        "{}",
        files.runtime
    );
    assert!(
        files
            .runtime
            .contains("export type * from \"./settings-types.ts\";"),
        "{}",
        files.runtime
    );
    assert!(
        !files.types.contains("interface RunSettings"),
        "{}",
        files.types
    );
}

#[test]
fn foxhounds_connect_types_its_connection_settings_and_sends_every_scopes_by_them() {
    let settings = [
        setting(
            "timeout.run",
            json!({ "type": "integer", "minimum": 1 }),
            true,
            &["connection"],
        ),
        setting(
            "crawl.max_depth",
            json!({ "type": "integer", "minimum": 0 }),
            false,
            &["connection", "run"],
        ),
    ];

    let files = foxhound_settings_files(&settings).unwrap();

    let connection = interface(&files.types, "FoxhoundSettings");
    let crawl = interface(&files.types, "CrawlSettings");
    assert!(
        connection.contains("readonly run?: number | null;")
            && connection.contains("readonly maxDepth?: number;"),
        "{connection}"
    );
    assert!(!crawl.contains("readonly run?:"), "{crawl}");
    assert!(
        files
            .runtime
            .contains("settingsOnWire(settings: FoxhoundSettings | undefined)"),
        "{}",
        files.runtime
    );
}

#[test]
fn a_value_names_its_declared_fields_in_camel_case_and_the_spelling_sends_them_by_the_wire_names() {
    let settings = [
        setting(
            "session.page_check",
            json!({
                "type": "object",
                "properties": {
                    "login_page": { "type": ["string", "null"] },
                    "headers": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                    },
                },
            }),
            true,
            &["run"],
        ),
        setting("session.name", json!({ "type": "string" }), false, &["run"]),
    ];

    let files = settings_files(&settings).unwrap();

    assert!(
        files.types.contains("readonly pageCheck?: { readonly headers?: { readonly [key: string]: string }; readonly loginPage?: string | null } | null;"),
        "{}",
        files.types
    );
    assert!(
        files.runtime.contains(
            "pageCheck: { setting: \"page_check\", value: { fields: { \"login_page\": \"loginPage\" } } },"
        ),
        "{}",
        files.runtime
    );
    assert!(
        files.runtime.contains("name: \"name\","),
        "{}",
        files.runtime
    );
}

#[test]
fn two_fields_of_a_value_that_spell_one_name_are_refused() {
    let settings = [setting(
        "session.page_check",
        json!({
            "type": "object",
            "properties": {
                "login_page": { "type": "string" },
                "loginPage": { "type": "string" },
            },
        }),
        false,
        &["run"],
    )];

    let error = settings_files(&settings).unwrap_err();

    assert!(format!("{error:#}").contains("loginPage"), "{error:#}");
}

#[test]
fn a_deprecated_setting_carries_its_deprecation_in_its_tsdoc_and_the_walkers_registry() {
    let mut old = setting(
        "timeout.wait",
        json!({ "type": "integer" }),
        false,
        &["connection", "run"],
    );
    old.deprecated = Some(goodfetch_protocol::catalog::Deprecation {
        since: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
        replacement: Some("timeout.navigation".to_owned()),
        earliest_removal: goodfetch_protocol::catalog::ProtocolVersion { major: 1, minor: 0 },
        note: "Gone.".to_owned(),
    });
    let text = "Since 0.1, removed no earlier than 1.0: use `timeout.navigation` instead. Gone.";

    let files = settings_files(&[old]).unwrap();

    assert!(
        interface(&files.types, "RunSettings").contains(&format!(
            "     * `timeout.wait`.\n     *\n     * @deprecated {text}\n     */\n    readonly wait?: number;"
        )),
        "{}",
        files.types
    );
    assert!(
        files.runtime.contains(&format!(
            "const DEPRECATED_SETTINGS: DeprecatedSettings = new Map([\n  [\"timeout.wait\", {text:?}],\n]);"
        )),
        "{}",
        files.runtime
    );
    assert!(
        files
            .runtime
            .contains("return onWire(settings, SPELLING, DEPRECATED_SETTINGS);"),
        "{}",
        files.runtime
    );
}

/// `"x-goodfetch-personal": true` on a setting value schema is accepted by
/// TypeScript settings codegen as an untyped annotation (ADR 0016, ticket 673).
///
/// Covers: story:4-78
#[test]
fn settings_module_accepts_personal_data_keyword() {
    let settings = [setting(
        "user.email",
        json!({ "type": "string", "x-goodfetch-personal": true }),
        false,
        &["run"],
    )];
    let files = settings_files(&settings).unwrap();
    assert!(
        interface(&files.types, "RunSettings").contains("readonly email?: string;"),
        "{}",
        files.types
    );
}
