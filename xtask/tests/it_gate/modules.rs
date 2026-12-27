//! The module check (ADR 0126): each crate's `modules.toml` lists which of its
//! top-level modules may import which, and a file over 1,000 lines states why
//! it is still one concern.

use std::fmt::Write as _;

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const CLOCK: &str = "crates/goodfetch-engine/src/clock.rs";
const DISPATCH: &str = "crates/goodfetch-engine/src/dispatch.rs";
const ROOT: &str = "crates/goodfetch-engine/src/lib.rs";
const RETRY: &str = "crates/goodfetch-engine/src/retry.rs";
const BACKOFF: &str = "crates/goodfetch-engine/src/retry/backoff.rs";
const POLICY: &str = "crates/goodfetch-engine/src/retry/policy.rs";
const MODULES_FILE: &str = "crates/goodfetch-engine/modules.toml";

#[test]
fn imports_the_file_allows_pass() {
    let workspace = Workspace::from_fixture("modules");

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::through_use("clock-uses-retry.rs", CLOCK, "goodfetch-engine/clock->retry")]
#[case::through_a_qualified_path(
    "clock-names-retry-in-code.rs",
    CLOCK,
    "goodfetch-engine/clock->retry"
)]
#[case::inside_a_macro(
    "clock-names-retry-in-a-macro.rs",
    CLOCK,
    "goodfetch-engine/clock->retry"
)]
#[case::in_a_type_only(
    "clock-names-retry-in-a-signature.rs",
    CLOCK,
    "goodfetch-engine/clock->retry"
)]
#[case::from_a_submodule_through_super(
    "route-reaches-clock-through-super.rs",
    "crates/goodfetch-engine/src/dispatch/route.rs",
    "goodfetch-engine/dispatch->clock"
)]
#[case::inside_a_use_group(
    "dispatch-uses-a-group.rs",
    "crates/goodfetch-engine/src/dispatch.rs",
    "goodfetch-engine/dispatch->clock"
)]
fn import_the_file_does_not_allow_fails(
    #[case] case: &str,
    #[case] file: &str,
    #[case] subject: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.add_fixture_file(&format!("modules-cases/{case}"), file);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("forbidden-import", subject)]
    );
    assert_eq!(outcome.code, 1);
}

