//! Plugin conformance suites embedded by both Products' executables (ADRs
//! 0033, 0057, 0087, 0094; issue 212).
//!
//! Scans `conformance/*/cases.toml` for Plugin suites (case lists declaring a
//! `kind` string and a `product` of `collie` or `foxhound`), compresses each
//! file with zstd, and emits:
//! - `crates/goodfetch-collie/generated/plugin-suites/<suite>.toml.zst` and
//!   `crates/goodfetch-collie/generated/plugin_suites.rs` (only suites whose
//!   `product` is `collie`, so Collie never embeds Foxhound-only suites);
//! - `crates/foxhound/goodfetch-foxhound/generated/plugin-suites/<suite>.toml.zst`
//!   and `crates/foxhound/goodfetch-foxhound/generated/plugin_suites.rs`
//!   (both Collie's and Foxhound's Plugin suites).
//!
//! A fixture workspace without `conformance/` produces no files, matching how
//! `deploy` handles workspaces without `packaging/deploy/`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::catalog::Product;
use serde::Deserialize;

use crate::products;

/// Where Collie's executable embeds its compressed Plugin conformance suites.
pub(super) const COLLIE_FOLDER: &str =
    concat!(products::collie_folder!(), "/generated/plugin-suites");
/// Where Foxhound's executable embeds its compressed Plugin conformance suites.
pub(super) const FOXHOUND_FOLDER: &str =
    concat!(products::foxhound_folder!(), "/generated/plugin-suites");

const COLLIE_LIST: &str = concat!(products::collie_folder!(), "/generated/plugin_suites.rs");
const FOXHOUND_LIST: &str = concat!(products::foxhound_folder!(), "/generated/plugin_suites.rs");

/// Zstd compression level used for embedded conformance suites: deterministic
/// and small (ADR 0057).
const ZSTD_LEVEL: i32 = 19;

/// Minimal header of a `conformance/<dir>/cases.toml` file to identify Plugin
/// suites (those with a `kind` field) and their owning Product.
#[derive(Deserialize)]
struct SuiteHeader {
    product: Option<Product>,
    kind: Option<String>,
}

struct CompressedSuite {
    folder: String,
    kind: String,
    product: Product,
    zst: Vec<u8>,
}

/// Folder holding the conformance suites embedded by `plugin_suites`.
pub(super) const CONFORMANCE_DIR: &str = "conformance";

/// File name of each suite's case table under [`CONFORMANCE_DIR`].
pub(super) const CASES_FILE: &str = "cases.toml";

