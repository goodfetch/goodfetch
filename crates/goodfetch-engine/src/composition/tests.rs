//! A handler reaches a Run only through the Runs' registry: no accessor of
//! `CallContext` hands out a `Run` or one of its powers (ADR 0145). It has
//! `runs()`, the registry's handle, and `engine()`, the engine's context.

use std::collections::BTreeSet;

use syn::visit::{self, Visit};

/// The source of `CallContext`, and of the Runs' module, whose `RunParts`
/// holds a live Run's identity and its powers.
const COMPOSITION: &str = include_str!("../composition.rs");
const RUNS: &str = include_str!("../runs.rs");

/// Standard container wrappers whose inner type arguments carry the domain
/// type in `RunParts` fields.
const CONTAINER_WRAPPERS: &[&str] = &[
    "Arc", "Box", "Option", "Pin", "Rc", "Result", "Vec", "BTreeMap", "HashMap", "Mutex", "RwLock",
];

/// Collects every type identifier referenced inside a `syn::Type` or return
/// signature.
#[derive(Default)]
struct TypeIdents {
    skip_wrappers: bool,
    idents: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for TypeIdents {
    fn visit_type_path(&mut self, type_path: &'ast syn::TypePath) {
        if let Some(last) = type_path.path.segments.last() {
            let name = last.ident.to_string();
            let is_wrapper = self.skip_wrappers && CONTAINER_WRAPPERS.contains(&name.as_str());
            if !is_wrapper {
                self.idents.insert(name);
            }
        }
        visit::visit_type_path(self, type_path);
    }
}

/// Collects the public field types of `struct RunParts` from parsed Rust items.
fn collect_run_parts_fields(items: &[syn::Item], out: &mut BTreeSet<String>) -> bool {
    let mut found = false;
    for item in items {
        match item {
            syn::Item::Struct(item_struct) if item_struct.ident == "RunParts" => {
                found = true;
                for field in &item_struct.fields {
                    if !matches!(field.vis, syn::Visibility::Public(_)) {
                        continue;
                    }
                    let mut visitor = TypeIdents {
                        skip_wrappers: true,
                        idents: BTreeSet::new(),
                    };
                    visitor.visit_type(&field.ty);
                    out.extend(visitor.idents);
                }
            }
            syn::Item::Mod(item_mod) => {
                if let Some((_, nested)) = &item_mod.content {
                    found |= collect_run_parts_fields(nested, out);
                }
            }
            _ => {}
        }
    }
    found
}

/// A live Run's parts and the registry's own record of it, and the domain type
/// of each public field of `RunParts`, parsed structurally via `syn`.
fn run_types_in(source: &str) -> BTreeSet<String> {
    let file = syn::parse_file(source).expect("invariant: runs.rs parses as valid Rust");
    let mut types: BTreeSet<String> = ["RunParts", "LiveRun", "RunSecrets"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert!(
        collect_run_parts_fields(&file.items, &mut types),
        "runs.rs declares struct RunParts"
    );
    types
}

/// Whether `ty` refers to `CallContext` (bare or path-qualified).
fn is_call_context_type(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "CallContext"),
        syn::Type::Group(group) => is_call_context_type(&group.elem),
        syn::Type::Paren(paren) => is_call_context_type(&paren.elem),
        _ => false,
    }
}

/// Collects every method across all `impl CallContext` blocks (inherent or
/// trait) from parsed Rust items, recording its name and every type identifier
/// appearing in its return type.
fn collect_call_context_accessors(
    items: &[syn::Item],
    found: &mut Vec<(String, BTreeSet<String>)>,
) -> usize {
    let mut impl_blocks = 0;
    for item in items {
        match item {
            syn::Item::Impl(item_impl) if is_call_context_type(&item_impl.self_ty) => {
                impl_blocks += 1;
                for impl_item in &item_impl.items {
                    let syn::ImplItem::Fn(method) = impl_item else {
                        continue;
                    };
                    let mut visitor = TypeIdents {
                        skip_wrappers: false,
                        idents: BTreeSet::new(),
                    };
                    visitor.visit_return_type(&method.sig.output);
                    found.push((method.sig.ident.to_string(), visitor.idents));
                }
            }
            syn::Item::Mod(item_mod) => {
                if let Some((_, nested)) = &item_mod.content {
                    impl_blocks += collect_call_context_accessors(nested, found);
                }
            }
            _ => {}
        }
    }
    impl_blocks
}

/// Each method across every `impl CallContext` block in `source`, with the set
/// of type identifiers referenced in its return type.
fn accessors_in(source: &str) -> Vec<(String, BTreeSet<String>)> {
    let file = syn::parse_file(source).expect("invariant: composition.rs parses as valid Rust");
    let mut found = Vec::new();
    let impl_blocks = collect_call_context_accessors(&file.items, &mut found);
    assert!(
        impl_blocks > 0,
        "composition.rs implements CallContext in at least one impl block"
    );
    found
}

/// Accessors of `CallContext` whose return type exposes any Run power type.
fn leaking_accessors(composition_source: &str, runs_source: &str) -> Vec<(String, Vec<String>)> {
    let run_types = run_types_in(runs_source);
    accessors_in(composition_source)
        .into_iter()
        .filter_map(|(name, returned)| {
            let leaked: Vec<String> = returned.intersection(&run_types).cloned().collect();
            (!leaked.is_empty()).then_some((name, leaked))
        })
        .collect()
}

#[test]
fn no_accessor_of_a_call_context_hands_out_a_run_or_one_of_its_powers() {
    let run_types = run_types_in(RUNS);
    let accessors = accessors_in(COMPOSITION);
    let expected_powers = [
        "RunIdentity",
        "RunCharging",
        "RunEnd",
        "OwnCopies",
        "RunFiles",
        "RunTrace",
        "RunPlugins",
    ];
    for power in expected_powers {
        assert!(
            run_types.contains(power),
            "{power} is read from runs.rs via syn"
        );
    }
    let expected_handles = ["runs", "engine"];
    for handle in expected_handles {
        assert!(
            accessors.iter().any(|(name, _)| name == handle),
            "{handle} is read from CallContext via syn"
        );
    }
    assert_eq!(
        leaking_accessors(COMPOSITION, RUNS),
        Vec::<(String, Vec<String>)>::new()
    );
}

#[test]
fn syn_call_context_check_catches_leaks_in_secondary_impl_blocks_and_wrapped_return_types() {
    let synthetic_runs = r"
        pub struct RunParts {
            pub identity: RunIdentity,
            pub trace: run_trace::RunTrace,
            pub plugins: Arc<RunPlugins>,
        }
    ";
    let synthetic_composition = r"
        impl CallContext {
            pub fn engine(&self) -> &EngineContext { loop {} }
        }

        impl crate::composition::CallContext {
            pub async fn leaked_identity(&self) -> Option<Arc<crate::runs::RunIdentity>> { loop {} }
            pub fn leaked_plugins(&self) -> &RunPlugins { loop {} }
            pub fn leaked_live_run(&self) -> impl Future<Output = LiveRun> { loop {} }
        }
    ";

    let leaks = leaking_accessors(synthetic_composition, synthetic_runs);
    assert_eq!(
        leaks,
        vec![
            ("leaked_identity".to_owned(), vec!["RunIdentity".to_owned()]),
            ("leaked_plugins".to_owned(), vec!["RunPlugins".to_owned()]),
            ("leaked_live_run".to_owned(), vec!["LiveRun".to_owned()]),
        ]
    );
}
