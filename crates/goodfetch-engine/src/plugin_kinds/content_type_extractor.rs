//! Content-type selection and verification for Extractor Plugins (ADRs 0033
//! and 0119; spec #4755, #4860).
//!
//! Resolves an installed, confined process Extractor Plugin for an exact MIME
//! essence (`type/subtype`), checking declared, absent, incompatible, and
//! conflicting type claims before any bytes are passed, and never substituting
//! a same-name unconfined SDK handler.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::convert::{
    CONVERT_FORMAT_UNSUPPORTED, ConvertFormatUnsupportedDetails, ConvertUnsupportedReason,
};
use goodfetch_protocol::plugin::extractor::EXTRACTOR;
use goodfetch_protocol::plugin::settings::PLUGINS;
use goodfetch_protocol::plugin::{PluginKindName, PluginManifest};

use super::extractor::unavailable;
use crate::call_error::CallError;
use crate::plugin_store::{Installed, PluginStore, StoreError};
use crate::settings::Resolved;
use crate::tasks::TaskOwner;

/// HTML MIME essence.
pub const HTML_CONTENT_TYPE: &str = "text/html";

/// XHTML MIME essence.
pub const XHTML_CONTENT_TYPE: &str = "application/xhtml+xml";

/// PDF MIME essence.
pub const PDF_CONTENT_TYPE: &str = "application/pdf";

/// Whether `essence` (lowercased `type/subtype`) is an HTML/XHTML document.
#[must_use]
pub fn is_html_content_type(essence: &str) -> bool {
    essence == HTML_CONTENT_TYPE || essence == XHTML_CONTENT_TYPE
}

/// Whether an Extractor Plugin's `manifest` handles HTML pages: either it
/// leaves `content_types` empty (legacy HTML main-content Extractor) or it
/// explicitly declares `text/html` / `application/xhtml+xml`.
#[must_use]
pub fn manifest_handles_html(manifest: &PluginManifest) -> bool {
    manifest.content_types.is_empty()
        || manifest.content_types.contains(HTML_CONTENT_TYPE)
        || manifest.content_types.contains(XHTML_CONTENT_TYPE)
}

/// Fast-path check (zero filesystem I/O, zero `F1.file_opens`): whether
/// `resolved` settings configure any entry under `plugins`.
#[must_use]
pub fn settings_has_configured_plugins(resolved: Option<&Resolved>) -> bool {
    resolved.is_some_and(|settings| {
        settings
            .value(&PLUGINS)
            .as_object()
            .is_some_and(|entries| !entries.is_empty())
    })
}

/// The local Plugin store and handler declarations available to one conversion or Run.
pub(crate) struct ContentTypeExtractors<'a> {
    pub(crate) owner: &'a TaskOwner,
    pub(crate) store: &'a PluginStore,
    pub(crate) sdk_handlers: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    pub(crate) settings: Option<&'a Resolved>,
}

impl ContentTypeExtractors<'_> {
    /// Selects and validates an installed process Extractor Plugin for `essence`
    /// (lowercased `type/subtype`).
    ///
    /// Never substitutes a same-name unconfined SDK handler from
    /// `sdk_handlers`:
    /// - When `explicit` is `Some(name)`: resolves `name` strictly from `store`
    ///   (bypassing `sdk_handlers`). If `name` is not installed as a process
    ///   Plugin but exists in `sdk_handlers` as an Extractor, refuses with
    ///   [`ConvertUnsupportedReason::ExtractorUnconfined`]. Otherwise verifies
    ///   that `manifest.content_types` is non-empty (`ExtractorTypeAbsent`) and
    ///   contains `essence` (`ExtractorTypeIncompatible`).
    /// - When `explicit` is `None`: returns `None` before dispatching blocking work
    ///   for built-ins without configured Plugins (zero `F1.file_opens` fast path
    ///   for all built-in HTML and document families). Otherwise scans installed
    ///   Extractor Plugins claiming `essence`, refusing conflicts
    ///   (`ExtractorConflict`) when 2+ Plugins claim `essence` or when a Plugin
    ///   conflicts with a built-in reader (`is_builtin`).
    ///
    /// # Errors
    ///
    /// `convert_format_unsupported` with [`ConvertUnsupportedReason::ExtractorTypeAbsent`],
    /// [`ConvertUnsupportedReason::ExtractorTypeIncompatible`],
    /// [`ConvertUnsupportedReason::ExtractorConflict`], or
    /// [`ConvertUnsupportedReason::ExtractorUnconfined`], or `extractor_unavailable`
    /// when an explicitly named Extractor is not installed.
    pub(crate) async fn select(
        &self,
        essence: &str,
        explicit: Option<&str>,
        is_builtin: bool,
    ) -> Result<Option<Installed>, CallError> {
        if is_builtin && explicit.is_none() && !settings_has_configured_plugins(self.settings) {
            return Ok(None);
        }
        let store = self.store.clone();
        let essence = essence.to_owned();
        if let Some(name) = explicit {
            let sdk_handler = self
                .sdk_handlers
                .and_then(|handlers| handlers.get(EXTRACTOR.name))
                .is_some_and(|names| names.contains(name.trim()));
            let name = name.to_owned();
            return self
                .owner
                .blocking(move || select_explicit(&store, &essence, &name, sdk_handler))
                .await
                .map(Some);
        }
        self.owner
            .blocking(move || select_implicit(&store, &essence, is_builtin))
            .await
    }
}

