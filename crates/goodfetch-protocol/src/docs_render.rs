//! Canonical Product documentation renderer (ADRs 0090, 0097): resolves all
//! nine Product name placeholders (`{{product}}`, `{{product_full}}`,
//! `{{executable}}`, `{{npm}}`, `{{import}}`, `{{connection}}`,
//! `{{engine_path_variable}}`, `{{installer}}`, `{{image}}`), YAML frontmatter
//! `products:` filtering, and `{/* products: ... */}` / `{/* names: ... */}`
//! markers.
//!
//! Shared by `xtask docs-samples`, `xtask docs-site`, and the embedded
//! `goodfetch://docs/*` MCP resources so every surface renders identical
//! Product documentation with zero template drift.

use crate::catalog::Product;

/// One Product's canonical names on every documentation surface (ADR 0090).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProductNames {
    /// Bare Product name (`"Collie"` / `"Foxhound"`).
    pub product: &'static str,
    /// First-mention brand name (`"Goodfetch Collie"` / `"Goodfetch Foxhound"`).
    pub product_full: &'static str,
    /// Executable, PyPI, crates.io, Homebrew, skill, and MCP server name.
    pub executable: &'static str,
    /// npm package name.
    pub npm: &'static str,
    /// Python and Rust import identifier.
    pub import: &'static str,
    /// SDK Connection type name.
    pub connection: &'static str,
    /// Environment variable naming the engine executable.
    pub engine_path_variable: &'static str,
    /// Installer base URL without `.sh` or `.ps1`.
    pub installer: &'static str,
    /// OCI container image repository.
    pub image: &'static str,
}

const COLLIE_NAMES: ProductNames = ProductNames {
    product: "Collie",
    product_full: "Goodfetch Collie",
    executable: "goodfetch-collie",
    npm: "@goodfetch/collie",
    import: "goodfetch_collie",
    connection: "Collie",
    engine_path_variable: "GOODFETCH_COLLIE_ENGINE_PATH",
    installer: "https://goodfetch.dev/install/collie",
    image: "ghcr.io/goodfetch/collie",
};

const FOXHOUND_NAMES: ProductNames = ProductNames {
    product: "Foxhound",
    product_full: "Goodfetch Foxhound",
    executable: "goodfetch-foxhound",
    npm: "@goodfetch/foxhound",
    import: "goodfetch_foxhound",
    connection: "Foxhound",
    engine_path_variable: "GOODFETCH_FOXHOUND_ENGINE_PATH",
    installer: "https://goodfetch.dev/install/foxhound",
    image: "ghcr.io/goodfetch/foxhound",
};

impl ProductNames {
    /// Returns the canonical names for `product`.
    #[must_use]
    pub const fn of(product: Product) -> &'static Self {
        match product {
            Product::Collie => &COLLIE_NAMES,
            Product::Foxhound => &FOXHOUND_NAMES,
        }
    }

    /// Returns all nine `(marker, value)` pairs corresponding to `{{<marker>}}`.
    #[must_use]
    pub const fn by_marker(&self) -> [(&'static str, &'static str); 9] {
        [
            ("product", self.product),
            ("product_full", self.product_full),
            ("executable", self.executable),
            ("npm", self.npm),
            ("import", self.import),
            ("connection", self.connection),
            ("engine_path_variable", self.engine_path_variable),
            ("installer", self.installer),
            ("image", self.image),
        ]
    }
}

/// Replaces all nine `{{<marker>}}` placeholders in `text` with `product`'s
/// canonical names (ADR 0090).
#[must_use]
pub fn substitute_names(text: &str, product: Product) -> String {
    ProductNames::of(product)
        .by_marker()
        .into_iter()
        .fold(text.to_owned(), |acc, (marker, name)| {
            acc.replace(&format!("{{{{{marker}}}}}"), name)
        })
}

/// One rendered documentation line retaining its 1-based source line number
/// and Product/names scope metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedLine {
    /// Rendered line text.
    pub text: String,
    /// 1-based line number in the source document.
    pub source: usize,
    /// Products whose renderings include this line, Collie first.
    pub carriers: Vec<Product>,
    /// Product named by an enclosing `{/* names: <product> */}` block, if any.
    pub names: Option<Product>,
}