/// An item a sibling defines and the crate's root re-exports is that
/// sibling's: importing it through the root imports the sibling.
#[rstest]
#[case::through_use("dispatch-uses-a-root-re-export.rs", DISPATCH)]
#[case::inside_a_use_group("dispatch-uses-a-root-re-export-in-a-group.rs", DISPATCH)]
#[case::from_a_submodule_through_super(
    "route-reaches-a-root-re-export-through-super.rs",
    "crates/goodfetch-engine/src/dispatch/route.rs"
)]
fn import_through_the_roots_re_export_the_file_does_not_allow_fails(
    #[case] case: &str,
    #[case] file: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.add_fixture_file(&format!("modules-cases/{case}"), file);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch->clock"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// The fixture's root, with `more` after its own re-exports.
fn root_with(more: &str) -> String {
    format!(
        "//! A fixture engine crate.\n\nmod clock;\nmod dispatch;\nmod retry;\n\npub use clock::Tick;\npub use dispatch::dispatch;\n{more}\n"
    )
}

/// `dispatch`, whose body is `body`.
fn dispatch_with(body: &str) -> String {
    format!(
        "//! Dispatch.\n\nmod route;\n\npub fn dispatch() -> u64 {{\n    {body};\n    route::route()\n}}\n"
    )
}

/// The name the root gives is the one a module imports, however the root
/// spells the path it re-exports.
#[rstest]
#[case::under_another_name("pub use clock::Tick as Beat;", "let _beat = crate::Beat")]
#[case::from_a_group_through_crate("pub use crate::clock::{Tick as Beat, now};", "crate::now()")]
#[case::through_self("pub use self::clock::now;", "crate::now()")]
#[case::the_module_itself_under_another_name("pub use clock as time;", "crate::time::now()")]
#[case::a_name_the_root_imported_first(
    "use clock::Tick as Inner;\npub use Inner as Beat;",
    "let _beat = crate::Beat"
)]
#[case::through_a_crate_alias(
    "use crate as root; pub use root::clock::Tick as Alarm;",
    "let _beat = crate::Alarm"
)]
fn import_through_a_re_export_the_root_spells_another_way_fails(
    #[case] re_export: &str,
    #[case] body: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(ROOT, root_with(re_export).as_bytes());
    workspace.write(DISPATCH, dispatch_with(body).as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch->clock"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// A crate's library and its executable are two roots: a name the
/// executable's root imports from elsewhere hides none of the library's.
#[test]
fn import_through_the_re_export_of_the_library_fails_beside_the_same_name_in_the_executable() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        "crates/goodfetch-engine/src/main.rs",
        b"//! A fixture executable.\n\nuse std::time::Duration as Tick;\n\nfn main() {\n    let _wait = Tick::ZERO;\n}\n",
    );
    workspace.add_fixture_file("modules-cases/dispatch-uses-a-root-re-export.rs", DISPATCH);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch->clock"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// `::clock` is another crate, whatever the crate's own modules are called.
#[test]
fn re_export_of_another_crates_item_is_no_modules() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(ROOT, root_with("pub use ::clock::Level;").as_bytes());
    workspace.write(
        DISPATCH,
        dispatch_with("let _level = crate::Level::High").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

/// A glob names nothing the check can read, so the root may not re-export
/// a module's items with one.
#[test]
fn root_that_re_exports_a_module_with_a_glob_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(ROOT, root_with("pub use clock::*;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("glob-re-export", "goodfetch-engine/clock")]
    );
    assert_eq!(outcome.code, 1);
}

/// A module whose `#[path]` names a file outside the usual layout, such as
/// another crate's source compiled in, is checked from that file, found
/// relative to the declaring file's folder as `rustc` finds it.
#[test]
fn module_from_a_path_attribute_is_checked_from_its_file() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        "crates/goodfetch-engine/src/dispatch.rs",
        b"//! Dispatch.\n\n#[path = \"../shared/route.rs\"]\nmod route;\n\npub fn dispatch() -> u64 {\n    crate::retry::retry() + route::route()\n}\n",
    );
    workspace.add_fixture_file(
        "modules-cases/route-reaches-clock-through-super.rs",
        "crates/goodfetch-engine/shared/route.rs",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch->clock"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// `rustc` reads a `#[path]` file as it reads a `mod.rs`: what it declares
/// sits beside it, so that is where its modules are found.
#[test]
fn module_a_path_attributes_file_declares_is_found_beside_that_file() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        "crates/goodfetch-engine/src/dispatch.rs",
        b"//! Dispatch.\n\n#[path = \"../shared/route.rs\"]\nmod route;\n\npub fn dispatch() -> u64 {\n    crate::retry::retry() + route::route()\n}\n",
    );
    workspace.write(
        "crates/goodfetch-engine/shared/route.rs",
        b"//! Routes.\n\nmod hop;\n\npub fn route() -> u64 {\n    hop::hop()\n}\n",
    );
    workspace.write(
        "crates/goodfetch-engine/shared/hop.rs",
        b"//! Hops.\n\npub fn hop() -> u64 {\n    1\n}\n",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::module_missing_from_the_file(
    "unlisted-module.toml",
    None,
    "module-not-listed",
    "goodfetch-engine/dispatch"
)]
#[case::name_that_is_no_module(
    "unknown-module.toml",
    None,
    "unknown-module",
    "goodfetch-engine/cache"
)]
#[case::cycle_among_allowed_imports(
    "cycle.toml",
    Some((CLOCK, "//! Time.\n\npub(crate) fn now() -> u64 {\n    crate::dispatch::dispatch()\n}\n\npub struct Tick;\n")),
    "import-cycle",
    "goodfetch-engine"
)]
fn modules_file_that_does_not_match_the_crate_fails(
    #[case] case: &str,
    #[case] extra: Option<(&str, &str)>,
    #[case] kind: &str,
    #[case] subject: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.add_fixture_file(&format!("modules-cases/{case}"), MODULES_FILE);
    if let Some((path, text)) = extra {
        workspace.write(path, text.as_bytes());
    }

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![finding(kind, subject)]);
    assert_eq!(outcome.code, 1);
}

