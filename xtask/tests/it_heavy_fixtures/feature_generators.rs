//! The Feature inventory's generators of `command:`, `block-cause:`,
//! `mcp-profile:`, `skill:`, `plugin-kind:`, `sink:`, `adapter:` and
//! `integration:` (ADR 0072): each command of both Products' executables,
//! each Block cause, MCP profile and Plugin kind of the catalog, each agent
//! skill, each built-in Sink, each Framework adapter and each Integration
//! action or trigger is a Feature the moment it exists, with the Products
//! that carry it, and leaves the inventory when it goes. A kind whose source
//! does not exist yet generates nothing. A story is carried by both Products
//! unless its entry names the one Product that carries it.

use serde_json::{Value, json};

use crate::common::workspace::{Workspace, finding};

const JSON2TS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../node_modules/.bin/json2ts");
const DATAMODEL_CODEGEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../.venv/bin/datamodel-codegen"
);

fn codegen(workspace: &Workspace) {
    let outcome = workspace.xtask(&[
        "codegen",
        "--json2ts",
        JSON2TS,
        "--datamodel-codegen",
        DATAMODEL_CODEGEN,
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// The inventory's Features of `kind`, each as its ID and its Products.
fn features_of_kind(workspace: &Workspace, kind: &str) -> Vec<(String, Value)> {
    let inventory: Value =
        serde_json::from_str(&workspace.read_text("features/inventory.json")).unwrap();
    inventory["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|feature| feature["kind"] == kind)
        .map(|feature| {
            (
                feature["id"].as_str().unwrap().to_owned(),
                feature["products"].clone(),
            )
        })
        .collect()
}

fn both() -> Value {
    json!(["collie", "foxhound"])
}

fn foxhound() -> Value {
    json!(["foxhound"])
}

const COMMAND_LINES_EXAMPLE: &str = "crates/foxhound/goodfetch-foxhound/examples/command-lines.rs";

/// The namespaces file the stand-in gives.
const NAMESPACES: &str = "// The fixture's namespaces.\n[]\n";

/// Adds Foxhound's executable crate to the fixture, whose `command-lines`
/// example writes `command_lines` as both executables' command trees.
fn add_executable_crate(workspace: &Workspace, command_lines: &Value) {
    workspace.write(
        "crates/foxhound/goodfetch-foxhound/Cargo.toml",
        b"[package]\nname = \"goodfetch-foxhound\"\nversion.workspace = true\nedition.workspace = true\npublish.workspace = true\n\n[features]\nexecutable = []\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-foxhound/src/lib.rs",
        b"//! The fixture's stand-in of Foxhound's executable crate.\n",
    );
    write_command_lines(workspace, command_lines);
}

fn write_command_lines(workspace: &Workspace, command_lines: &Value) {
    let printed =
        |product: &str| json!({ "command_line": command_lines[product], "namespaces": NAMESPACES });
    let written = json!({ "collie": printed("collie"), "foxhound": printed("foxhound") });
    let source = format!(
        "fn main() {{\n    let folder = std::path::PathBuf::from(std::env::args_os().nth(1).unwrap());\n    std::fs::write(folder.join(\"command-lines.json\"), {:?}).unwrap();\n}}\n",
        written.to_string()
    );
    workspace.write(COMMAND_LINES_EXAMPLE, source.as_bytes());
}

fn tree(name: &str, commands: &[Value]) -> Value {
    json!({ "name": name, "commands": commands })
}

/// Collie's command line, which Foxhound's keeps, and Foxhound's, which adds
/// `crawl`.
fn command_lines(foxhound_adds_crawl: bool) -> Value {
    let shared = [
        tree("attached-engine", &[]),
        tree("browsers", &[tree("install", &[])]),
    ];
    let mut foxhound = shared.to_vec();
    if foxhound_adds_crawl {
        foxhound.push(tree("crawl", &[]));
    }
    json!({
        "collie": tree("goodfetch-collie", &shared),
        "foxhound": tree("goodfetch-foxhound", &foxhound),
    })
}

#[test]
fn each_command_of_both_executables_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    add_executable_crate(&workspace, &command_lines(true));

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "command"),
        vec![
            ("command:attached-engine".to_owned(), both()),
            ("command:browsers.install".to_owned(), both()),
            ("command:crawl".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn the_table_of_foxhounds_names_lists_the_commands_only_foxhound_carries() {
    let workspace = Workspace::from_fixture("codegen");
    add_executable_crate(&workspace, &command_lines(true));

    codegen(&workspace);

    let table = workspace.read_text("crates/goodfetch-protocol/generated/foxhound_names.rs");
    assert!(
        table.contains("pub const COMMANDS: &[&str] = &[\"crawl\"];\n"),
        "{table}"
    );
}

#[test]
fn a_removed_command_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    add_executable_crate(&workspace, &command_lines(true));
    codegen(&workspace);
    write_command_lines(&workspace, &command_lines(false));

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "command"),
        vec![
            ("command:attached-engine".to_owned(), both()),
            ("command:browsers.install".to_owned(), both()),
        ]
    );
}

#[test]
fn the_check_reads_the_committed_command_lines_and_runs_no_example() {
    let workspace = Workspace::from_fixture("codegen");
    add_executable_crate(&workspace, &command_lines(true));
    codegen(&workspace);
    workspace.write(
        "crates/goodfetch-protocol/generated/command_lines.json",
        command_lines(false).to_string().as_bytes(),
    );
    workspace.write(
        COMMAND_LINES_EXAMPLE,
        b"fn main() {\n    std::process::exit(3);\n}\n",
    );

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "drift",
                "crates/goodfetch-protocol/generated/foxhound_names.rs"
            ),
            finding("drift", "features/inventory.json"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

/// The fixture's modules of Collie's and Foxhound's entries.
const COLLIE_ENTRIES: &str = "crates/goodfetch-protocol/src/sample.rs";
const FOXHOUND_ENTRIES: &str = "crates/goodfetch-protocol/src/foxhound.rs";
/// The list of values of shared types each of them declares, empty.
const NO_SHARED_TYPE_VALUES: &str = "    shared_type_values: &[],\n";

/// The declaration of the value `name` of the shared type `shared_type`,
/// one line of its module's `shared_type_values`.
fn shared_type_value(name: &str, shared_type: &str) -> String {
    let variant: String = shared_type
        .split('_')
        .map(|word| word[..1].to_uppercase() + &word[1..])
        .collect();
    format!(
        "        crate::catalog::SharedTypeValue {{ shared_type: crate::catalog::SharedType::{variant}, name: {name:?}, description: \"A value.\", arrived_in: ARRIVED_IN }},\n"
    )
}

/// Gives the fixture's catalog the values of shared types `values` lists,
/// each as its name, Product and type, declared in that Product's module.
pub(crate) fn add_shared_type_values(workspace: &Workspace, values: &[(&str, &str, &str)]) {
    for (product, module) in [("collie", COLLIE_ENTRIES), ("foxhound", FOXHOUND_ENTRIES)] {
        let declared: String = values
            .iter()
            .filter(|(_, of, _)| *of == product)
            .map(|(name, _, shared_type)| shared_type_value(name, shared_type))
            .collect();
        if !declared.is_empty() {
            workspace.edit(
                module,
                NO_SHARED_TYPE_VALUES,
                &format!("    shared_type_values: &[\n{declared}    ],\n"),
            );
        }
    }
}

#[test]
fn each_block_cause_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    add_shared_type_values(
        &workspace,
        &[
            ("challenge", "collie", "block_cause"),
            ("decoy", "foxhound", "block_cause"),
            ("sample_echoes", "collie", "usage_kind"),
        ],
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "block-cause"),
        vec![
            ("block-cause:challenge".to_owned(), both()),
            ("block-cause:decoy".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn a_removed_block_cause_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    add_shared_type_values(
        &workspace,
        &[
            ("challenge", "collie", "block_cause"),
            ("rate_limit", "collie", "block_cause"),
        ],
    );
    codegen(&workspace);
    workspace.edit(
        COLLIE_ENTRIES,
        &shared_type_value("rate_limit", "block_cause"),
        "",
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "block-cause"),
        vec![("block-cause:challenge".to_owned(), both())]
    );
}

#[test]
fn each_mcp_profile_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    add_shared_type_values(
        &workspace,
        &[
            ("browser", "collie", "mcp_profile"),
            ("crawl", "foxhound", "mcp_profile"),
            ("challenge", "collie", "block_cause"),
        ],
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "mcp-profile"),
        vec![
            ("mcp-profile:browser".to_owned(), both()),
            ("mcp-profile:crawl".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn a_removed_mcp_profile_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    add_shared_type_values(
        &workspace,
        &[
            ("browser", "collie", "mcp_profile"),
            ("run", "collie", "mcp_profile"),
        ],
    );
    codegen(&workspace);
    workspace.edit(COLLIE_ENTRIES, &shared_type_value("run", "mcp_profile"), "");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "mcp-profile"),
        vec![("mcp-profile:browser".to_owned(), both())]
    );
}

/// Writes the agent skill whose source folder is `folder`, under `skills/`.
fn add_skill(workspace: &Workspace, folder: &str) {
    let name = folder.rsplit('/').next().unwrap();
    workspace.write(
        &format!("skills/{folder}/SKILL.md"),
        format!("---\nname: {name}\ndescription: A skill.\n---\n\nA skill.\n").as_bytes(),
    );
}

/// A folder without a `SKILL.md`, such as a topic's references, is no skill,
/// nor is a file such as the folder's README.
#[test]
fn each_skill_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write("skills/README.md", b"# Agent skills\n");
    add_skill(&workspace, "browse-pages");
    add_skill(&workspace, "foxhound/crawl-sites");
    workspace.write("skills/browse-pages/references/locators.md", b"Locators.\n");
    workspace.write("skills/drafts/notes.md", b"Notes.\n");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "skill"),
        vec![
            ("skill:browse-pages".to_owned(), both()),
            ("skill:crawl-sites".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn a_removed_skill_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    add_skill(&workspace, "browse-pages");
    add_skill(&workspace, "fill-forms");
    codegen(&workspace);
    workspace.remove_folder("skills/fill-forms");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "skill"),
        vec![("skill:browse-pages".to_owned(), both())]
    );
}