/// One Product's rendered lines for a documentation page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocRendering {
    /// Product this rendering was produced for.
    pub product: Product,
    /// Rendered body lines in source order.
    pub lines: Vec<RenderedLine>,
}

/// A malformed frontmatter or marker error located at a 1-based source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocRenderIssue {
    /// 1-based source line number.
    pub line: usize,
    /// Human-readable error detail.
    pub message: String,
}

/// Splits optional leading YAML frontmatter (`---` ... `---`) from `source`.
///
/// Returns `Ok(None)` when `source` has no leading frontmatter fence, or
/// `Ok(Some((body_start, yaml_lines)))` where `body_start` is the 0-based index
/// of the first body line after the closing `---` fence.
///
/// # Errors
///
/// Returns a [`DocRenderIssue`] at line 1 if an opening `---` fence has no
/// matching closing `---` fence.
pub fn split_front_matter<'a>(
    source: &'a [&'a str],
) -> Result<Option<(usize, &'a [&'a str])>, DocRenderIssue> {
    if source.first() != Some(&"---") {
        return Ok(None);
    }
    let Some(end) = source.iter().skip(1).position(|line| *line == "---") else {
        return Err(DocRenderIssue {
            line: 1,
            message: "the front matter is never closed".to_owned(),
        });
    };
    Ok(Some((end + 2, &source[1..=end])))
}

/// Renders the body lines starting at `body_start` for each Product in
/// `page_products`, interpreting `{/* products: ... */}`, `{/* end products */}`,
/// `{/* names: ... */}`, and `{/* end names */}` markers and substituting all
/// nine Product placeholders outside `{/* names: ... */}` blocks.
///
/// # Errors
///
/// Returns every malformed, nested, unmatched, or unclosed marker found in the
/// body with its 1-based source line number.
pub fn render_body(
    source: &[&str],
    body_start: usize,
    page_products: &[Product],
) -> Result<Vec<DocRendering>, Vec<DocRenderIssue>> {
    let mut issues = Vec::new();
    let mut products: Option<Open<Vec<Product>>> = None;
    let mut names: Option<Open<Product>> = None;
    let mut lines = Vec::new();

    for (index, text) in source.iter().enumerate().skip(body_start) {
        let number = index + 1;
        let malformed = |message: &str| DocRenderIssue {
            line: number,
            message: message.to_owned(),
        };
        match parse_marker(text) {
            Some(Err(message)) => issues.push(malformed(&message)),
            Some(Ok(Marker::Products(value))) => {
                if products.is_some() {
                    issues.push(malformed("a products part opens inside another"));
                }
                products = Some(Open {
                    value,
                    line: number,
                });
            }
            Some(Ok(Marker::EndProducts)) => {
                if products.take().is_none() {
                    issues.push(malformed("`end products` closes no products part"));
                }
            }
            Some(Ok(Marker::Names(value))) => {
                if names.is_some() {
                    issues.push(malformed("a names part opens inside another"));
                }
                names = Some(Open {
                    value,
                    line: number,
                });
            }
            Some(Ok(Marker::EndNames)) => {
                if names.take().is_none() {
                    issues.push(malformed("`end names` closes no names part"));
                }
            }
            None => lines.push(RenderedLine {
                text: (*text).to_owned(),
                source: number,
                carriers: page_products
                    .iter()
                    .copied()
                    .filter(|product| {
                        products
                            .as_ref()
                            .is_none_or(|part| part.value.contains(product))
                    })
                    .collect(),
                names: names.as_ref().map(|part| part.value),
            }),
        }
    }

    for line in [products.map(|part| part.line), names.map(|part| part.line)]
        .into_iter()
        .flatten()
    {
        issues.push(DocRenderIssue {
            line,
            message: "the part this marker opens is never closed".to_owned(),
        });
    }

    if !issues.is_empty() {
        return Err(issues);
    }

    Ok(page_products
        .iter()
        .map(|&product| DocRendering {
            product,
            lines: lines
                .iter()
                .filter(|line| line.carriers.contains(&product))
                .map(|line| RenderedLine {
                    text: match line.names {
                        Some(_) => line.text.clone(),
                        None => substitute_names(&line.text, product),
                    },
                    source: line.source,
                    carriers: line.carriers.clone(),
                    names: line.names,
                })
                .collect(),
        })
        .collect())
}

