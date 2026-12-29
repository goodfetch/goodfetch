//! Embedded Product documentation pages served as `goodfetch://docs/<page>`
//! MCP resources (ADRs 0070, 0097; issue 1371).
//!
//! Renders each page through [`goodfetch_protocol::docs_render::render_embedded_doc`]
//! so embedded MCP resources share the exact placeholder and marker rules of
//! `xtask docs-samples` and `xtask docs-site`.

use goodfetch_mcp::resources::EmbeddedDoc;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::docs_render::render_embedded_doc;

/// Product documentation pages embedded into the executable and served as
/// `goodfetch://docs/<page>` resources (ADRs 0070, 0097; issue 1371).
/// Filtered at runtime by YAML `products:` frontmatter and `{/* products: */}`
/// blocks so each Product serves every page that applies to it and none that
/// belongs exclusively to the other Product.
const EMBEDDED_DOC_PAGES: &[(&str, &str)] = &[
    ("cache.md", include_str!("../../../../../docs/cache.md")),
    ("effects.md", include_str!("../../../../../docs/effects.md")),
    ("index.md", include_str!("../../../../../docs/index.md")),
    ("install.md", include_str!("../../../../../docs/install.md")),
    (
        "lent-page-commands.md",
        include_str!("../../../../../docs/lent-page-commands.md"),
    ),
    (
        "live-view.md",
        include_str!("../../../../../docs/live-view.md"),
    ),
    (
        "mcp-frameworks.md",
        include_str!("../../../../../docs/mcp-frameworks.md"),
    ),
    (
        "operations.md",
        include_str!("../../../../../docs/operations.md"),
    ),
    ("recipes.md", include_str!("../../../../../docs/recipes.md")),
    (
        "release-notes-template.md",
        include_str!("../../../../../docs/release-notes-template.md"),
    ),
    ("runs.md", include_str!("../../../../../docs/runs.md")),
    (
        "start-a-project.md",
        include_str!("../../../../../docs/start-a-project.md"),
    ),
    ("testing.md", include_str!("../../../../../docs/testing.md")),
    (
        "throughput.md",
        include_str!("../../../../../docs/throughput.md"),
    ),
];

/// Returns all embedded documentation resources applicable to `product`.
pub(super) fn embedded_docs(product: Product) -> Vec<EmbeddedDoc> {
    EMBEDDED_DOC_PAGES
        .iter()
        .filter_map(|&(page, raw)| {
            let markdown = render_embedded_doc(raw, product)?;
            let title = markdown
                .lines()
                .find_map(|line| line.strip_prefix("# "))
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(page)
                .to_owned();
            Some(EmbeddedDoc {
                page: page.to_owned(),
                title,
                markdown,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_docs_render_cleanly_without_unrendered_placeholders_or_markers() {
        for product in Product::ALL {
            let docs = embedded_docs(product);
            assert!(
                !docs.is_empty(),
                "expected embedded docs for {}",
                product.name()
            );
            let runs = docs
                .iter()
                .find(|doc| doc.page == "runs.md")
                .expect("runs.md must be embedded for both Products");
            let expected_npm = match product {
                Product::Collie => "@goodfetch/collie",
                Product::Foxhound => "@goodfetch/foxhound",
            };
            let expected_import = match product {
                Product::Collie => "goodfetch_collie",
                Product::Foxhound => "goodfetch_foxhound",
            };
            assert!(
                runs.markdown.contains(expected_npm),
                "runs.md for {} must substitute {{{{npm}}}} to `{expected_npm}`",
                product.name()
            );
            assert!(
                runs.markdown.contains(expected_import),
                "runs.md for {} must substitute {{{{import}}}} to `{expected_import}`",
                product.name()
            );
            for doc in &docs {
                assert!(
                    !doc.markdown.contains("{{"),
                    "unrendered placeholder `{{{{` in goodfetch://docs/{} for {}",
                    doc.page,
                    product.name()
                );
                assert!(
                    !doc.markdown.contains("{/*") && !doc.markdown.contains("*/}"),
                    "unrendered JSX marker in goodfetch://docs/{} for {}",
                    doc.page,
                    product.name()
                );
            }
        }
    }
}