/// The check reads the skill files in process, so a skill added without
/// regenerating the inventory fails it, beside the rendering and list of
/// the fixture's Collie crate.
#[test]
fn the_check_fails_on_a_skill_the_inventory_lacks() {
    let workspace = Workspace::from_fixture("codegen");
    codegen(&workspace);
    add_skill(&workspace, "browse-pages");

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("drift", "crates/goodfetch-collie/generated/skills.rs"),
            finding(
                "drift",
                "crates/goodfetch-collie/generated/skills/browse-pages/SKILL.md"
            ),
            finding("drift", "features/inventory.json"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

/// The fixture has no executable crate, no Block cause, no MCP profile, no
/// `skills/` folder, no `sinks.toml`, no `adapters/` folder and no
/// `integrations/` folder, as the repository had before each source landed.
#[test]
fn a_kind_whose_source_does_not_exist_generates_nothing_and_fails_nothing() {
    let workspace = Workspace::from_fixture("codegen");

    codegen(&workspace);

    assert_eq!(
        [
            features_of_kind(&workspace, "command"),
            features_of_kind(&workspace, "block-cause"),
            features_of_kind(&workspace, "mcp-profile"),
            features_of_kind(&workspace, "skill"),
            features_of_kind(&workspace, "sink"),
            features_of_kind(&workspace, "adapter"),
            features_of_kind(&workspace, "integration"),
        ],
        [vec![], vec![], vec![], vec![], vec![], vec![], vec![]]
    );
}

#[test]
fn each_plugin_kind_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.edit(
        FOXHOUND_ENTRIES,
        "    plugin_kinds: &[],\n",
        concat!(
            "    plugin_kinds: &[crate::catalog::PluginKind {\n",
            "        name: \"sample_page_filter\",\n",
            "        description: \"A sample Foxhound Plugin kind.\",\n",
            "        methods: &[],\n",
            "        chosen_by: None,\n",
            "        sdk_option: None,\n",
            "        sdk_builder: None,\n",
            "        sdk_stream: None,\n",
            "        handler_failed: None,\n",
            "        unavailable: None,\n",
            "        stability: Stability::Experimental,\n",
            "        arrived_in: ARRIVED_IN,\n",
            "    }],\n",
        ),
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "plugin-kind"),
        vec![
            ("plugin-kind:sample_page_filter".to_owned(), foxhound()),
            ("plugin-kind:sample_store".to_owned(), both()),
        ]
    );
}

