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

    // Verify `.size-limit.json` excludes both types-only generated files from `collie-client`.
    let size_limit: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".size-limit.json")).unwrap())
            .unwrap();
    let collie_paths: Vec<&str> = size_limit
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "collie-client")
        .unwrap()["path"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "!sdks/typescript/collie-client/src/generated/shared-types.ts",
        "!sdks/typescript/collie-client/src/generated/settings-types.ts",
    ] {
        assert!(
            collie_paths.contains(&expected),
            "expected `{expected}` in collie-client size-limit paths: {collie_paths:?}"
        );
    }
}
