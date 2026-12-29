//! Handle members for the SDK manifests and reference pages (ADR 0099).
//! The manifest check reads the committed bundle and projection. The docs
//! renderer uses the linked catalog and the generators' own declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use goodfetch_protocol::catalog::Product;
use serde_json::Value;

use super::{
    PROTOCOL_GENERATED, emit, emitter, handles,
    layer::{Layer, Operation, input_name},
    naming, projection, python, rust, typescript,
};
use crate::tree;

/// Members of async handles as the generators declare them. A sub-object is
/// the receiver of its methods. Both Products use Collie's handles.
#[derive(Clone, Default)]
pub(crate) struct SdkSignatures {
    pub(crate) typescript: String,
    pub(crate) python: String,
    pub(crate) rust: String,
}

impl SdkSignatures {
    fn push(&mut self, receiver: &str, ts: &str, py: &str, rs: &str) {
        let separator = if self.typescript.is_empty() {
            ""
        } else {
            "\n\n"
        };
        let _ = write!(self.typescript, "{separator}// {receiver}\n{ts}");
        let _ = write!(self.python, "{separator}# Async{receiver}\n{py}");
        let _ = write!(self.rust, "{separator}// {receiver}\n{rs}");
    }

    /// Connection and Run import the result directly. The generated handle
    /// qualifies it through the module that defines the models (ADR 0083).
    fn handwritten_settings(operation: &Operation) -> Self {
        let ts = typescript::explain_declaration(&operation.result.0);
        let py = python::explain_declaration(&operation.result.0);
        let rs = rust::explain_declaration(operation);
        let mut scopes = Self::default();
        scopes.push("Connection", &ts, &py, &rs);
        scopes.push("Run", &format!("async {ts}"), &py, &format!("pub {rs}"));
        scopes
    }
}

/// Handle declarations and the models Foxhound imports from the client
/// package. The same layer partitions names for SDK generation.
pub(crate) struct SdkReference {
    pub(crate) handles: BTreeMap<String, SdkSignatures>,
    pub(crate) foxhound_imports: BTreeSet<String>,
}

pub(crate) fn sdk_signatures() -> Result<SdkReference> {
    let emitted = emit::emit();
    let collie = projection::project(&emitted.catalog, &emitted.bundle, Product::Collie)?;
    let layer = Layer::new(&emitted.bundle, &collie, &Value::Null, Product::Collie, "")?;
    let handles = handles::handles(&layer)?;
    // The reference pages use the linked catalog. Resolve its Rust types
    // in the same crate even when the pages belong to another workspace.
    let mut declarations = rust::declarations(Path::new(emitter::BUILT_FROM), &layer, &handles)?;
    let mut signatures = handles
        .iter()
        .filter_map(|handle| handle.explains)
        .map(|op| (op.name.clone(), SdkSignatures::handwritten_settings(op)))
        .collect::<BTreeMap<_, _>>();
    let mut record = |name: &str, receiver: &str, ts: String, py: String| -> Result<()> {
        let rs = declarations
            .remove(name)
            .with_context(|| format!("no Rust declaration of {name}"))?;
        signatures
            .entry(name.to_owned())
            .or_default()
            .push(receiver, &ts, &py, &rs);
        Ok(())
    };
    for handle in handles {
        let class = naming::pascal(handle.namespace);
        let receivers = std::iter::once((class.clone(), &handle.members)).chain(
            handle
                .sub_objects
                .iter()
                .map(|sub| (format!("{class}{}", naming::pascal(sub.name)), &sub.members)),
        );
        for (receiver, members) in receivers {
            for member in members {
                record(
                    &member.operation.name,
                    &receiver,
                    typescript::member(member, &handle.id)?.declaration,
                    python::member_declaration(&layer, member, &handle.id)?,
                )?;
            }
        }
        if let Some(explain) = handle.explains {
            record(
                &explain.name,
                &class,
                typescript::explain_member(explain, &handle.id).declaration,
                python::explain_handle_declaration(explain, &handle.id),
            )?;
        }
        if let Some(reads) = &handle.reads {
            for read in &reads.members {
                record(
                    &read.operation.name,
                    &class,
                    typescript::read_declaration(read, &reads.opened),
                    python::read_declaration(&layer, read)?,
                )?;
            }
        }
        for listener in handle.listener.iter().chain(&handle.published_listener) {
            record(
                &listener.operation.name,
                &class,
                typescript::listener_declaration(&class),
                python::listener_declaration(&layer, listener)?,
            )?;
        }
        if let Some(open) = &handle.open_listener {
            record(
                &open.operation.name,
                &class,
                typescript::open_listener_declaration(open),
                python::open_listener_declaration(&layer, open)?,
            )?;
        }
    }
    let foxhound = projection::project(&emitted.catalog, &emitted.bundle, Product::Foxhound)?;
    let layer = Layer::new(&emitted.bundle, &collie, &foxhound, Product::Foxhound, "")?;
    Ok(SdkReference {
        handles: signatures,
        foxhound_imports: layer.collie_types,
    })
}