#[test]
fn a_removed_plugin_kind_leaves_the_inventory_and_empty_generates_nothing() {
    let workspace = Workspace::from_fixture("codegen");
    codegen(&workspace);
    assert_eq!(
        features_of_kind(&workspace, "plugin-kind"),
        vec![("plugin-kind:sample_store".to_owned(), both())]
    );

    workspace.edit(
        COLLIE_ENTRIES,
        concat!(
            "    plugin_kinds: &[PluginKind {\n",
            "        name: \"sample_store\",\n",
            "        description: \"Keeps values by key for the sample operations.\",\n",
            "        methods: &[PluginMethod {\n",
            "            name: \"put\",\n",
            "            description: \"Keeps a value under a key.\",\n",
            "            params: schema_of::<SampleStorePutParams>,\n",
            "            result: schema_of::<SampleStorePutResult>,\n",
            "        }],\n",
            "        chosen_by: None,\n",
            "        sdk_option: None,\n",
            "        sdk_builder: None,\n",
            "        sdk_stream: None,\n",
            "        handler_failed: None,\n",
            "        unavailable: None,\n",
            "        stability: Stability::Experimental,\n",
            "        arrived_in: ARRIVED_IN,\n",
            "    }],\n",
        ),
        "    plugin_kinds: &[],\n",
    );

    codegen(&workspace);

    assert_eq!(features_of_kind(&workspace, "plugin-kind"), vec![]);
}