/// A module's `[submodules.<module>]` table holds its own submodules to the
/// same rules (ADR 0126).
#[rstest]
#[case::through_a_crate_path("policy-uses-backoff.rs")]
#[case::through_super("policy-reaches-backoff-through-super.rs")]
fn submodule_import_the_table_does_not_allow_fails(#[case] case: &str) {
    let workspace = Workspace::from_fixture("modules");
    workspace.add_fixture_file(
        &format!("modules-cases/{case}"),
        "crates/goodfetch-engine/src/retry/policy.rs",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// `retry`, with `more` after its own imports.
fn retry_with(more: &str) -> String {
    format!(
        "//! Retries.\n\nmod backoff;\nmod policy;\n\nuse crate::Tick;\nuse crate::clock;\n{more}\n\npub(crate) fn retry() -> u64 {{\n    let _beat = Tick;\n    clock::now() + backoff::delay()\n}}\n"
    )
}

/// `retry`'s submodule `backoff`, which defines `Delay`, with `item` after it.
fn backoff_with(item: &str) -> String {
    format!(
        "//! How long to wait before the next attempt.\n\npub(super) struct Delay;\n\n{item}\n\npub(super) fn delay() -> u64 {{\n    super::policy::attempts()\n}}\n"
    )
}

/// `retry`'s submodule `policy`, with `item` before its function.
fn policy_with(item: &str) -> String {
    format!(
        "//! How many attempts a call gets.\n\n{item}\n\npub(super) fn attempts() -> u64 {{\n    3\n}}\n"
    )
}

/// A sibling stays a sibling when reached through the crate's public API.
#[rstest]
#[case::module("pub use retry::backoff;", "use crate::backoff;")]
#[case::raw_import("pub use retry::backoff as pacing;", "use crate::r#pacing;")]
#[case::raw_alias("pub use retry::backoff as r#pacing;", "use crate::pacing;")]
#[case::group_and_alias(
    "pub use self::retry::{backoff as pacing};",
    "use crate::{pacing, Tick};"
)]
#[case::through_super("pub use retry::backoff as pacing;", "use super::super::pacing;")]
#[case::through_another_import(
    "use retry::backoff as inner; pub use inner as pacing;",
    "use crate::pacing;"
)]
#[case::aliased_parent("use retry::{self as attempts};", "use crate::attempts::backoff;")]
#[case::inside_a_group("", "use crate::{retry::{backoff as pacing}, Tick};")]
#[case::type_only(
    "pub use retry::backoff::Delay as Wait;",
    "type Duration = crate::Wait;"
)]
#[case::in_a_macro(
    "pub use retry::backoff as pacing;",
    "fn delays() -> usize { vec![crate::pacing::Delay].len() }"
)]
#[case::imported_parent(
    "use retry as retries;",
    "use crate::retries; use retries::backoff::Delay;"
)]
#[case::local_root(
    "pub use retry::backoff as pacing;",
    "use crate as root; use root::pacing;"
)]
#[case::aliased_super("", "use super as parent; type Wait = parent::backoff::Delay;")]
#[case::grouped_alias_in_a_macro(
    "use retry as retries;",
    "use crate::{retries as calls, Tick}; fn delays() { drop((Tick, vec![calls::backoff::Delay])); }"
)]
#[case::block_local_self(
    "use retry as retries;",
    "fn wait() { use super::super::retries::{self as calls}; let _ = calls::backoff::Delay; }"
)]
#[case::parent_glob("", "use super::*; type Wait = backoff::Delay;")]
#[case::root_glob(
    "pub use retry::backoff as pacing;",
    "use crate::*; type Wait = pacing::Delay;"
)]
#[case::alias_glob(
    "use retry as retries;",
    "use crate::retries::*; type Wait = backoff::Delay;"
)]
#[case::bare_type_from_glob(
    "pub use retry::backoff::Delay as Wait;",
    "use crate::*; type Duration = Wait;"
)]
#[case::glob_qualifier_shares_a_functions_name(
    "pub use retry::backoff as pacing;",
    "use crate::*; fn pacing() {} type Wait = pacing::Delay;"
)]
#[case::self_crate(
    "extern crate self as origin; pub use retry::backoff as pacing;",
    "type Wait = origin::pacing::Delay;"
)]
#[case::absolute_self_crate(
    "extern crate self as origin; pub use retry::backoff as pacing;",
    "type Wait = ::origin::pacing::Delay;"
)]
#[case::absolute_self_import(
    "extern crate self as origin; pub use retry::backoff as pacing;",
    "use ::origin::pacing as local; type Wait = local::Delay;"
)]
#[case::absolute_self_in_a_macro(
    "extern crate self as origin; pub use retry::backoff as pacing;",
    "fn count() -> usize { vec![::origin::pacing::Delay].len() }"
)]
fn submodule_import_through_the_crate_root_fails(#[case] root: &str, #[case] item: &str) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(ROOT, root_with(root).as_bytes());
    workspace.edit(RETRY, "mod backoff;", "pub mod backoff;");
    workspace.edit(
        BACKOFF,
        "pub(super) fn delay",
        "pub struct Delay;\n\npub(super) fn delay",
    );
    workspace.write(POLICY, policy_with(item).as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_permitted_sibling_reached_through_a_glob_is_used() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        BACKOFF,
        b"use super::*; pub(super) fn delay() -> u64 { policy::attempts() }",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_glob_through_a_crate_alias_still_hides_the_items_origins() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        ROOT,
        root_with("use crate as root; pub use root::clock::*;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("glob-re-export", "goodfetch-engine/clock")]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::module(
    "use retry::policy as events; use retry::backoff::delay as events;",
    "const N: u64 = 2; const COUNT: u64 = crate::events::N;"
)]
#[case::function(
    "use retry::backoff as events; use retry::policy::number as events;",
    "pub(crate) fn number() -> u64 { 2 } fn count() -> u64 { crate::events() }"
)]
fn a_function_and_module_re_exported_under_one_name_resolve_by_namespace(
    #[case] exports: &str,
    #[case] item: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.edit(RETRY, "mod policy;", "pub(crate) mod policy;");
    workspace.edit(RETRY, "mod backoff;", "pub(crate) mod backoff;");
    workspace.edit(BACKOFF, "pub(super) fn delay", "pub(crate) fn delay");
    workspace.write(ROOT, root_with(exports).as_bytes());
    workspace.write(POLICY, policy_with(item).as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_block_import_shadows_the_module_alias_only_in_that_block() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        CLOCK,
        clock_with("pub(crate) mod backoff { pub(crate) struct Delay; }").as_bytes(),
    );
    workspace.write(
        POLICY,
        policy_with(
            "use super as parent;
             fn count() {
                 { use crate::clock as parent; let _ = parent::backoff::Delay; }
                 let _ = parent::policy::attempts();
             }",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

fn policy_with_root_glob(item: &str) -> Workspace {
    let workspace = Workspace::from_fixture("modules");
    workspace.edit(RETRY, "mod backoff;", "pub(crate) mod backoff;");
    workspace.edit(BACKOFF, "pub(super) fn delay", "pub(crate) fn delay");
    workspace.write(ROOT, root_with("use retry::backoff::delay;").as_bytes());
    workspace.write(
        POLICY,
        policy_with(&format!("use crate::*; {item}")).as_bytes(),
    );
    workspace
}

#[rstest]
#[case::local("fn count() -> u64 { let delay = 2; delay }")]
#[case::parameter("fn count(delay: u64) -> u64 { delay }")]
#[case::test_method("struct Test; impl Test { #[cfg(test)] fn count() -> u64 { delay() } }")]
#[case::closure("fn count() -> Option<u64> { Some(4).map(|delay| delay + 1) }")]
#[case::match_arm(
    "fn count() -> u64 { match Some(4) { Some(delay) if delay > 1 => delay, _ => 0 } }"
)]
#[case::if_let(
    "fn count() -> u64 { if let Some(delay) = Some(4) && delay > 1 { delay } else { 0 } }"
)]
#[case::while_let(
    "fn count(mut n: Option<u64>) { while let Some(delay) = n.take() { let _ = delay; } }"
)]
#[case::for_loop("fn count() { for (delay,) in [(4,)] { let _ = delay; } }")]
#[case::local_in_format(r#"fn count() -> String { let delay = || 2; format!("{}", delay()) }"#)]
fn an_unreferenced_glob_name_does_not_import_its_sibling(#[case] item: &str) {
    let workspace = policy_with_root_glob(item);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::closure("fn count() -> Option<u64> { Some(4).map(|wait| wait + delay()) }")]
