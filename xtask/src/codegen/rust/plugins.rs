//! Generated Rust SDK handler call types, `ConnectOptions` builder macros,
//! stream openers and dispatch specs for each Plugin kind in the catalog
//! (ADRs 0033, 0081, 0104 and 0109).

use std::fmt::Write as _;

use super::index::Index;
use crate::codegen::EXPERIMENTAL;
use crate::codegen::layer::{PluginKind, PluginKindShape, Stability};
use crate::codegen::naming::pascal;

struct SingleMethodKind {
    name: String,
    description: String,
    call_name: String,
    builder_fn: String,
    stream_fn: String,
    stability: Stability,
}

fn experimental_doc_line(indent: &str, stability: Stability) -> String {
    if stability == Stability::Experimental {
        format!("{indent}///\n{indent}/// {EXPERIMENTAL}\n")
    } else {
        String::new()
    }
}

/// Generates `crates/goodfetch-collie-client/src/generated/plugins.rs`.
///
/// When `index` is `Some`, each Plugin method's params and result schema names
/// are resolved to their public paths in `goodfetch_protocol`; when a type is
/// absent from `index` (such as a synthetic catalog in a generator test), it
/// falls back to `::serde_json::Value`.
pub(crate) fn module(header: &str, index: Option<&Index>, plugin_kinds: &[PluginKind]) -> String {
    let mut text = String::from(header);
    text.push_str("\n//! Generated SDK handler call types, `ConnectOptions` builder macros and stream openers (ADR 0104).\n\n");
    text.push_str(
        "/// Generated dispatch metadata for one Plugin kind's SDK handler calls (ADR 0104).\n#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct PluginKindSpec {\n    /// The Plugin kind's wire name (e.g. `extract`, `proxy`).\n    pub kind: &'static str,\n    /// The JSON-RPC wire method the engine sends (e.g. `extract.content`).\n    pub wire_method: &'static str,\n    /// The `<kind>_handler_failed` Error code for non-`GoodfetchError` failures.\n    pub handler_failed_code: &'static str,\n    /// The unreachable Error code for unanswered dropped calls or missing handlers.\n    pub unavailable_code: &'static str,\n    /// The single setting key that chooses this kind, when one does.\n    pub chosen_by: Option<&'static str>,\n}\n\n/// Generated metadata table for every Plugin kind in this Product's catalog.\npub const PLUGIN_KIND_SPECS: &[PluginKindSpec] = &[\n",
    );
    for kind in plugin_kinds {
        if let PluginKindShape::Single(method) = kind.shape() {
            let wire_method = format!("{}.{}", kind.name, method.name);
            let chosen_by = match &kind.chosen_by {
                Some(key) => format!("Some({key:?})"),
                None => "None".to_owned(),
            };
            let _ = writeln!(
                text,
                "    PluginKindSpec {{ kind: {:?}, wire_method: {wire_method:?}, handler_failed_code: {:?}, unavailable_code: {:?}, chosen_by: {chosen_by} }},",
                kind.name,
                kind.handler_failed_code(),
                kind.unavailable_code(),
            );
        }
    }
    text.push_str("];\n");

    let mut single_method_kinds = Vec::new();
    for kind in plugin_kinds {
        let PluginKindShape::Single(method) = kind.shape() else {
            continue;
        };
        let stem = pascal(&kind.name);
        let call_name = format!("{stem}Call");
        let params_ty = resolve_type(index, &method.params.0);
        let result_ty = resolve_type(index, &method.result.0);
        let handler_failed_code = kind.handler_failed_code();
        let builder_fn = kind.builder_snake();
        let stream_fn = kind.stream_snake();

        let exp_top = experimental_doc_line("", kind.stability);
        let exp_member = experimental_doc_line("    ", kind.stability);
        let _ = write!(
            text,
            "\n/// One incoming `{kind_name}` SDK handler call (`{kind_name}.{method_name}`).\n///\n/// Dropping this call unanswered fails it with `{unavail}` (ADR 0104).\n/// Implements `Send + 'static` and is intentionally not `Clone`.\n{exp_top}#[derive(Debug)]\npub struct {call_name} {{\n    inner: crate::HandlerCall,\n    request: {params_ty},\n}}\n\nimpl {call_name} {{\n    pub(crate) fn from_raw(raw: crate::HandlerCall) -> Result<Self, crate::Error> {{\n        let request: {params_ty} = ::serde_json::from_value(raw.params().clone()).map_err(crate::Error::shape)?;\n        Ok(Self {{ inner: raw, request }})\n    }}\n\n    /// The decoded request payload sent by the engine.\n{exp_member}    #[must_use]\n    pub fn request(&self) -> &{params_ty} {{\n        &self.request\n    }}\n\n    /// Sends the handler's answer back to the engine.\n{exp_member}    ///\n    /// # Errors\n    ///\n    /// `closed` once the Connection has ended or the call was already cancelled.\n    pub fn answer(self, result: {result_ty}) -> Result<(), crate::Error> {{\n        self.inner.answer_typed(result)\n    }}\n",
            kind_name = kind.name,
            method_name = method.name,
            unavail = kind.unavailable_code(),
        );
        if kind.name == "notification" {
            let _ = write!(
                text,
                "\n    /// Marks this Notification event as delivered (ADR 0027 and 0104).\n{exp_member}    ///\n    /// # Errors\n    ///\n    /// `closed` once the Connection has ended or the call was already cancelled.\n    pub fn delivered(self) -> Result<(), crate::Error> {{\n        self.answer(::goodfetch_protocol::plugin::notification::NotificationSendResult {{ delivered: true }})\n    }}\n",
            );
        }
        let _ = write!(
            text,
            "\n    /// Fails this call with `error`: a `goodfetch_collie_client::Error` keeps its\n    /// Error code; any other `BoxError` raises `{handler_failed_code}` carrying the\n    /// handler's name, error type and message (ADRs 0104 and 0109).\n{exp_member}    ///\n    /// # Errors\n    ///\n    /// `closed` once the Connection has ended.\n    pub fn fail(self, error: crate::BoxError) -> Result<(), crate::Error> {{\n        self.inner.fail_kind_error({kind_name:?}, {handler_failed_code:?}, error)\n    }}\n\n    /// Resolves once the engine cancels this call with `$/cancel`.\n{exp_member}    ///\n    /// # Cancel safety\n    ///\n    /// Dropping the future stops waiting without altering the call's\n    /// cancellation state.\n    pub async fn cancelled(&self) {{\n        self.inner.cancelled().await;\n    }}\n\n    /// Whether the engine has cancelled this call.\n{exp_member}    #[must_use]\n    pub fn is_cancelled(&self) -> bool {{\n        self.inner.is_cancelled()\n    }}\n\n    /// The tracing span parented to the incoming request's W3C Trace context (ADR 0132).\n{exp_member}    #[must_use]\n    pub fn span(&self) -> ::tracing::Span {{\n        self.inner.span()\n    }}\n}}\n",
            kind_name = kind.name,
        );

        single_method_kinds.push(SingleMethodKind {
            name: kind.name.clone(),
            description: kind.description.clone(),
            call_name,
            builder_fn,
            stream_fn,
            stability: kind.stability,
        });
    }

    push_streams_and_macros(&mut text, &single_method_kinds);
    text
}

