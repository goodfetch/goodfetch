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

/// Collects the visible (`pub` and `pub(...)`) field types of `struct RunParts`
/// from parsed Rust items.
fn collect_run_parts_fields(items: &[syn::Item], out: &mut BTreeSet<String>) -> bool {
    let mut found = false;
    for item in items {
        match item {
            syn::Item::Struct(item_struct) if item_struct.ident == "RunParts" => {
                found = true;
                for field in &item_struct.fields {
                    if matches!(field.vis, syn::Visibility::Inherited) {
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
/// of each visible field of `RunParts`, parsed structurally via `syn`.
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

/// Sentinel recorded when an `impl` touching `CallContext` contains an
/// unexpanded macro or verbatim item that cannot be statically audited.
const UNEXPANDED_IMPL_ITEM: &str = "<unexpanded-impl-item>";

/// Whether `ty` refers to `CallContext` (bare, path-qualified, referenced,
/// pointer, or grouped/parenthesized).
fn is_call_context_type(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "CallContext"),
        syn::Type::Reference(reference) => is_call_context_type(&reference.elem),
        syn::Type::Ptr(ptr) => is_call_context_type(&ptr.elem),
        syn::Type::Group(group) => is_call_context_type(&group.elem),
        syn::Type::Paren(paren) => is_call_context_type(&paren.elem),
        _ => false,
    }
}

/// Collects all type identifiers referenced inside `ty`.
fn type_idents_in(ty: &syn::Type) -> BTreeSet<String> {
    let mut visitor = TypeIdents {
        skip_wrappers: false,
        idents: BTreeSet::new(),
    };
    visitor.visit_type(ty);
    visitor.idents
}

/// Whether any type argument inside `trait_path` references `CallContext`
/// (e.g., `From<&CallContext>` or `TryFrom<CallContext>`).
fn trait_mentions_call_context(trait_path: &syn::Path) -> bool {
    let mut visitor = TypeIdents {
        skip_wrappers: false,
        idents: BTreeSet::new(),
    };
    visit::visit_path(&mut visitor, trait_path);
    visitor.idents.contains("CallContext")
}

/// Records all exposed surfaces inside an `impl` block that touches `CallContext`.
fn collect_impl_exposures(
    item_impl: &syn::ItemImpl,
    self_is_ctx: bool,
    trait_has_ctx: bool,
    found: &mut Vec<(String, BTreeSet<String>)>,
) {
    if trait_has_ctx {
        let trait_name = item_impl
            .trait_
            .as_ref()
            .and_then(|(path, _)| path.segments.last())
            .map_or_else(|| "Trait".to_owned(), |seg| seg.ident.to_string());
        found.push((
            format!("impl {trait_name}"),
            type_idents_in(&item_impl.self_ty),
        ));
    }

    if self_is_ctx && let Some((trait_path, _)) = &item_impl.trait_ {
        let mut visitor = TypeIdents {
            skip_wrappers: false,
            idents: BTreeSet::new(),
        };
        visit::visit_path(&mut visitor, trait_path);
        if !visitor.idents.is_empty() {
            let trait_name = trait_path
                .segments
                .last()
                .map_or_else(|| "Trait".to_owned(), |seg| seg.ident.to_string());
            found.push((format!("impl {trait_name}"), visitor.idents));
        }
    }

    for impl_item in &item_impl.items {
        match impl_item {
            syn::ImplItem::Fn(method) => {
                let mut visitor = TypeIdents {
                    skip_wrappers: false,
                    idents: BTreeSet::new(),
                };
                visitor.visit_return_type(&method.sig.output);
                found.push((method.sig.ident.to_string(), visitor.idents));
            }
            syn::ImplItem::Type(assoc_ty) => {
                found.push((
                    format!("type {}", assoc_ty.ident),
                    type_idents_in(&assoc_ty.ty),
                ));
            }
            syn::ImplItem::Const(assoc_const) => {
                found.push((
                    format!("const {}", assoc_const.ident),
                    type_idents_in(&assoc_const.ty),
                ));
            }
            syn::ImplItem::Macro(mac) => {
                let name = mac
                    .mac
                    .path
                    .segments
                    .last()
                    .map_or_else(|| "unknown".to_owned(), |seg| seg.ident.to_string());
                found.push((
                    format!("macro!({name})"),
                    BTreeSet::from([UNEXPANDED_IMPL_ITEM.to_owned()]),
                ));
            }
            _ => {
                found.push((
                    "verbatim".to_owned(),
                    BTreeSet::from([UNEXPANDED_IMPL_ITEM.to_owned()]),
                ));
            }
        }
    }
}

/// Collects every surface through which `CallContext` can expose a type:
/// visible fields on `struct CallContext`, methods, associated types/constants,
/// trait type arguments, `From<CallContext>`-style reverse trait impls, and
/// unexpanded macro/verbatim items (which fail closed).
fn collect_call_context_accessors(
    items: &[syn::Item],
    found: &mut Vec<(String, BTreeSet<String>)>,
) -> usize {
    let mut impl_blocks = 0;
    for item in items {
        match item {
            syn::Item::Struct(item_struct) if item_struct.ident == "CallContext" => {
                for (index, field) in item_struct.fields.iter().enumerate() {
                    if matches!(field.vis, syn::Visibility::Inherited) {
                        continue;
                    }
                    let label = field.ident.as_ref().map_or_else(
                        || format!("field {index}"),
                        |ident| format!("field {ident}"),
                    );
                    found.push((label, type_idents_in(&field.ty)));
                }
            }
            syn::Item::Impl(item_impl) => {
                let self_is_ctx = is_call_context_type(&item_impl.self_ty);
                let trait_has_ctx = item_impl
                    .trait_
                    .as_ref()
                    .is_some_and(|(path, _)| trait_mentions_call_context(path));
                if self_is_ctx || trait_has_ctx {
                    impl_blocks += 1;
                    collect_impl_exposures(item_impl, self_is_ctx, trait_has_ctx, found);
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

/// Each surface across `struct CallContext` and every `impl` touching
/// `CallContext` in `source`, with the set of type identifiers it exposes.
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

/// Accessors or impl surfaces of `CallContext` that expose any Run power type
/// (or contain an unexpanded macro/verbatim item that cannot be audited).
fn leaking_accessors(composition_source: &str, runs_source: &str) -> Vec<(String, Vec<String>)> {
    let mut forbidden = run_types_in(runs_source);
    forbidden.insert(UNEXPANDED_IMPL_ITEM.to_owned());
    accessors_in(composition_source)
        .into_iter()
        .filter_map(|(name, returned)| {
            let leaked: Vec<String> = returned.intersection(&forbidden).cloned().collect();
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

#[test]
fn syn_call_context_check_catches_deref_ref_impl_from_restricted_fields_and_macros() {
    let synthetic_runs = r"
        pub struct RunParts {
            pub identity: RunIdentity,
            pub end: RunEnd,
            pub(super) internal_power: RunInternalPower,
            pub(crate) crate_power: Arc<RunCratePower>,
        }
    ";
    let synthetic_composition = r"
        pub struct CallContext {
            private_ok: EngineContext,
            pub leaked_field: RunIdentity,
            pub(crate) leaked_crate_power: Arc<RunCratePower>,
        }

        impl CallContext {
            pub(crate) fn leak_internal(&self) -> &RunInternalPower { loop {} }
            leak_macro!();
        }

        impl std::ops::Deref for CallContext {
            type Target = RunIdentity;
            fn deref(&self) -> &Self::Target { loop {} }
        }

        impl RunAccess for &CallContext {
            fn leaked_end(self) -> RunEnd { loop {} }
        }

        impl From<&CallContext> for RunIdentity {
            fn from(_: &CallContext) -> Self { loop {} }
        }
    ";

    let leaks = leaking_accessors(synthetic_composition, synthetic_runs);
    assert_eq!(
        leaks,
        vec![
            (
                "field leaked_field".to_owned(),
                vec!["RunIdentity".to_owned()]
            ),
            (
                "field leaked_crate_power".to_owned(),
                vec!["RunCratePower".to_owned()]
            ),
            (
                "leak_internal".to_owned(),
                vec!["RunInternalPower".to_owned()]
            ),
            (
                "macro!(leak_macro)".to_owned(),
                vec![UNEXPANDED_IMPL_ITEM.to_owned()]
            ),
            ("type Target".to_owned(), vec!["RunIdentity".to_owned()]),
            ("leaked_end".to_owned(), vec!["RunEnd".to_owned()]),
            ("impl From".to_owned(), vec!["RunIdentity".to_owned()]),
        ]
    );
}