#[case::after_closure(
    "fn count() -> u64 { let offset = (|delay| delay + 1)(4); offset + delay() }"
)]
#[case::other_arm("fn count() -> u64 { match Some(4) { Some(delay) => delay, None => delay() } }")]
#[case::else_branch(
    "fn count() -> u64 { if let Some(delay) = Some(4) { delay } else { delay() } }"
)]
#[case::initializer("fn count() { if let Some(delay) = Some(delay()) { let _ = delay; } }")]
#[case::iterator("fn count() { for delay in [delay()] { let _ = delay; } }")]
#[case::format(r#"fn count() -> String { format!("{}", delay()) }"#)]
#[case::repeated_element("fn count() -> Vec<u64> { vec![delay(); 2] }")]
#[case::named_argument(r#"fn count() -> String { format!("{delay}", delay = delay()) }"#)]
fn a_glob_import_reaches_a_sibling_outside_the_shadowing_pattern(#[case] item: &str) {
    let workspace = policy_with_root_glob(item);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_self_crate_alias_does_not_hide_a_glob_imported_function() {
    let workspace = policy_with_root_glob("fn count() -> u64 { delay() }");
    workspace.edit(ROOT, "mod retry;", "mod retry; extern crate self as delay;");

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_named_macro_argument_does_not_import_its_label() {
    let workspace = policy_with_root_glob(
        r#"fn count() -> String { let _ = Tick; format!("{delay}", delay = 4) }"#,
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::module_alias(
    "use crate::clock as delay; fn count() -> u64 { let _ = delay::Tick; delay() }"
)]
#[case::chained_alias(
    "use crate::clock as time; use time as delay; fn count() -> u64 { let _ = delay::Tick; delay() }"
)]
#[case::block_alias(
    "fn count() -> u64 { use crate::clock as delay; let _ = delay::Tick; delay() }"
)]
#[case::trait_method(
    "trait Work { fn count(offset: u64) -> u64 { let _ = Tick; delay() + offset } }"
)]
#[case::block_module(
    "fn count() -> u64 {
        let _ = Tick;
        mod inner { pub fn read() -> u64 { crate::delay() } }
        inner::read()
    }"
)]
#[case::module_import(
    "fn count() -> u64 {
        let _ = Tick;
        mod inner { use crate::delay as backoff; pub fn read() -> u64 { backoff() } }
        inner::read()
    }"
)]
#[case::module_glob(
    "fn count(delay: u64) -> u64 {
        let _ = Tick;
        mod inner { use crate::*; pub fn read() -> u64 { delay() } }
        delay + inner::read()
    }"
)]
#[case::module_parent(
    "fn count() -> u64 {
        let _ = Tick;
        mod inner { pub fn read() -> u64 { super::super::backoff::delay() } }
        inner::read()
    }"
)]
#[case::outer_glob("fn count() -> u64 { use crate::clock::*; now() + delay() }")]
fn an_item_referencing_the_sibling_function_imports_it(#[case] item: &str) {
    let workspace = policy_with_root_glob(item);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::local_function(
    "use crate::clock::now as delay; fn count() -> u64 { let _ = Tick; delay() }"
)]
#[case::external_function(
    "use std::process::id as delay; fn count() -> u64 { let _ = Tick; u64::from(delay()) }"
)]
#[case::trait_parameter("trait Work { fn count(delay: u64) -> u64 { let _ = Tick; delay } }")]
#[case::test_trait_method(
    "trait Work { fn tick() -> Tick { Tick } #[cfg(test)] fn count() -> u64 { delay() } }"
)]
#[case::module_parameter(
    "fn count() -> u64 {
        let _ = Tick;
        mod inner { use crate::*; pub fn read(delay: u64) -> u64 { let _ = Tick; delay } }
        inner::read(1)
    }"
)]
#[case::module_function(
    "fn count() -> u64 {
        let _ = Tick;
        mod inner { pub fn read() -> u64 { delay() } fn delay() -> u64 { 2 } }
        inner::read()
    }"
)]
fn an_item_without_a_production_reference_does_not_import_the_sibling(#[case] item: &str) {
    let workspace = policy_with_root_glob(item);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_alias_through_another_module_only_binds_its_own_namespace() {
    let workspace = policy_with_root_glob(
        "use crate::clock::time as delay; fn count() -> u64 { let _ = delay::Tick; delay() }",
    );
    workspace.edit(
        CLOCK,
        "pub struct Tick;",
        "pub struct Tick; pub(crate) use crate::clock as time;",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_function_alias_leaves_a_glob_imported_module_visible() {
    let workspace = policy_with_root_glob(
        "use crate::clock::now as pacing; fn count() -> u64 { pacing() + pacing::delay() }",
    );
    workspace.write(ROOT, root_with("use retry::backoff as pacing;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_root_alias_named_like_a_sibling_but_from_another_module_passes() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(ROOT, root_with("use clock as backoff;").as_bytes());
    workspace.write(POLICY, policy_with("use crate::backoff::Tick;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_glob_through_an_alias_still_hides_the_items_origins() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        ROOT,
        root_with("use clock as time; pub use time::*;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("glob-re-export", "goodfetch-engine/clock")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_qualified_path_uses_the_module_even_when_a_function_shares_its_name() {
    let workspace = Workspace::from_fixture("modules");
    workspace.edit(RETRY, "mod backoff;", "pub(crate) mod backoff;");
    workspace.edit(BACKOFF, "pub(super) fn delay", "pub(crate) fn delay");
    workspace.write(
        ROOT,
        root_with("pub(crate) use retry::backoff::delay as retry;").as_bytes(),
    );
    workspace.write(
        POLICY,
        policy_with("use crate::retry::policy::attempts as count;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// An item a submodule defines and its parent re-exports is that
/// submodule's: a sibling importing it through the parent imports it.
#[rstest]
#[case::through_super("const WAIT: super::Delay = super::Delay;")]
#[case::through_a_crate_path("const WAIT: crate::retry::Delay = crate::retry::Delay;")]
#[case::inside_a_use_group("use super::{Delay, retry};")]
fn submodule_import_through_the_parents_re_export_the_table_does_not_allow_fails(
    #[case] item: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        RETRY,
        retry_with("pub(super) use backoff::Delay;").as_bytes(),
    );
    workspace.write(BACKOFF, backoff_with("").as_bytes());
    workspace.write(POLICY, policy_with(item).as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// The name the parent gives is the one a submodule imports, however the
/// parent spells the path it re-exports.
#[rstest]
#[case::under_another_name("pub(super) use backoff::Delay as Wait;")]
#[case::a_name_the_parent_imported_first(
    "use backoff::Delay as Inner;\npub(super) use Inner as Wait;"
)]
#[case::through_self("pub(super) use self::backoff::Delay as Wait;")]
#[case::through_the_crate("pub(super) use crate::retry::backoff::{Delay as Wait};")]
#[case::through_the_parents_parent("pub(super) use super::retry::backoff::Delay as Wait;")]
fn submodule_import_through_a_re_export_the_parent_spells_another_way_fails(
    #[case] re_export: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(RETRY, retry_with(re_export).as_bytes());
    workspace.write(BACKOFF, backoff_with("").as_bytes());
    workspace.write(POLICY, policy_with("use super::Wait;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::policy->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// A submodule naming its parent's re-export of its own item, or of another
/// crate's (`::backoff`, whatever the submodules are called), imports no
/// sibling.
#[rstest]
#[case::of_its_own_item(
    "pub(super) use backoff::Delay;",
    "const WAIT: super::Delay = super::Delay;",
    ""
)]
#[case::of_another_crates_item(
    "pub(super) use ::backoff::Delay;",
    "",
    "const WAIT: super::Delay = super::Delay;"
)]
fn submodule_import_through_a_re_export_of_no_sibling_passes(
    #[case] re_export: &str,
    #[case] in_backoff: &str,
    #[case] in_policy: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(RETRY, retry_with(re_export).as_bytes());
    workspace.write(BACKOFF, backoff_with(in_backoff).as_bytes());
    workspace.write(POLICY, policy_with(in_policy).as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// A parent's path through the crate's root reaches a top-level module, not
/// the submodule of the same name: naming what it brings imports no sibling.
#[rstest]
#[case::through_crate("pub(super) use crate::backoff::Delay;")]
#[case::through_super("pub(super) use super::backoff::Delay;")]
fn submodule_import_through_a_re_export_of_a_top_level_module_named_like_a_sibling_passes(
    #[case] re_export: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        ROOT,
        b"//! A fixture engine crate.\n\nmod backoff;\nmod clock;\nmod dispatch;\nmod retry;\n\npub use clock::Tick;\npub use dispatch::dispatch;\n",
    );
    workspace.write(
        "crates/goodfetch-engine/src/backoff.rs",
        b"//! A crate-wide back-off.\n\npub(crate) struct Delay;\n",
    );
    workspace.write(
        MODULES_FILE,
        b"[modules]\nbackoff = []\nclock = []\nretry = [\"backoff\", \"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n",
    );
    workspace.write(RETRY, retry_with(re_export).as_bytes());
    workspace.write(
        POLICY,
        policy_with("const WAIT: super::Delay = super::Delay;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// A glob names nothing the check can read, so a parent may not re-export
/// a submodule's items with one, as the root may not a module's.
#[test]
fn parent_that_re_exports_a_submodule_with_a_glob_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(RETRY, retry_with("pub(super) use backoff::*;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("glob-re-export", "goodfetch-engine/retry::backoff")]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::submodule_missing_from_the_table(
    "unlisted-submodule.toml",
    None,
    "module-not-listed",
    "goodfetch-engine/retry::policy"
)]
#[case::name_that_is_no_submodule(
    "unknown-submodule.toml",
    None,
    "unknown-module",
    "goodfetch-engine/retry::jitter"
)]
#[case::cycle_among_allowed_submodule_imports(
    "submodule-cycle.toml",
    Some((POLICY, "//! How many attempts a call gets.\n\npub(super) fn attempts() -> u64 {\n    super::backoff::delay()\n}\n")),
    "import-cycle",
    "goodfetch-engine/retry"
)]
fn submodule_table_that_does_not_match_the_module_fails(
    #[case] case: &str,
    #[case] extra: Option<(&str, &str)>,
    #[case] kind: &str,
    #[case] subject: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.add_fixture_file(&format!("modules-cases/{case}"), MODULES_FILE);
    if let Some((path, text)) = extra {
        workspace.write(path, text.as_bytes());
    }

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![finding(kind, subject)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn crate_without_a_modules_file_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.remove(MODULES_FILE);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-modules-file", "goodfetch-engine")]
    );
    assert_eq!(outcome.code, 1);
}

/// A module file of `lines` lines: a `//!` header (with `header_extra` on its
/// second line), then one function per line.
fn module_of(lines: usize, header_extra: &str) -> String {
    let mut text = format!("//! Time.\n{header_extra}\n");
    for index in 2..lines {
        writeln!(text, "pub(crate) fn now_{index}() {{}}").unwrap();
    }
    text
}

#[test]
fn file_over_1000_lines_without_a_size_line_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(CLOCK, module_of(1001, "//!").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![finding("oversized-file", CLOCK)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn file_over_1000_lines_with_a_size_line_passes() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        CLOCK,
        module_of(1001, "//! Size: one table of clock sources, kept whole.").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn test_items_do_not_count_toward_1000_lines() {
    let workspace = Workspace::from_fixture("modules");
    let mut text = module_of(990, "//!");
    text.push_str("#[cfg(test)]\nmod tests {\n");
    for index in 0..20 {
        writeln!(text, "    fn case_{index}() {{}}").unwrap();
    }
    text.push_str("}\n");
    workspace.write(CLOCK, text.as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

/// The fixture's `modules.toml`, with a `[crates]` table that lets `clock`
/// alone name the crate `wire`.
fn modules_file_with_wire_crate(modules: &str) -> String {
    format!(
        "[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n\n[crates]\nwire = [{modules}]\n"
    )
}

/// `clock`, which names the crate `wire` through `naming`.
fn clock_with(naming: &str) -> String {
    format!(
        "//! Time.\n\n{naming}\n\npub(crate) fn now() -> u64 {{\n    0\n}}\n\n/// One beat of the clock, which the crate's root re-exports.\npub struct Tick;\n"
    )
}

/// A crate the `[crates]` table names may be named by the modules it lists
/// alone (ADR 0146): another module's file, a submodule of it, or the crate's
/// root naming it fails, however it spells the name.
#[rstest]
#[case::through_use(
    DISPATCH,
    dispatch_with("use wire::Frame"),
    "goodfetch-engine/dispatch->wire"
)]
#[case::in_code(
    DISPATCH,
    dispatch_with("let _frame = wire::Frame::default()"),
    "goodfetch-engine/dispatch->wire"
)]
#[case::through_a_leading_colon(
    DISPATCH,
    dispatch_with("let _frame = ::wire::Frame::default()"),
    "goodfetch-engine/dispatch->wire"
)]
#[case::inside_a_macro(
    DISPATCH,
    dispatch_with("let _frame = vec![wire::Frame::default()]"),
    "goodfetch-engine/dispatch->wire"
)]
#[case::from_a_submodule(
    "crates/goodfetch-engine/src/dispatch/route.rs",
    "//! Routes.\n\npub(crate) fn route() -> u64 {\n    super::super::retry::retry() + wire::LIMIT\n}\n".to_owned(),
    "goodfetch-engine/dispatch->wire"
)]
#[case::from_the_root(
    ROOT,
    root_with("pub use wire::Frame;"),
    "goodfetch-engine/lib.rs->wire"
)]
fn naming_a_crate_outside_the_modules_it_lists_fails(
    #[case] file: &str,
    #[case] text: String,
    #[case] subject: &str,
) {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        modules_file_with_wire_crate("\"clock\"").as_bytes(),
    );
    workspace.write(CLOCK, clock_with("use wire::Frame;").as_bytes());
    workspace.write(file, text.as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("forbidden-crate", subject)]
    );
    assert_eq!(outcome.code, 1);
}