/// Renders an embedded Markdown documentation page for `product` (served as a
/// `goodfetch://docs/<page>` MCP resource).
///
/// Returns `None` when the page's YAML frontmatter `products:` list excludes
/// `product` or when the page's frontmatter/markers are malformed. Expands all
/// nine Product placeholders, evaluates `{/* products: ... */}` and
/// `{/* names: ... */}` blocks, and replaces build-time site directives
/// (`{/* deploy: <target> */}`, `{/* release-sizes */}`) with clean Markdown
/// guidance so zero raw template or JSX markers leak to MCP clients.
#[must_use]
pub fn render_embedded_doc(raw: &str, product: Product) -> Option<String> {
    let source: Vec<&str> = raw.lines().collect();
    let front_matter = split_front_matter(&source).ok()?;
    let (body_start, frontmatter_lines) = match front_matter {
        Some((body_start, yaml_lines)) => {
            if let Some(listed) = front_matter_products(yaml_lines)
                && !listed.contains(&product)
            {
                return None;
            }
            (body_start, &source[..body_start])
        }
        None => (0, &[][..]),
    };

    let mut renderings = render_body(&source, body_start, &[product]).ok()?;
    let rendering = renderings.pop()?;

    let mut out = Vec::with_capacity(frontmatter_lines.len() + rendering.lines.len());
    for line in frontmatter_lines {
        out.push(substitute_names(line, product));
    }
    for line in rendering.lines {
        out.push(render_embedded_site_directive(&line.text, product));
    }

    let mut rendered = out.join("\n");
    if raw.ends_with('\n') {
        rendered.push('\n');
    }
    Some(rendered)
}

/// Fallback prose for `{/* release-sizes */}` when served outside a release
/// docs-site build (ADR 0097).
const RELEASE_SIZES_EMBEDDED_NOTE: &str = "Measured download sizes are populated from the \
    release's artifacts at build time (ADR 0097); no size ceiling is quoted here.";

fn render_embedded_site_directive(line: &str, product: Product) -> String {
    let Some(comment) = line
        .trim()
        .strip_prefix("{/*")
        .and_then(|rest| rest.strip_suffix("*/}"))
        .map(str::trim)
    else {
        return line.to_owned();
    };
    if comment == "release-sizes" {
        return RELEASE_SIZES_EMBEDDED_NOTE.to_owned();
    }
    if let Some((kind, target)) = comment.split_once(':')
        && kind.trim() == "deploy"
    {
        let target = target.trim();
        return format!(
            "Run `{} init --deploy {target}` to render the `{target}` deployment files.",
            product.executable_name()
        );
    }
    line.to_owned()
}

fn front_matter_products(yaml_lines: &[&str]) -> Option<Vec<Product>> {
    let mut iter = yaml_lines.iter().copied().peekable();
    while let Some(line) = iter.next() {
        let Some(rest) = line.trim_start().strip_prefix("products:") else {
            continue;
        };
        let rest = rest.trim();
        let mut parsed = Vec::new();
        if rest.is_empty() {
            while let Some(&next) = iter.peek() {
                let trimmed = next.trim();
                let Some(item) = trimmed.strip_prefix('-') else {
                    break;
                };
                iter.next();
                if let Some(product) = product_named(item.trim()) {
                    parsed.push(product);
                }
            }
        } else {
            let inner = rest.trim_start_matches('[').trim_end_matches(']');
            for word in inner.split(',') {
                if let Some(product) = product_named(word.trim()) {
                    parsed.push(product);
                }
            }
        }
        return (!parsed.is_empty()).then_some(parsed);
    }
    None
}