/// A member a generator writes on a handle.
pub(crate) struct HandleMember {
    /// The handle's type, such as `Run`.
    pub(crate) receiver: String,
    /// The catalog entry it serves, such as `run.abort`.
    pub(crate) entry: String,
    /// Its `snake_case` words, such as `wait_for_url`.
    pub(crate) words: String,
}

fn read_json(path: &Path) -> Result<Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// The committed bundle and Collie's projection, which Collie's layer is
/// built from: it reads neither Foxhound's projection nor the version.
fn collie_inputs(root: &Path) -> Result<(Value, Value)> {
    Ok((
        read_json(&root.join(tree::BUNDLE))?,
        read_json(
            &root
                .join(PROTOCOL_GENERATED)
                .join(input_name(Product::Collie)),
        )?,
    ))
}

/// The entries some member every language's generator writes on Collie's
/// handles serves: each member, a sub-object's included, each read and each
/// `on` listener. Foxhound's operations add none yet: its generators write
/// no handle.
pub(crate) fn handle_entries(root: &Path) -> Result<BTreeSet<String>> {
    let (bundle, collie) = collie_inputs(root)?;
    let layer = Layer::new(&bundle, &collie, &Value::Null, Product::Collie, "")?;
    let mut entries = BTreeSet::new();
    for handle in handles::handles(&layer)? {
        let members = handle
            .members
            .iter()
            .chain(handle.sub_objects.iter().flat_map(|held| &held.members))
            .map(|member| member.operation);
        let reads = handle.reads().iter().map(|read| read.operation);
        let listeners = handle
            .listener
            .iter()
            .chain(&handle.published_listener)
            .map(|listener| listener.operation)
            .chain(
                handle
                    .open_listener
                    .iter()
                    .map(|listener| listener.operation),
            );
        entries.extend(
            members
                .chain(reads)
                .chain(listeners)
                .chain(handle.explains)
                .map(|operation| operation.name.clone()),
        );
    }
    Ok(entries)
}

/// The members every language's generator writes on Collie's handles, which
/// each Product's SDK hands out (ADR 0095). Foxhound's operations add none
/// yet: its generators write no handle.
pub(crate) fn handle_members(root: &Path) -> Result<Vec<HandleMember>> {
    let (bundle, collie) = collie_inputs(root)?;
    let layer = Layer::new(&bundle, &collie, &Value::Null, Product::Collie, "")?;
    let mut members = Vec::new();
    for handle in handles::handles(&layer)? {
        let receiver = naming::pascal(handle.namespace);
        let written = handle
            .members
            .iter()
            .map(|member| (member.operation, member.name))
            .chain(
                handle
                    .reads()
                    .iter()
                    .map(|read| (read.operation, read.name)),
            )
            .chain(
                handle
                    .explains
                    .iter()
                    .map(|operation| (*operation, "explain_settings")),
            );
        for (operation, name) in written {
            members.push(HandleMember {
                receiver: receiver.clone(),
                entry: operation.name.clone(),
                words: name.to_owned(),
            });
        }
    }
    Ok(members)
}