fn select_implicit(
    store: &PluginStore,
    essence: &str,
    is_builtin: bool,
) -> Result<Option<Installed>, CallError> {
    let installed = match store.installed_all() {
        Ok(all) => all,
        Err(error) => {
            tracing::warn!(%error, "could not list installed Extractor Plugins");
            return Ok(None);
        }
    };
    let mut matches: Vec<Installed> = installed
        .into_iter()
        .filter(|plugin| {
            plugin.manifest.kinds.contains(&PluginKindName::EXTRACT)
                && plugin.manifest.content_types.contains(essence)
        })
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => {
            let selected = matches.remove(0);
            if is_builtin {
                return Err(extractor_unsupported(
                    Some(essence),
                    ConvertUnsupportedReason::ExtractorConflict,
                    format!(
                        "Both the built-in reader and Extractor Plugin `{}` claim `{essence}`; pass `extractor` explicitly to choose one or remove the conflicting Plugin.",
                        selected.manifest.name
                    ),
                ));
            }
            Ok(Some(selected))
        }
        _ => {
            let names = matches
                .iter()
                .map(|plugin| plugin.manifest.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(extractor_unsupported(
                Some(essence),
                ConvertUnsupportedReason::ExtractorConflict,
                format!(
                    "Multiple Extractor Plugins claim `{essence}` ({names}); pass `extractor` explicitly to choose one or remove conflicting Plugins."
                ),
            ))
        }
    }
}

fn select_explicit(
    store: &PluginStore,
    essence: &str,
    name: &str,
    sdk_handler: bool,
) -> Result<Installed, CallError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(unavailable(name));
    }
    match store.resolve(trimmed, &PluginKindName::EXTRACT) {
        Ok(installed) => {
            verify_declared_content_type(&installed.manifest, essence)?;
            Ok(installed)
        }
        Err(StoreError::NotInstalled(_)) if sdk_handler => Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorUnconfined,
            format!(
                "`{trimmed}` is an unconfined SDK handler and cannot be substituted for a confined process Extractor Plugin for `{essence}`."
            ),
        )),
        Err(error) => {
            tracing::warn!(
                extractor = trimmed,
                content_type = essence,
                %error,
                "explicit content-type Extractor Plugin cannot be resolved"
            );
            Err(unavailable(trimmed))
        }
    }
}

/// Verifies that `manifest` explicitly declares `essence` in `content_types`.
///
/// # Errors
///
/// `convert_format_unsupported` with [`ConvertUnsupportedReason::ExtractorTypeAbsent`]
/// when `manifest.content_types` is empty, or
/// [`ConvertUnsupportedReason::ExtractorTypeIncompatible`] when `essence` is
/// not declared.
pub fn verify_declared_content_type(
    manifest: &PluginManifest,
    essence: &str,
) -> Result<(), CallError> {
    if manifest.content_types.is_empty() {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorTypeAbsent,
            format!(
                "Extractor Plugin `{}` declares no `content_types` in its manifest; declare `{essence}` in `content_types` to select it by content type.",
                manifest.name
            ),
        ));
    }
    if !manifest.content_types.contains(essence) {
        let declared = manifest
            .content_types
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorTypeIncompatible,
            format!(
                "Extractor Plugin `{}` declares `content_types` [{declared}], which does not include `{essence}`.",
                manifest.name
            ),
        ));
    }
    Ok(())
}