fn push_streams_and_macros(text: &mut String, single_method_kinds: &[SingleMethodKind]) {
    if !single_method_kinds.is_empty() {
        text.push_str("\nimpl crate::ClientConnection {\n");
        for kind in single_method_kinds {
            let SingleMethodKind {
                name: kind_name,
                description,
                call_name,
                stream_fn,
                stability,
                ..
            } = kind;
            let exp = experimental_doc_line("    ", *stability);
            let _ = write!(
                text,
                "    /// Opens the single-reader stream of `{kind_name}` SDK handler calls for `name`.\n    ///\n    /// {description}\n{exp}    ///\n    /// # Errors\n    ///\n    /// `closed` once the Connection has ended, and `setting_invalid` when `name`\n    /// was not declared in `ConnectOptions` or another stream is already open.\n    pub fn {stream_fn}(&self, name: &str) -> Result<crate::EventStream<{call_name}>, crate::Error> {{\n        self.open_typed_handler_stream({kind_name:?}, name, {call_name}::from_raw)\n    }}\n\n",
            );
        }
        text.push_str("}\n");

        text.push_str("\n/// Generates blocking `<kind>_requests(name)` methods on `ClientConnection`.\n#[doc(hidden)]\n#[macro_export]\nmacro_rules! impl_blocking_client_plugin_streams {\n    ($ty:ty, $iter:ident) => {\n        impl $ty {\n");
        for kind in single_method_kinds {
            let SingleMethodKind {
                name: kind_name,
                description,
                call_name,
                stream_fn,
                stability,
                ..
            } = kind;
            let exp = experimental_doc_line("            ", *stability);
            let _ = write!(
                text,
                "            /// Blocking iterator of `{kind_name}` SDK handler calls for `name`.\n            ///\n            /// {description}\n{exp}            ///\n            /// # Errors\n            ///\n            /// As [`$crate::ClientConnection::{stream_fn}`].\n            pub fn {stream_fn}(&self, name: &str) -> Result<$iter<$crate::plugins::{call_name}>, $crate::Error> {{\n                Ok(self.iter(self.0.{stream_fn}(name)?))\n            }}\n\n",
            );
        }
        text.push_str("        }\n    };\n}\n");
    }

    // Exported macros so Product crates (`goodfetch-collie`, `goodfetch-foxhound`)
    // inherit every generated ConnectOptions builder and Connection stream method
    // automatically on regeneration.
    text.push_str(
        "\n/// Generates one `ConnectOptions` builder method per Plugin kind in the catalog.\n#[macro_export]\nmacro_rules! impl_connect_options_plugin_builders {\n    ($ty:ty) => {\n        impl $ty {\n",
    );
    for kind in single_method_kinds {
        let SingleMethodKind {
            name: kind_name,
            description,
            builder_fn,
            stability,
            ..
        } = kind;
        let exp = experimental_doc_line("            ", *stability);
        let _ = write!(
            text,
            "            /// Declares a `{kind_name}` SDK handler named `name` on this connection (ADR 0104).\n            ///\n            /// {description}\n{exp}            #[must_use]\n            pub fn {builder_fn}(mut self, name: impl Into<String>) -> Self {{\n                self.register_handler({kind_name:?}, name.into());\n                self\n            }}\n",
        );
    }
    text.push_str("        }\n    };\n}\n");

    text.push_str(
        "\n/// Generates one `<kind>_requests(name)` stream method per Plugin kind on an async Product connection.\n#[macro_export]\nmacro_rules! impl_collie_plugin_streams {\n    ($ty:ty) => {\n        impl $ty {\n",
    );
    for kind in single_method_kinds {
        let SingleMethodKind {
            name: kind_name,
            description,
            call_name,
            stream_fn,
            stability,
            ..
        } = kind;
        let exp = experimental_doc_line("            ", *stability);
        let _ = write!(
            text,
            "            /// Opens the single-reader stream of `{kind_name}` SDK handler calls for `name` (ADR 0104).\n            ///\n            /// {description}\n{exp}            ///\n            /// # Errors\n            ///\n            /// `closed` once the connection has ended, and `setting_invalid` when `name`\n            /// was not declared on `ConnectOptions` or another stream is already open.\n            pub fn {stream_fn}(&self, name: &str) -> Result<$crate::EventStream<$crate::plugins::{call_name}>, $crate::Error> {{\n                self.linked.connection().{stream_fn}(name)\n            }}\n",
        );
    }
    text.push_str("        }\n    };\n}\n");

    text.push_str(
        "\n/// Generates one `<kind>_requests(name)` blocking iterator method per Plugin kind on a blocking Product connection.\n#[macro_export]\nmacro_rules! impl_blocking_collie_plugin_streams {\n    ($ty:ty, $iter:ident) => {\n        impl $ty {\n",
    );
    for kind in single_method_kinds {
        let SingleMethodKind {
            name: kind_name,
            description,
            call_name,
            stream_fn,
            stability,
            ..
        } = kind;
        let exp = experimental_doc_line("            ", *stability);
        let _ = write!(
            text,
            "            /// Opens the blocking iterator of `{kind_name}` SDK handler calls for `name` (ADR 0104).\n            ///\n            /// {description}\n{exp}            ///\n            /// # Errors\n            ///\n            /// As [`$crate::ClientConnection::{stream_fn}`].\n            pub fn {stream_fn}(&self, name: &str) -> Result<$iter<$crate::plugins::{call_name}>, $crate::Error> {{\n                self.connection.{stream_fn}(name)\n            }}\n",
        );
    }
    text.push_str("        }\n    };\n}\n");
}

fn resolve_type(index: Option<&Index>, schema_name: &str) -> String {
    index
        .and_then(|idx| idx.type_path(schema_name).ok())
        .unwrap_or_else(|| "::serde_json::Value".to_owned())
}