/// The modules the table lists, every module's `#[cfg(test)]` code, and
/// non-`src/` targets (`benches/`, `tests/`, `examples/`) name the crate
/// freely (#3959); a crate the table does not name is anyone's.
#[test]
fn naming_a_crate_from_the_modules_it_lists_or_from_tests_passes() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        modules_file_with_wire_crate("\"clock\"").as_bytes(),
    );
    workspace.write(CLOCK, clock_with("use wire::Frame;").as_bytes());
    workspace.write(
        DISPATCH,
        format!(
            "{}\n#[cfg(test)]\nmod tests {{\n    use wire::Frame;\n}}\n",
            dispatch_with("let _other = other_crate::Frame::default()")
        )
        .as_bytes(),
    );
    for exempt in [
        "crates/goodfetch-engine/benches/bench.rs",
        "crates/goodfetch-engine/tests/it.rs",
        "crates/goodfetch-engine/examples/demo.rs",
    ] {
        workspace.write(exempt, b"use wire::Frame;\nfn main() {}\n");
    }

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn crate_table_naming_no_module_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        modules_file_with_wire_crate("\"clock\", \"nowhere\"").as_bytes(),
    );
    workspace.write(CLOCK, clock_with("use wire::Frame;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unknown-module", "goodfetch-engine/nowhere")]
    );
    assert_eq!(outcome.code, 1);
}

