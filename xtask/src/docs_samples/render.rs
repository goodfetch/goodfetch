//! Each Product's rendering of a docs page, as the docs generator writes it
//! before the build (ADR 0097), and a package README's, which is its
//! Product's as written.
//!
//! Delegates marker parsing, Product filtering, and nine-placeholder
//! substitution to [`goodfetch_protocol::docs_render`] so `xtask docs-samples`,
//! `xtask docs-site`, and the embedded MCP docs share one canonical renderer.
//!
//! A rendered line keeps its line in the source, so every finding and
//! manifest entry names the line a writer edits.

use goodfetch_protocol::catalog::Product as ProtocolProduct;
use goodfetch_protocol::docs_render;
use serde::Deserialize;

use crate::check::Finding;
use crate::products::Product;

/// The finding kind of a page the rendering cannot read.
pub(super) const MALFORMED: &str = "docs-samples";

/// One Product's rendering of a page or README.
pub(crate) struct Rendering {
    pub(crate) product: Product,
    pub(crate) lines: Vec<Line>,
}

/// One line of a rendering.
pub(crate) struct Line {
    pub(crate) text: String,
    /// Its line in the source, from 1.
    pub(crate) source: usize,
    /// The Products whose renderings carry it, Collie first.
    pub(super) carriers: Vec<Product>,
    /// The Product the part it sits in is marked as naming.
    pub(crate) names: Option<Product>,
}

#[derive(Deserialize)]
struct FrontMatter {
    #[serde(default)]
    products: Option<Vec<Product>>,
}

const fn to_protocol(product: Product) -> ProtocolProduct {
    match product {
        Product::Collie => ProtocolProduct::Collie,
        Product::Foxhound => ProtocolProduct::Foxhound,
    }
}

const fn from_protocol(product: ProtocolProduct) -> Product {
    match product {
        ProtocolProduct::Collie => Product::Collie,
        ProtocolProduct::Foxhound => Product::Foxhound,
    }
}

/// A README as written: its package's Product's alone.
pub(super) fn readme(product: Product, text: &str) -> Rendering {
    let lines = text
        .lines()
        .enumerate()
        .map(|(index, text)| Line {
            text: text.to_owned(),
            source: index + 1,
            carriers: vec![product],
            names: None,
        })
        .collect();
    Rendering { product, lines }
}

/// Each Product's rendering of the page at `page`, Collie's first, or what
/// keeps it from rendering.
pub(crate) fn page(page: &str, text: &str) -> Result<Vec<Rendering>, Vec<Finding>> {
    let source: Vec<&str> = text.lines().collect();
    let (page_products, body_start) = front_matter(page, &source)?;
    let protocol_products: Vec<ProtocolProduct> =
        page_products.iter().copied().map(to_protocol).collect();
    let renderings =
        docs_render::render_body(&source, body_start, &protocol_products).map_err(|issues| {
            issues
                .into_iter()
                .map(|issue| {
                    Finding::new(MALFORMED, format!("{page}:{}", issue.line), issue.message)
                })
                .collect::<Vec<_>>()
        })?;
    Ok(renderings
        .into_iter()
        .map(|rendering| Rendering {
            product: from_protocol(rendering.product),
            lines: rendering
                .lines
                .into_iter()
                .map(|line| Line {
                    text: line.text,
                    source: line.source,
                    carriers: line.carriers.into_iter().map(from_protocol).collect(),
                    names: line.names.map(from_protocol),
                })
                .collect(),
        })
        .collect())
}

/// The Products the page's front matter lists, Collie first, and the index
/// of the first line after it.
fn front_matter(page: &str, source: &[&str]) -> Result<(Vec<Product>, usize), Vec<Finding>> {
    let malformed = |message: String| vec![Finding::new(MALFORMED, format!("{page}:1"), message)];
    let Some((body_start, yaml_lines)) =
        docs_render::split_front_matter(source).map_err(|issue| malformed(issue.message))?
    else {
        return Ok((Product::ALL.to_vec(), 0));
    };
    let yaml = yaml_lines.join("\n");
    let products = if yaml.trim().is_empty() {
        None
    } else {
        serde_saphyr::from_str::<FrontMatter>(&yaml)
            .map_err(|error| malformed(format!("reading the front matter: {error}")))?
            .products
    };
    let products = match products {
        None => Product::ALL.to_vec(),
        Some(listed) if listed.is_empty() => {
            return Err(malformed("`products` lists no Product".to_owned()));
        }
        Some(listed) => Product::ALL
            .into_iter()
            .filter(|product| listed.contains(product))
            .collect(),
    };
    Ok((products, body_start))
}

/// `text` with each name marker written as `product`'s name.
pub(crate) fn with_names(text: &str, product: Product) -> String {
    docs_render::substitute_names(text, to_protocol(product))
}
