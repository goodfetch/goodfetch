use std::path::Path;

use goodfetch_protocol::catalog::Product;
use serde_json::{Value, json};

use super::super::layer::Layer;
use super::{index, operations};

/// Strips `//` line comments and `/* ... */` block comments while preserving
/// string literals so top-level statements can be inspected accurately.
fn strip_ts_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                let quote = bytes[i];
                out.push(quote as char);
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    out.push(b as char);
                    i += 1;
                    if b == b'\\' && i < bytes.len() {
                        out.push(bytes[i] as char);
                        i += 1;
                    } else if b == quote {
                        break;
                    }
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            _ => {
                let ch = source[i..].chars().next().expect("valid utf-8 boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// Checks that every top-level TypeScript statement in `source` is a pure
/// type-only declaration (`import type`, `export type`, or `export interface`)
/// with zero runtime JavaScript value declarations.
fn assert_zero_runtime_ts(label: &str, source: &str) -> Result<(), String> {
    let stripped = strip_ts_comments(source);
    let bytes = stripped.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let rest = &stripped[i..];
        let is_interface = rest.starts_with("export interface ");
        let is_type_stmt = rest.starts_with("import type ") || rest.starts_with("export type ");
        if !is_interface && !is_type_stmt {
            let snippet: String = rest.lines().take(2).collect::<Vec<_>>().join(" ");
            return Err(format!(
                "{label}: found non-type-only top-level statement: `{snippet}`"
            ));
        }
        let mut depth = 0usize;
        let mut saw_brace = false;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' | b'`' => {
                    let quote = bytes[i];
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i += 2;
                        } else if bytes[i] == quote {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'{' => {
                    depth += 1;
                    saw_brace = true;
                    i += 1;
                }
                b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    if is_interface && saw_brace && depth == 0 {
                        break;
                    }
                }
                b';' if !is_interface && depth == 0 => {
                    i += 1;
                    break;
                }
                _ => i += 1,
            }
        }
    }
    Ok(())
}

fn minimal_layer(product: Product) -> Layer {
    let collie = json!({
        "protocol_version": "0.1",
        "operations": [
            {
                "name": "engine.info",
                "product": "collie",
                "description": "Reports engine info.",
                "class": "read",
                "kind": "round_trip",
                "reach": "all_surfaces",
                "params": { "$ref": "#/$defs/Empty" },
                "result": { "$ref": "#/$defs/Empty" },
                "cancellable": false,
                "stability": "stable",
                "deprecated": null,
            },
            {
                "name": "page.goto",
                "product": "collie",
                "description": "Navigates a page.",
                "class": "effect",
                "kind": "round_trip",
                "reach": "all_surfaces",
                "params": { "$ref": "#/$defs/Empty" },
                "result": { "$ref": "#/$defs/Empty" },
                "cancellable": false,
                "stability": "experimental",
                "deprecated": null,
            }
        ],
        "events": [],
        "error_groups": [],
        "error_codes": [],
        "plugin_kinds": [],
        "$defs": { "Empty": { "type": "object" } },
    });
    let foxhound = json!({
        "protocol_version": "0.1",
        "operations": [],
        "events": [],
        "error_groups": [],
        "error_codes": [],
        "plugin_kinds": [],
        "$defs": { "Empty": { "type": "object" } },
    });
    let bundle = json!({ "$defs": {} });
    Layer::new(&bundle, &collie, &foxhound, product, "0.0.0").unwrap()
}

#[test]
fn collie_index_reexports_only_defined_types_omitting_root_interface() {
    let layer = minimal_layer(Product::Collie);

    let generated = index(&layer, &[]);

    assert!(
        generated.contains("export type { Empty } from \"./types.ts\";"),
        "{generated}"
    );
    assert!(
        !generated.contains("export type * from \"./types.ts\";"),
        "wildcard re-export from types.ts leaks CollieTypes:\n{generated}"
    );
    assert!(!generated.contains("CollieTypes"), "{generated}");
}

#[test]
fn operation_markers_freeze_shared_marker_objects() {
    let layer = minimal_layer(Product::Collie);

    let generated = operations(&layer);

    assert!(
        generated.contains(
            "const STABLE: EntryMarkers = Object.freeze({ experimental: false, deprecated: undefined });"
        ),
        "{generated}"
    );
    assert!(
        generated.contains(
            "const EXPERIMENTAL: EntryMarkers = Object.freeze({ experimental: true, deprecated: undefined });"
        ),
        "{generated}"
    );
}

#[test]
fn zero_runtime_checker_rejects_runtime_value_declarations() {
    assert!(assert_zero_runtime_ts("const", "export const x = 1;").is_err());
    assert!(assert_zero_runtime_ts("fn", "export function f() {}").is_err());
    assert!(assert_zero_runtime_ts("value-import", "import { x } from \"./a.ts\";").is_err());
    assert!(
        assert_zero_runtime_ts(
            "pure-types",
            "// comment\nimport type { A } from \"./a.ts\";\n/** doc */\nexport interface B { readonly a?: A; }\nexport type C = \"x\" | (string & {});\n"
        )
        .is_ok()
    );
}

#[test]
fn excluded_generated_type_files_contain_zero_runtime_declarations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for relative in [
        "sdks/typescript/collie-client/src/generated/shared-types.ts",
        "sdks/typescript/collie-client/src/generated/settings-types.ts",
        "sdks/typescript/foxhound/src/generated/settings-types.ts",
    ] {
        let path = root.join(relative);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("reading {}: {err}", path.display()));
        assert_zero_runtime_ts(relative, &source).unwrap_or_else(|msg| panic!("{msg}"));
    }

    // Verify `.size-limit.json` measures the compiled ESM bundle for `collie-client`
    // (where types-only generated files emit zero runtime code).
    let size_limit: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".size-limit.json")).unwrap())
            .unwrap();
    let collie_path = size_limit
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "collie-client")
        .unwrap()["path"]
        .as_str()
        .unwrap();
    assert_eq!(
        collie_path, "sdks/typescript/collie-client/dist/index.js",
        "expected compiled ESM dist entry in collie-client size-limit config"
    );
}

fn experimental_types_collie_fixture() -> Value {
    json!({
        "protocol_version": "0.1",
        "operations": [
            {
                "name": "daemon.health",
                "product": "collie",
                "description": "Reports daemon health.",
                "class": "read",
                "kind": "round_trip",
                "reach": "all_surfaces",
                "params": { "$ref": "#/$defs/SharedId" },
                "result": { "$ref": "#/$defs/DaemonHealth" },
                "cancellable": false,
                "stability": "stable",
                "deprecated": null,
            },
            {
                "name": "run.abort",
                "product": "collie",
                "description": "Aborts a Run.",
                "class": "idempotent_write",
                "kind": "round_trip",
                "reach": "all_surfaces",
                "params": { "$ref": "#/$defs/RunAbortParams" },
                "result": { "$ref": "#/$defs/SharedId" },
                "cancellable": false,
                "stability": "experimental",
                "deprecated": null,
            }
        ],
        "events": [],
        "error_groups": [],
        "error_codes": [],
        "plugin_kinds": [],
        "$defs": {
            "SharedId": { "type": "string", "description": "A shared identifier." },
            "DaemonHealth": { "type": "object", "description": "Daemon health." },
            "RunAbortParams": {
                "type": "object",
                "description": "What `run.abort` takes.",
                "properties": {
                    "run_id": { "$ref": "#/$defs/SharedId" },
                    "reason": { "$ref": "#/$defs/AbortDetail" }
                },
                "oneOf": [
                    { "type": "object", "properties": { "kind": { "const": "now" } } },
                    { "type": "object", "properties": { "kind": { "const": "later" } } }
                ]
            },
            "AbortDetail": { "type": "string", "description": "Why the Run stopped." }
        },
    })
}

#[test]
fn experimental_types_and_operation_fields_carry_tsdoc_experimental_marker() {
    let collie = experimental_types_collie_fixture();
    let foxhound = json!({
        "protocol_version": "0.1",
        "operations": [],
        "events": [],
        "error_groups": [],
        "error_codes": [],
        "plugin_kinds": [],
        "$defs": {},
    });
    let bundle = json!({ "$defs": {} });
    let layer = Layer::new(&bundle, &collie, &foxhound, Product::Collie, "0.0.0").unwrap();

    let generated = super::generate(&layer).unwrap();
    let defs = &generated.types.input["$defs"];
    let desc = |name: &str| defs[name]["description"].as_str().unwrap_or("");
    assert!(
        desc("RunAbortParams").contains("@experimental"),
        "RunAbortParams missing @experimental: {}",
        desc("RunAbortParams")
    );
    let hoisted_branch = defs["RunAbortParams"]["allOf"][1]["description"]
        .as_str()
        .unwrap_or("");
    assert!(
        hoisted_branch.contains("@experimental"),
        "RunAbortParams hoisted allOf union branch missing @experimental: {hoisted_branch}"
    );
    assert!(
        desc("AbortDetail").contains("@experimental"),
        "nested experimental type AbortDetail missing @experimental: {}",
        desc("AbortDetail")
    );
    assert!(
        !desc("DaemonHealth").contains("@experimental"),
        "stable DaemonHealth must not be @experimental: {}",
        desc("DaemonHealth")
    );
    assert!(
        !desc("SharedId").contains("@experimental"),
        "shared SharedId must not be @experimental: {}",
        desc("SharedId")
    );

    let ops = generated
        .files
        .iter()
        .find_map(|(name, text)| (*name == "operations.ts").then_some(text.as_str()))
        .unwrap();
    assert!(
        ops.contains("@experimental\n   */\n  \"run.abort\":"),
        "CollieOperationTypes missing @experimental on run.abort:\n{ops}"
    );
    assert!(
        !ops.contains("@experimental\n   */\n  \"daemon.health\":"),
        "CollieOperationTypes must not mark stable daemon.health @experimental:\n{ops}"
    );
}

#[test]
fn experimental_listener_marks_events_interface_experimental() {
    let generated =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/goodfetch-protocol/generated");
    let read = |name: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(generated.join(name)).unwrap()).unwrap()
    };
    let (bundle, collie, foxhound) = (
        read("bundle.json"),
        read("collie.json"),
        read("foxhound.json"),
    );
    let layer = Layer::new(&bundle, &collie, &foxhound, Product::Collie, "0.0.0").unwrap();
    let files = super::generate(&layer).unwrap().files;
    let handles = files
        .iter()
        .find_map(|(name, text)| (*name == "handles.ts").then_some(text.as_str()))
        .unwrap();
    assert!(
        handles.contains("@experimental\n */\nexport interface SessionEvents {"),
        "SessionEvents missing @experimental:\n{handles}"
    );
    assert!(
        handles.contains("@experimental\n */\nexport interface PageEvents {"),
        "PageEvents missing @experimental:\n{handles}"
    );
}

#[test]
fn experimental_hoisted_numbered_helper_types_carry_tsdoc_marker_while_stable_do_not() {
    let source = "\
/**
 * An Experimental intersection type.
 *
 * @experimental
 */
export type FieldFilter = {
  field: string;
} & FieldFilter1;
export type FieldFilter1 =
  | { op: \"equals\"; value: unknown }
  | { op: \"contains\"; text: string };
/**
 * A Stable union type.
 */
export type BlockCause = BlockCause2;
export type BlockCause2 = \"captcha\" | \"waf\";
";
    let rewritten =
        super::mark_experimental_helpers(source).expect("FieldFilter1 should be marked");
    assert!(
        rewritten.contains("/**\n * @experimental\n */\nexport type FieldFilter1 ="),
        "FieldFilter1 missing @experimental:\n{rewritten}"
    );
    assert!(
        !rewritten.contains("/**\n * @experimental\n */\nexport type BlockCause2 ="),
        "stable BlockCause2 must not be marked @experimental:\n{rewritten}"
    );
    assert_eq!(
        super::mark_experimental_helpers(&rewritten),
        None,
        "mark_experimental_helpers must be idempotent"
    );
}