const ROUTE: &str = "crates/goodfetch-engine/src/dispatch/route.rs";
const ROUTE_HOP: &str = "crates/goodfetch-engine/src/dispatch/route/hop.rs";
const ROUTE_TABLE: &str = "crates/goodfetch-engine/src/dispatch/route/table.rs";

/// The fixture with `dispatch`'s submodule `route` split into `hop` and
/// `table`, whose `[submodules."dispatch::route"]` table is `rules`;
/// `table`'s body is `body`, and `route` re-exports `hop`'s `Next`.
fn nested_submodules(rules: &str, body: &str) -> Workspace {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        format!(
            "[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n\n[submodules.\"dispatch::route\"]\n{rules}\n"
        )
        .as_bytes(),
    );
    workspace.write(
        ROUTE,
        b"//! Routes.\n\nmod hop;\nmod table;\n\npub(crate) use hop::Next;\n\npub(crate) fn route() -> u64 {\n    super::super::retry::retry() + table::rows()\n}\n",
    );
    workspace.write(
        ROUTE_HOP,
        b"//! Hops.\n\npub(crate) struct Next;\n\npub(super) fn hops() -> u64 {\n    1\n}\n",
    );
    workspace.write(
        ROUTE_TABLE,
        format!("//! Tables.\n\npub(super) fn rows() -> u64 {{\n    {body};\n    2\n}}\n")
            .as_bytes(),
    );
    workspace
}