pub(super) fn files(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let conformance_dir = root.join(CONFORMANCE_DIR);
    if !conformance_dir.is_dir() {
        return Ok(BTreeMap::new());
    }
    let mut entries: Vec<_> = std::fs::read_dir(&conformance_dir)
        .with_context(|| format!("reading {}", conformance_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("listing {}", conformance_dir.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);

    let mut suites = Vec::new();
    for entry in entries {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let cases_path = entry.path().join(CASES_FILE);
        if !cases_path.is_file() {
            continue;
        }
        let raw = std::fs::read(&cases_path)
            .with_context(|| format!("reading {}", cases_path.display()))?;
        let text = std::str::from_utf8(&raw)
            .with_context(|| format!("{} is not UTF-8", cases_path.display()))?;
        let header: SuiteHeader = toml::from_str(text)
            .with_context(|| format!("parsing header of {}", cases_path.display()))?;
        let Some(kind) = header.kind else {
            continue;
        };
        let Some(product) = header.product else {
            bail!(
                "Plugin conformance suite {} declares `kind = {kind:?}` without `product`",
                cases_path.display()
            );
        };
        let folder = entry
            .file_name()
            .into_string()
            .map_err(|name| anyhow::anyhow!("non-UTF-8 conformance folder {}", name.display()))?;
        let zst = zstd::stream::encode_all(raw.as_slice(), ZSTD_LEVEL)
            .with_context(|| format!("compressing {} with zstd", cases_path.display()))?;
        suites.push(CompressedSuite {
            folder,
            kind,
            product,
            zst,
        });
    }

    let mut out = BTreeMap::new();
    let collie_suites: Vec<&CompressedSuite> = suites
        .iter()
        .filter(|suite| suite.product == Product::Collie)
        .collect();
    let foxhound_suites: Vec<&CompressedSuite> = suites.iter().collect();

    emit_product(&mut out, COLLIE_FOLDER, COLLIE_LIST, &collie_suites);
    emit_product(&mut out, FOXHOUND_FOLDER, FOXHOUND_LIST, &foxhound_suites);
    Ok(out)
}

fn emit_product(
    out: &mut BTreeMap<String, Vec<u8>>,
    folder: &str,
    list_path: &str,
    suites: &[&CompressedSuite],
) {
    let mut rs = String::from(
        "// Generated by `xtask codegen` from `conformance/*/cases.toml`:\n\
         // zstd-compressed Plugin conformance suites embedded by the executable; never edit by hand.\n\
         PluginSuites::new(&[\n",
    );
    for suite in suites {
        let rel_zst = format!("plugin-suites/{}.toml.zst", suite.folder);
        out.insert(
            format!("{folder}/{}.toml.zst", suite.folder),
            suite.zst.clone(),
        );
        let product_expr = match suite.product {
            Product::Collie => "Product::Collie",
            Product::Foxhound => "Product::Foxhound",
        };
        rs.push_str("    EmbeddedPluginSuite {\n");
        let _ = writeln!(rs, "        kind: {:?},", suite.kind);
        let _ = writeln!(rs, "        product: {product_expr},");
        let _ = writeln!(rs, "        zstd_cases: include_bytes!({rel_zst:?}),");
        rs.push_str("    },\n");
    }
    rs.push_str("])\n");
    out.insert(list_path.to_owned(), rs.into_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collie_excludes_foxhound_only_suites_while_foxhound_embeds_both() {
        let dir = tempfile::tempdir().expect("tempdir");
        let collie_dir = dir.path().join("conformance/collie-kind");
        let foxhound_dir = dir.path().join("conformance/foxhound-kind");
        std::fs::create_dir_all(&collie_dir).expect("mkdir collie");
        std::fs::create_dir_all(&foxhound_dir).expect("mkdir foxhound");

        std::fs::write(
            collie_dir.join("cases.toml"),
            "product = \"collie\"\nkind = \"sample_store\"\n",
        )
        .expect("write collie suite");
        std::fs::write(
            foxhound_dir.join("cases.toml"),
            "product = \"foxhound\"\nkind = \"sink\"\n",
        )
        .expect("write foxhound suite");

        let generated = files(dir.path()).expect("generate plugin suites");

        assert!(generated.contains_key(&format!("{COLLIE_FOLDER}/collie-kind.toml.zst")));
        assert!(!generated.contains_key(&format!("{COLLIE_FOLDER}/foxhound-kind.toml.zst")));
        assert!(generated.contains_key(&format!("{FOXHOUND_FOLDER}/collie-kind.toml.zst")));
        assert!(generated.contains_key(&format!("{FOXHOUND_FOLDER}/foxhound-kind.toml.zst")));

        let collie_rs = std::str::from_utf8(generated.get(COLLIE_LIST).expect("collie rs"))
            .expect("utf8 collie rs");
        let foxhound_rs = std::str::from_utf8(generated.get(FOXHOUND_LIST).expect("foxhound rs"))
            .expect("utf8 foxhound rs");

        assert!(collie_rs.contains("kind: \"sample_store\""));
        assert!(!collie_rs.contains("kind: \"sink\""));
        assert!(!collie_rs.contains("foxhound-kind.toml.zst"));
        assert!(foxhound_rs.contains("kind: \"sample_store\""));
        assert!(foxhound_rs.contains("kind: \"sink\""));
    }
}