const SINKS_FILE: &str = "crates/foxhound/goodfetch-sink/sinks.toml";

/// Adds `crates/foxhound/goodfetch-sink/sinks.toml` to the fixture, excluding
/// that folder from the workspace glob as `goodfetch-fetch-tier` is excluded.
fn add_sink_crate(workspace: &Workspace, body: &str) {
    workspace.edit(
        "Cargo.toml",
        "  \"crates/foxhound/goodfetch-fetch-tier\",\n",
        "  \"crates/foxhound/goodfetch-fetch-tier\",\n  \"crates/foxhound/goodfetch-sink\",\n",
    );
    workspace.write(SINKS_FILE, body.as_bytes());
}

#[test]
fn each_built_in_sink_is_a_foxhound_feature() {
    let workspace = Workspace::from_fixture("codegen");
    add_sink_crate(&workspace, "sinks = [\"sqlite\", \"postgres\"]\n");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "sink"),
        vec![
            ("sink:postgres".to_owned(), foxhound()),
            ("sink:sqlite".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn a_removed_sink_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    add_sink_crate(&workspace, "sinks = [\"sqlite\", \"postgres\"]\n");
    codegen(&workspace);
    workspace.write(SINKS_FILE, b"sinks = [\"sqlite\"]\n");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "sink"),
        vec![("sink:sqlite".to_owned(), foxhound())]
    );
}

#[test]
fn the_check_fails_on_a_sink_the_inventory_lacks() {
    let workspace = Workspace::from_fixture("codegen");
    codegen(&workspace);
    add_sink_crate(&workspace, "sinks = [\"sqlite\"]\n");

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("drift", "features/inventory.json")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_invalid_sinks_file_fails_codegen() {
    for bad in [
        "sinks = [\"not_a_catalog_sink\"]\n",
        "sinks = [\"sqlite\", \"sqlite\"]\n",
        "sinks = [\"sqlite\"]\nextra = true\n",
    ] {
        let workspace = Workspace::from_fixture("codegen");
        add_sink_crate(&workspace, bad);

        let outcome = workspace.xtask(&["codegen", "--check"]);

        assert_ne!(outcome.code, 0, "expected failure for:\n{bad}");
        assert!(
            outcome.stderr.contains("sinks.toml"),
            "expected sinks.toml error for:\n{bad}\ngot:\n{}",
            outcome.stderr
        );
    }
}

#[test]
fn each_adapter_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write("adapters/collie/README.md", b"# Collie adapters\n");
    workspace.write(
        "adapters/collie/ai-sdk/package.json",
        b"{\"name\":\"@goodfetch/collie-ai-sdk\"}\n",
    );
    workspace.write(
        "adapters/collie/langchain-python/pyproject.toml",
        b"[project]\nname = \"goodfetch-collie-langchain\"\n",
    );
    workspace.write("adapters/collie/draft/notes.md", b"not a package\n");
    // Foxhound carries its own package for `ai-sdk` (deduplicated with Collie's
    // `both`) and a Foxhound-only adapter `llamaindex`.
    workspace.write(
        "adapters/foxhound/ai-sdk/package.json",
        b"{\"name\":\"@goodfetch/foxhound-ai-sdk\"}\n",
    );
    workspace.write(
        "adapters/foxhound/llamaindex/pyproject.toml",
        b"[project]\nname = \"goodfetch-foxhound-llamaindex\"\n",
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "adapter"),
        vec![
            ("adapter:ai-sdk".to_owned(), both()),
            ("adapter:langchain-python".to_owned(), both()),
            ("adapter:llamaindex".to_owned(), foxhound()),
        ]
    );
}