/// A `[submodules."<module>::<submodule>"]` table holds a submodule's own
/// submodules to the same rules, however deep it sits.
#[test]
fn nested_submodule_import_the_table_allows_passes() {
    let workspace = nested_submodules("hop = []\ntable = [\"hop\"]", "super::hop::hops()");

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::through_super("super::hop::hops()")]
#[case::through_the_crate("crate::dispatch::route::hop::hops()")]
#[case::through_the_parents_re_export("let _next = super::Next")]
#[case::through_the_parents_re_export_from_the_crate("let _next = crate::dispatch::route::Next")]
fn nested_submodule_import_the_table_does_not_allow_fails(#[case] body: &str) {
    let workspace = nested_submodules("hop = []\ntable = []", body);

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch::route::table->hop"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn nested_submodule_reached_through_both_parent_and_root_exports_fails() {
    let workspace = nested_submodules("hop = []\ntable = []", "let _next = crate::Exit");
    workspace.edit(DISPATCH, "mod route;", "pub(crate) mod route;");
    workspace.write(
        ROOT,
        root_with("pub(crate) use dispatch::route::Next as Exit;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch::route::table->hop"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_module_without_its_own_table_can_re_export_a_checked_submodule() {
    let workspace = nested_submodules("hop = []\ntable = []", "let _next = crate::Exit");
    workspace.edit(
        DISPATCH,
        "mod route;",
        "mod route;\npub(crate) use route::Next;",
    );
    workspace.write(
        ROOT,
        root_with("pub(crate) use dispatch::Next as Exit;").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/dispatch::route::table->hop"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::a_submodule_the_module_lacks("dispatch::nowhere")]
#[case::a_module_the_crate_lacks("nowhere::route")]
fn nested_submodule_table_for_no_module_fails(#[case] key: &str) {
    let workspace = nested_submodules("hop = []\ntable = [\"hop\"]", "super::hop::hops()");
    workspace.write(
        MODULES_FILE,
        format!(
            "[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n\n[submodules.\"{key}\"]\nhop = []\n"
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unknown-module",
            &format!("goodfetch-engine/{key}")
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn forbidden_import_in_generated_module_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        ROOT,
        b"mod clock;\nmod dispatch;\nmod generated;\nmod retry;\n",
    );
    workspace.write(
        MODULES_FILE,
        b"[modules]\nclock = []\ngenerated = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n",
    );
    workspace.write(
        "crates/goodfetch-engine/src/generated.rs",
        b"pub mod handles;\n",
    );
    let mut handles = module_of(1005, "//! Generated.");
    handles.push_str("pub fn bad() { crate::dispatch::send(); }\n");
    workspace.write(
        "crates/goodfetch-engine/src/generated/handles.rs",
        handles.as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/generated->dispatch"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn bin_target_under_src_bin_is_checked_for_walled_crates_and_size() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        modules_file_with_wire_crate("\"clock\"").as_bytes(),
    );
    workspace.write(CLOCK, clock_with("use wire::Frame;").as_bytes());
    let mut tool = module_of(1001, "//!");
    tool.push_str("fn main() { let _ = wire::Frame::default(); }\n");
    workspace.write("crates/goodfetch-engine/src/bin/tool.rs", tool.as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("oversized-file", "crates/goodfetch-engine/src/bin/tool.rs"),
            finding("forbidden-crate", "goodfetch-engine/tool.rs->wire"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn inline_top_level_module_is_checked_for_imports_and_out_of_line_children() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        ROOT,
        b"//! A fixture engine crate.\n\nmod clock;\nmod dispatch;\nmod retry;\nmod helper {\n    mod leaf;\n    pub(crate) fn run() -> u64 {\n        crate::clock::now() + leaf::val()\n    }\n}\n\npub use clock::Tick;\npub use dispatch::dispatch;\n",
    );
    workspace.write(
        "crates/goodfetch-engine/src/helper/leaf.rs",
        b"//! Leaf.\n\npub(super) fn val() -> u64 {\n    crate::retry::retry()\n}\n",
    );
    workspace.write(
        MODULES_FILE,
        b"[modules]\nclock = []\nhelper = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("forbidden-import", "goodfetch-engine/helper->clock"),
            finding("forbidden-import", "goodfetch-engine/helper->retry"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn inline_submodule_is_checked_against_submodules_table() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        b"[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\ninline_sub = []\n",
    );
    workspace.write(
        RETRY,
        retry_with(
            "mod inline_sub {\n    pub(super) fn bad() -> u64 {\n        super::backoff::delay()\n    }\n}\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-import",
            "goodfetch-engine/retry::inline_sub->backoff"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn unused_import_edge_at_top_level_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        b"[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\", \"clock\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\n",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unused-import-edge",
            "goodfetch-engine/dispatch->clock"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn unused_import_edge_at_submodule_level_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(RETRY, retry_with("mod extra;\n").as_bytes());
    workspace.write(
        "crates/goodfetch-engine/src/retry/extra.rs",
        b"//! Extra.\n\npub(super) fn extra() -> u64 { 0 }\n",
    );
    workspace.write(
        MODULES_FILE,
        b"[modules]\nclock = []\nretry = [\"clock\"]\ndispatch = [\"retry\"]\n\n[submodules.retry]\nbackoff = [\"policy\"]\npolicy = []\nextra = [\"policy\"]\n",
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unused-import-edge",
            "goodfetch-engine/retry::extra->policy"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn stale_size_header_at_or_under_1000_lines_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        CLOCK,
        module_of(995, "//! Size: shrunk below 1,000 lines.").as_bytes(),
    );

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("stale-size-header", CLOCK)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn unused_crate_wall_entry_fails() {
    let workspace = Workspace::from_fixture("modules");
    workspace.write(
        MODULES_FILE,
        modules_file_with_wire_crate("\"clock\", \"retry\"").as_bytes(),
    );
    workspace.write(CLOCK, clock_with("use wire::Frame;").as_bytes());

    let outcome = workspace.xtask(&["modules"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unused-crate-wall", "goodfetch-engine/retry->wire")]
    );
    assert_eq!(outcome.code, 1);
}
