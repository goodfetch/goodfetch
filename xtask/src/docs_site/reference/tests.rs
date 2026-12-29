use rstest::rstest;

use super::*;

fn file_text<'a>(reference: &'a ProductReference, path: &str) -> &'a str {
    reference
        .files
        .iter()
        .find_map(|(name, text)| (name == path).then_some(text.as_str()))
        .unwrap_or_else(|| panic!("missing generated reference file {path}"))
}

fn surfaces_section(page: &str) -> &str {
    page.split_once("## Surfaces\n")
        .and_then(|(_, rest)| rest.split_once("\n## "))
        .map_or_else(
            || panic!("missing Surfaces section:\n{page}"),
            |(section, _)| section,
        )
}

fn assert_unreached_operation(product: Product, operation: &str, slug: &str, id_param: &str) {
    let mut reference = crate::codegen::sdk_signatures().unwrap();
    assert!(
        reference.handles.remove(operation).is_some(),
        "expected `{operation}` in generated handles before removal"
    );

    let generated = generate(product, &reference);
    let key = product.key();

    let unreached = file_text(
        &generated,
        &format!("{key}/reference/operations/{slug}.mdx"),
    );
    let unreached_surfaces = surfaces_section(unreached);
    assert!(
        unreached.contains(&format!("| `{id_param}` |")),
        "{key} {operation}"
    );
    assert!(
        !unreached_surfaces.contains("<Tabs"),
        "{key} {operation}: {unreached_surfaces}"
    );
    assert!(
        unreached_surfaces.contains("The SDKs do not generate a handle member for this operation."),
        "{key} {operation}: {unreached_surfaces}"
    );
    assert!(
        !unreached_surfaces.contains("person"),
        "{key} {operation}: {unreached_surfaces}"
    );

    let pause = file_text(
        &generated,
        &format!("{key}/reference/operations/page-pause-answer.mdx"),
    );
    let pause_surfaces = surfaces_section(pause);
    assert!(!pause_surfaces.contains("<Tabs"), "{key} {pause_surfaces}");
    assert!(
        pause_surfaces.to_ascii_lowercase().contains("person"),
        "{key} {pause_surfaces}"
    );
    assert!(
        !pause_surfaces.contains("Kennel") && !pause_surfaces.contains("CLI prompt"),
        "{key} {pause_surfaces}"
    );

    let ts_index = file_text(&generated, &format!("{key}/api/typescript/index.md"));
    let py_index = file_text(&generated, &format!("{key}/api/python/index.md"));
    let heading = format!("## [`{operation}`]");
    assert!(!ts_index.contains(&heading), "{key} typescript {operation}");
    assert!(!py_index.contains(&heading), "{key} python {operation}");
    assert!(
        !ts_index.contains("## [`page.pause_answer`]"),
        "{key} typescript page.pause_answer"
    );
    assert!(
        !py_index.contains("## [`page.pause_answer`]"),
        "{key} python page.pause_answer"
    );
}

/// When a `Read` or `Event` operation lacks a generated SDK handle, its
/// operation page distinguishes that unreached state from `Reach::PersonOnly`
/// and both SDK API indexes omit it.
///
/// Covers: `story:1-42`, `story:1-47`
#[rstest]
#[case::collie(Product::Collie)]
#[case::foxhound(Product::Foxhound)]
fn operations_without_sdk_handles_distinguish_person_only_from_unreached(#[case] product: Product) {
    assert_unreached_operation(
        product,
        "cdp_session.on",
        "cdp-session-on",
        "cdp_session_id",
    );
    assert_unreached_operation(product, "run.started_as", "run-started-as", "run_id");
}