#[test]
fn a_removed_adapter_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write("adapters/collie/ai-sdk/package.json", b"{}\n");
    workspace.write("adapters/collie/mastra/package.json", b"{}\n");
    codegen(&workspace);
    workspace.remove_folder("adapters/collie/mastra");

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "adapter"),
        vec![("adapter:ai-sdk".to_owned(), both())]
    );
}

#[test]
fn the_check_fails_on_an_adapter_the_inventory_lacks() {
    let workspace = Workspace::from_fixture("codegen");
    codegen(&workspace);
    workspace.write("adapters/collie/ai-sdk/package.json", b"{}\n");

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("drift", "features/inventory.json")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_invalid_adapter_folder_name_fails_codegen() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write("adapters/collie/bad name/package.json", b"{}\n");

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_ne!(
        outcome.code, 0,
        "expected failure for invalid adapter folder name"
    );
}

#[test]
fn each_integration_action_and_trigger_is_a_feature_with_its_products() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write("integrations/collie/README.md", b"# Collie integrations\n");
    workspace.write(
        "integrations/collie/n8n/integration.toml",
        b"actions = [\"start-recipe\"]\ntriggers = [\"notification\"]\n",
    );
    workspace.write("integrations/collie/draft/notes.md", b"no manifest\n");
    // Foxhound repeats `start-recipe` (stays `both`) and adds `start-crawl` and
    // `new-records` (Foxhound-only).
    workspace.write(
        "integrations/foxhound/n8n/integration.toml",
        b"actions = [\"start-recipe\", \"start-crawl\"]\ntriggers = [\"new-records\"]\n",
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "integration"),
        vec![
            ("integration:n8n/new-records".to_owned(), foxhound()),
            ("integration:n8n/notification".to_owned(), both()),
            ("integration:n8n/start-crawl".to_owned(), foxhound()),
            ("integration:n8n/start-recipe".to_owned(), both()),
        ]
    );
}

#[test]
fn a_removed_integration_entry_leaves_the_inventory() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.write(
        "integrations/collie/n8n/integration.toml",
        b"actions = [\"start-recipe\", \"get-run-report\"]\n",
    );
    codegen(&workspace);
    workspace.write(
        "integrations/collie/n8n/integration.toml",
        b"actions = [\"start-recipe\"]\n",
    );

    codegen(&workspace);

    assert_eq!(
        features_of_kind(&workspace, "integration"),
        vec![("integration:n8n/start-recipe".to_owned(), both())]
    );
}

#[test]
fn the_check_fails_on_an_integration_the_inventory_lacks() {
    let workspace = Workspace::from_fixture("codegen");
    codegen(&workspace);
    workspace.write(
        "integrations/foxhound/n8n/integration.toml",
        b"actions = [\"start-crawl\"]\n",
    );

    let outcome = workspace.xtask(&["codegen", "--check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("drift", "features/inventory.json")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_invalid_integration_manifest_fails_codegen() {
    for bad in [
        "actions = [\"start-crawl\", \"start-crawl\"]\n",
        "actions = [\"same\"]\ntriggers = [\"same\"]\n",
        "actions = [\"bad/name\"]\n",
        "actions = [\"bad:name\"]\n",
        "actions = [\"\"]\n",
        "actions = [\"ok\"]\nunknown = 1\n",
    ] {
        let workspace = Workspace::from_fixture("codegen");
        workspace.write("integrations/foxhound/n8n/integration.toml", bad.as_bytes());

        let outcome = workspace.xtask(&["codegen", "--check"]);

        assert_ne!(outcome.code, 0, "expected failure for:\n{bad}");
        assert!(
            outcome.stderr.contains("integration.toml"),
            "expected integration.toml error for:\n{bad}\ngot:\n{}",
            outcome.stderr
        );
    }
}

/// A story of Foxhound's part, such as a work item's lease, names its
/// Product, so Collie's view never lists it (ADR 0094).
#[test]
fn a_story_naming_its_product_is_carried_by_that_product_alone() {
    let workspace = Workspace::from_fixture("codegen");
    workspace.append(
        "features/stories/1.toml",
        "\n[[story]]\nid = 900\ntitle = \"As a developer, I want a crawl's work item leased.\"\nmilestone = \"M1 Core\"\njourney = false\nnot_journey = \"part\"\nstatus = \"active\"\nproduct = \"foxhound\"\n",
    );

    codegen(&workspace);

    let stories = features_of_kind(&workspace, "story");
    assert!(
        stories.contains(&("story:1-900".to_owned(), foxhound())),
        "{stories:?}"
    );
    assert!(stories.iter().any(|(_, products)| *products == both()));
}