/// Constructs a `convert_format_unsupported` [`CallError`] for an Extractor
/// selection or confinement refusal.
#[must_use]
pub fn extractor_unsupported(
    content_type: Option<&str>,
    reason: ConvertUnsupportedReason,
    fix: String,
) -> CallError {
    CallError::new(
        &CONVERT_FORMAT_UNSUPPORTED,
        fix.clone(),
        &ConvertFormatUnsupportedDetails {
            content_type: content_type.map(str::to_owned),
            reason,
            fix,
        },
    )
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_methods,
        reason = "unit tests write temporary Plugin manifests into a tempdir"
    )]

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use super::*;
    use crate::settings::{Layers, Values, resolve};
    use crate::tasks::BlockingPolicy;

    fn configured() -> Resolved {
        let product = Product::Collie;
        let plugins = json!({ "plugins": { "custom-a": {} } });
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                plugins.as_object().unwrap(),
                product,
            )
            .unwrap(),
            ..Layers::default()
        };
        resolve(&layers, product, product).unwrap()
    }

    fn install_extractor(store_root: &std::path::Path, name: &str, content_types: &[&str]) {
        let bundle = store_root.join(name).join("1.0.0");
        std::fs::create_dir_all(&bundle).unwrap();
        let mut manifest = json!({
            "manifest_version": "0.1",
            "name": name,
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        });
        if !content_types.is_empty() {
            manifest["content_types"] = json!(content_types);
        }
        std::fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    }

    fn reason_of(error: &CallError) -> Option<String> {
        error
            .details()
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    #[test]
    fn declared_absent_incompatible_and_conflicting_type_claims() {
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let settings = configured();
            let dir = tempfile::tempdir().unwrap();
            let store = PluginStore::new(dir.path().to_path_buf());
            install_extractor(dir.path(), "no-types", &[]);
            install_extractor(dir.path(), "custom-a", &["application/x-custom"]);
            install_extractor(dir.path(), "other-only", &["application/x-other"]);
            let extractors = ContentTypeExtractors {
                owner: &owner,
                store: &store,
                sdk_handlers: None,
                settings: Some(&settings),
            };

            // Declared: matches implicitly and explicitly.
            let implicit = extractors
                .select("application/x-custom", None, false)
                .await
                .expect("declared plugin matches implicitly");
            assert!(matches!(
                implicit,
                Some(ref inst) if inst.manifest.name == "custom-a"
            ));
            let explicit = extractors
                .select("application/x-custom", Some("custom-a"), false)
                .await
                .expect("declared plugin matches explicitly");
            assert!(matches!(
                explicit,
                Some(ref inst) if inst.manifest.name == "custom-a"
            ));

            // Absent: empty `content_types` fails with `extractor_type_absent`.
            let absent = extractors
                .select("application/x-custom", Some("no-types"), false)
                .await
                .expect_err("absent content_types must be refused");
            assert_eq!(absent.code(), "convert_format_unsupported");
            assert_eq!(reason_of(&absent).as_deref(), Some("extractor_type_absent"));

            // Incompatible: different `content_types` fails with `extractor_type_incompatible`.
            let incompatible = extractors
                .select("application/x-custom", Some("other-only"), false)
                .await
                .expect_err("incompatible content_types must be refused");
            assert_eq!(incompatible.code(), "convert_format_unsupported");
            assert_eq!(
                reason_of(&incompatible).as_deref(),
                Some("extractor_type_incompatible")
            );

            // Conflicting (2 plugins claiming the same type): refused implicitly, resolved explicitly.
            install_extractor(dir.path(), "custom-b", &["application/x-custom"]);
            let conflict = extractors
                .select("application/x-custom", None, false)
                .await
                .expect_err("two plugins claiming same type must conflict");
            assert_eq!(conflict.code(), "convert_format_unsupported");
            assert_eq!(reason_of(&conflict).as_deref(), Some("extractor_conflict"));
            let disambiguated = extractors
                .select("application/x-custom", Some("custom-b"), false)
                .await
                .expect("explicit name resolves conflict");
            assert!(matches!(
                disambiguated,
                Some(ref inst) if inst.manifest.name == "custom-b"
            ));

            // Conflicting with built-in PDF converter when selected implicitly.
            install_extractor(dir.path(), "pdf-plugin", &[PDF_CONTENT_TYPE]);
            let builtin_conflict = extractors
                .select(PDF_CONTENT_TYPE, None, true)
                .await
                .expect_err("plugin claiming built-in PDF without explicit extractor conflicts");
            assert_eq!(builtin_conflict.code(), "convert_format_unsupported");
            assert_eq!(
                reason_of(&builtin_conflict).as_deref(),
                Some("extractor_conflict")
            );

            // Conflicting with any other built-in document family (e.g. DOCX) when selected implicitly.
            let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
            install_extractor(dir.path(), "docx-plugin", &[docx]);
            let docx_conflict = extractors
                .select(docx, None, true)
                .await
                .expect_err("plugin claiming built-in DOCX without explicit extractor conflicts");
            assert_eq!(docx_conflict.code(), "convert_format_unsupported");
            assert_eq!(
                reason_of(&docx_conflict).as_deref(),
                Some("extractor_conflict")
            );
            owner.stop().await;
        });
    }

    #[test]
    fn same_name_sdk_handler_is_never_substituted() {
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let dir = tempfile::tempdir().unwrap();
            let store = PluginStore::new(dir.path().to_path_buf());
            let sdk = BTreeMap::from([(
                EXTRACTOR.name.to_owned(),
                BTreeSet::from(["my-sdk-ext".to_owned(), "both-ext".to_owned()]),
            )]);
            install_extractor(dir.path(), "both-ext", &["application/x-custom"]);
            let extractors = ContentTypeExtractors {
                owner: &owner,
                store: &store,
                sdk_handlers: Some(&sdk),
                settings: None,
            };

            let refused = extractors
                .select("application/x-custom", Some("my-sdk-ext"), false)
                .await
                .expect_err("same-name SDK handler must be refused as unconfined");
            assert_eq!(refused.code(), "convert_format_unsupported");
            assert_eq!(reason_of(&refused).as_deref(), Some("extractor_unconfined"));

            // When a confined process Plugin has the same name, only the process Plugin resolves.
            let matched = extractors
                .select("application/x-custom", Some("both-ext"), false)
                .await
                .expect("installed process plugin resolves without SDK substitution");
            assert!(matches!(
                matched,
                Some(ref inst) if inst.manifest.name == "both-ext"
            ));
            owner.stop().await;
        });
    }

    fn select_builtin_html_with_claimant(
        settings: Option<&Resolved>,
    ) -> Result<Option<Installed>, CallError> {
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let dir = tempfile::tempdir().unwrap();
            // An installed claimant makes an unintended store scan visible as a conflict.
            install_extractor(dir.path(), "explicit-html", &[HTML_CONTENT_TYPE]);
            let store = PluginStore::new(dir.path().to_path_buf());
            let result = ContentTypeExtractors {
                owner: &owner,
                store: &store,
                sdk_handlers: None,
                settings,
            }
            .select(HTML_CONTENT_TYPE, None, true)
            .await;
            owner.stop().await;
            result
        })
    }

    #[test]
    fn builtin_html_skips_installed_claims_without_configured_plugins() {
        let skipped = select_builtin_html_with_claimant(None)
            .expect("built-in HTML skips installed claims without configured Plugins");
        assert!(skipped.is_none());
    }

    #[test]
    fn builtin_html_conflicts_with_a_configured_extractor_claim() {
        let conflict = select_builtin_html_with_claimant(Some(&configured()))
            .expect_err("configured Plugins enable checking installed claims");
        assert_eq!(conflict.code(), "convert_format_unsupported");
        assert_eq!(reason_of(&conflict).as_deref(), Some("extractor_conflict"));
    }

    #[test]
    fn zero_file_opens_fast_path_and_html_manifest_filter() {
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let missing_dir =
                std::path::PathBuf::from("/nonexistent/goodfetch-test-store-fast-path");
            let store = PluginStore::new(missing_dir);
            let extractors = ContentTypeExtractors {
                owner: &owner,
                store: &store,
                sdk_handlers: None,
                settings: None,
            };
            let skipped = extractors
                .select(HTML_CONTENT_TYPE, None, true)
                .await
                .expect("fast path skips store scan");
            assert!(skipped.is_none());

            let dir = tempfile::tempdir().unwrap();
            install_extractor(dir.path(), "legacy-html", &[]);
            install_extractor(dir.path(), "explicit-html", &[HTML_CONTENT_TYPE]);
            install_extractor(dir.path(), "custom-only", &["application/x-custom"]);
            let real_store = PluginStore::new(dir.path().to_path_buf());
            assert!(manifest_handles_html(
                &real_store
                    .resolve("legacy-html", &PluginKindName::EXTRACT)
                    .unwrap()
                    .manifest
            ));
            assert!(manifest_handles_html(
                &real_store
                    .resolve("explicit-html", &PluginKindName::EXTRACT)
                    .unwrap()
                    .manifest
            ));
            assert!(!manifest_handles_html(
                &real_store
                    .resolve("custom-only", &PluginKindName::EXTRACT)
                    .unwrap()
                    .manifest
            ));
            owner.stop().await;
        });
    }
}