fn product_named(word: &str) -> Option<Product> {
    let clean = word.trim_matches(['"', '\'']);
    match clean {
        "collie" => Some(Product::Collie),
        "foxhound" => Some(Product::Foxhound),
        _ => None,
    }
}

struct Open<T> {
    value: T,
    line: usize,
}

enum Marker {
    Products(Vec<Product>),
    EndProducts,
    Names(Product),
    EndNames,
}

fn parse_marker(line: &str) -> Option<Result<Marker, String>> {
    let comment = line.trim().strip_prefix("{/*")?.strip_suffix("*/}")?.trim();
    match comment {
        "end products" => return Some(Ok(Marker::EndProducts)),
        "end names" => return Some(Ok(Marker::EndNames)),
        _ => {}
    }
    let (kind, value) = comment.split_once(':')?;
    let kind = kind.trim();
    if !matches!(kind, "products" | "names") {
        return None;
    }
    let products = value
        .split(',')
        .map(|word| {
            let trimmed = word.trim();
            product_named(trimmed).ok_or_else(|| format!("`{trimmed}` is no Product"))
        })
        .collect::<Result<Vec<_>, _>>();
    match kind {
        "products" => Some(products.map(Marker::Products)),
        "names" => Some(products.and_then(|products| match products[..] {
            [product] => Ok(Marker::Names(product)),
            _ => Err("a names part names one Product".to_owned()),
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_all_nine_product_placeholders() {
        let template = concat!(
            "{{product}}|{{product_full}}|{{executable}}|{{npm}}|{{import}}|",
            "{{connection}}|{{engine_path_variable}}|{{installer}}|{{image}}"
        );
        assert_eq!(
            substitute_names(template, Product::Collie),
            "Collie|Goodfetch Collie|goodfetch-collie|@goodfetch/collie|goodfetch_collie|\
             Collie|GOODFETCH_COLLIE_ENGINE_PATH|https://goodfetch.dev/install/collie|\
             ghcr.io/goodfetch/collie"
        );
        assert_eq!(
            substitute_names(template, Product::Foxhound),
            "Foxhound|Goodfetch Foxhound|goodfetch-foxhound|@goodfetch/foxhound|goodfetch_foxhound|\
             Foxhound|GOODFETCH_FOXHOUND_ENGINE_PATH|https://goodfetch.dev/install/foxhound|\
             ghcr.io/goodfetch/foxhound"
        );
    }

    #[test]
    fn render_body_handles_products_and_names_markers() {
        let doc = "\
---
products: [collie, foxhound]
---
shared {{npm}}
{/* products: foxhound */}
crawl {{import}}
{/* end products */}
{/* names: foxhound */}
literal {{npm}} stays verbatim
{/* end names */}
";
        let lines: Vec<&str> = doc.lines().collect();
        let (body_start, _) = split_front_matter(&lines).unwrap().unwrap();
        let rendered = render_body(&lines, body_start, &Product::ALL).unwrap();
        assert_eq!(rendered.len(), 2);

        let collie_texts: Vec<&str> = rendered[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            collie_texts,
            vec!["shared @goodfetch/collie", "literal {{npm}} stays verbatim"]
        );

        let foxhound_texts: Vec<&str> = rendered[1].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            foxhound_texts,
            vec![
                "shared @goodfetch/foxhound",
                "crawl goodfetch_foxhound",
                "literal {{npm}} stays verbatim"
            ]
        );
    }

    #[test]
    fn render_embedded_doc_filters_products_and_replaces_site_directives() {
        let doc = "\
---
title: Operations
products: [collie]
---
# Operations
import {{npm}};
{/* deploy: compose */}
{/* release-sizes */}
";
        assert!(render_embedded_doc(doc, Product::Foxhound).is_none());
        let collie = render_embedded_doc(doc, Product::Collie).unwrap();
        assert!(collie.contains("import @goodfetch/collie;"));
        assert!(collie.contains("goodfetch-collie init --deploy compose"));
        assert!(collie.contains("ADR 0097"));
        assert!(!collie.contains("{{"));
        assert!(!collie.contains("{/*"));
    }
}
