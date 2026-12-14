//! What one SDK package generates (ADR 0095): the typed entries of its
//! Product's own projection, the types they define and the types they take
//! from Collie's client package, read once from the projections' JSON so
//! each language's generator works on parsed values.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use goodfetch_protocol::catalog::{Product, ProtocolVersion, Reach};
use goodfetch_protocol::jsonrpc::{META, RequestMeta};
use schemars::JsonSchema as _;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::compat;

mod lifted_fields;
mod shared_values;

/// The generators' input file name for `product`'s layer.
pub(super) fn input_name(product: Product) -> &'static str {
    match product {
        Product::Collie => "collie.json",
        Product::Foxhound => "foxhound.json",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stability {
    Stable,
    Experimental,
}

/// The shape an operation takes on every surface (ADR 0099), the catalog's
/// `OperationKind`, from which each generator applies its one form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    RoundTrip,
    Query,
    Read,
    Opener,
    Sequence,
    Followed,
    Waiter,
    Event,
}

/// What calling an operation does (ADR 0011), the catalog's
/// `OperationClass`: after a reconnect, an SDK sends a call in flight
/// again only when it is a read or an idempotent write (ADR 0079).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Class {
    Read,
    IdempotentWrite,
    Effect,
}

impl Class {
    /// Its `snake_case` name, as the catalog writes it.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::IdempotentWrite => "idempotent_write",
            Self::Effect => "effect",
        }
    }
}

/// An entry's deprecation as the catalog file holds it: the protocol
/// crate's own type, so its one text (ADR 0099) is rendered by the
/// function the CLI renders it with.
pub(super) type Deprecation = goodfetch_protocol::catalog::Deprecation<String>;

/// A reference to a type of the bundle, `{"$ref": "#/$defs/<name>"}`.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "Reference")]
pub(super) struct TypeName(pub(super) String);

#[derive(Deserialize)]
struct Reference {
    #[serde(rename = "$ref")]
    reference: String,
}

impl TryFrom<Reference> for TypeName {
    type Error = String;

    fn try_from(value: Reference) -> Result<Self, Self::Error> {
        value
            .reference
            .strip_prefix("#/$defs/")
            .map(|name| Self(name.to_owned()))
            .ok_or_else(|| format!("`{}` is no type of the bundle", value.reference))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Operation {
    pub(super) name: String,
    pub(super) product: Product,
    pub(super) description: String,
    pub(super) class: Class,
    pub(super) kind: Kind,
    pub(super) params: TypeName,
    pub(super) result: TypeName,
    pub(super) cancellable: bool,
    pub(super) stability: Stability,
    pub(super) deprecated: Option<Deprecation>,
    /// Which surfaces offer it; absent from a catalog that marks none.
    #[serde(default)]
    reach: Option<String>,
}

impl Operation {
    /// Whether an SDK offers it: not a person's answer, which only a
    /// person's surface, such as the CLI's interactive prompt, gives (ADR
    /// 0041).
    fn offered(&self) -> bool {
        self.reach.as_deref() != Some(Reach::PersonOnly.as_str())
    }

    /// Whether calling it sends the engine a message: every kind but a
    /// read, which its handle answers from the answer that opened it (issue
    /// 2798), so no operations class has a method for it.
    pub(super) fn sends(&self) -> bool {
        self.kind != Kind::Read
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Event {
    pub(super) name: String,
    pub(super) product: Product,
    pub(super) description: String,
    pub(super) payload: TypeName,
    pub(super) stability: Stability,
    pub(super) deprecated: Option<Deprecation>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ErrorGroup {
    pub(super) name: String,
    pub(super) description: String,
    /// The JSON-RPC error code the wire carries for the group's codes.
    pub(super) json_rpc_class: i64,
    /// The CLI's exit code for the group's codes without a row of their own:
    /// the group's row of ADR 0069's table, which the projection lists as
    /// `exit_codes`; `None` when it lists none, as the codegen fixture's.
    #[serde(skip)]
    pub(super) exit_code: Option<u8>,
}

/// A failure of the protocol itself: the JSON-RPC code JSON-RPC 2.0
/// predefines that it takes, and the group an SDK raises it in (ADR 0079).
#[derive(Debug, Deserialize)]
struct ProtocolFailure {
    json_rpc_code: i64,
    group: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ErrorCode {
    pub(super) name: String,
    pub(super) product: Product,
    pub(super) description: String,
    pub(super) group: String,
    pub(super) retryable: bool,
    /// The code's own row of ADR 0069's exit-code table, when it has one.
    #[serde(default)]
    pub(super) exit_code: Option<u8>,
    /// The type its class reads its details as, when the SDKs read them
    /// typed (ADR 0079); otherwise they stay a map.
    #[serde(default)]
    pub(super) details: Option<TypeName>,
}

/// What a code's details name as `retry_after`, which its class reads as
/// its own field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetryAfter {
    /// The time a site's `Retry-After` asks for (ADRs 0092 and 0118).
    PointInTime,
    /// How long a Model provider asks to wait, in milliseconds (ADR 0101).
    Duration,
}

impl ErrorCode {
    /// What the code's details name as `retry_after`, if anything its class
    /// reads.
    pub(super) fn retry_after(&self) -> Option<RetryAfter> {
        use goodfetch_protocol::error_details::{RETRY_AFTER_DURATION, RETRY_AFTER_POINT_IN_TIME};
        let lists = |codes: &[goodfetch_protocol::error_code::ErrorCode]| {
            codes.iter().any(|code| code.as_str() == self.name)
        };
        if lists(RETRY_AFTER_POINT_IN_TIME) {
            Some(RetryAfter::PointInTime)
        } else if lists(RETRY_AFTER_DURATION) {
            Some(RetryAfter::Duration)
        } else {
            None
        }
    }

    /// The type its own class reads its details as. A code named like its
    /// group has no class of its own: it is raised as its group's class,
    /// which every code the SDK does not know falls back to, so its details
    /// stay a map there, though their type is generated.
    pub(super) fn class_details(&self) -> Option<&TypeName> {
        self.details.as_ref().filter(|_| self.name != self.group)
    }
}

/// A request the engine sends a program's handler, such as
/// `crawl_request.handle`: only the types it takes, which the layer defines.
#[derive(Clone, Debug, Deserialize)]
struct HandlerRequest {
    product: Product,
    params: TypeName,
    result: TypeName,
    #[serde(default = "default_stable")]
    stability: Stability,
}

fn default_stable() -> Stability {
    Stability::Stable
}

/// What a kind of Run adds to an entry every Run's answer shares, such as a
/// crawl's parts of `run.progress` (ADR 0102): only the type it takes,
/// which its Product's layer defines.
#[derive(Clone, Debug, Deserialize)]
struct KindPart {
    #[serde(default)]
    name: String,
    product: Product,
    #[serde(rename = "type")]
    part: TypeName,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct PluginMethod {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) params: TypeName,
    pub(super) result: TypeName,
}

/// Whether a Plugin kind exposes a single handler method or a multi-method interface.
pub(super) enum PluginKindShape<'a> {
    Single(&'a PluginMethod),
    Multi(&'a [PluginMethod]),
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct PluginKind {
    pub(super) name: String,
    pub(super) product: Product,
    pub(super) description: String,
    methods: Vec<PluginMethod>,
    #[serde(default)]
    pub(super) chosen_by: Option<String>,
    #[serde(default)]
    pub(super) sdk_option: Option<String>,
    #[serde(default)]
    pub(super) sdk_builder: Option<String>,
    #[serde(default)]
    pub(super) sdk_stream: Option<String>,
    #[serde(default)]
    pub(super) handler_failed: Option<String>,
    #[serde(default)]
    pub(super) unavailable: Option<String>,
    pub(super) stability: Stability,
}

impl PluginKind {
    /// Whether this Plugin kind exposes a single handler method or a multi-method interface.
    pub(super) fn shape(&self) -> PluginKindShape<'_> {
        match self.methods.as_slice() {
            [method] => PluginKindShape::Single(method),
            methods => PluginKindShape::Multi(methods),
        }
    }

    /// Every schema type name referenced as a parameter or result by this kind's methods.
    pub(super) fn type_names(&self) -> impl Iterator<Item = &TypeName> {
        self.methods
            .iter()
            .flat_map(|method| [&method.params, &method.result])
    }
    /// The `snake_case` `connect()` option name for this kind (e.g.
    /// `browser_backends`, `extractors`, or `<name>s` by default).
    pub(super) fn option_snake(&self) -> String {
        self.sdk_option
            .clone()
            .unwrap_or_else(|| format!("{}s", self.name))
    }

    /// The `snake_case` Rust `ConnectOptions` builder method name for this
    /// kind (e.g. `browser_backend`, `extractor`, or `<name>` by default).
    pub(super) fn builder_snake(&self) -> String {
        self.sdk_builder
            .clone()
            .unwrap_or_else(|| self.name.clone())
    }

    /// The `snake_case` Rust stream method name for this kind (e.g.
    /// `secret_provider_requests` or `<name>_requests` by default).
    pub(super) fn stream_snake(&self) -> String {
        self.sdk_stream
            .clone()
            .unwrap_or_else(|| format!("{}_requests", self.name))
    }

    /// The Error code raised when an SDK handler of this kind fails with a
    /// non-`GoodfetchError`.
    pub(super) fn handler_failed_code(&self) -> String {
        self.handler_failed
            .clone()
            .unwrap_or_else(|| format!("{}_handler_failed", self.name))
    }

    /// The Error code raised when an SDK handler call of this kind is dropped
    /// unanswered or has no registered handler.
    pub(super) fn unavailable_code(&self) -> String {
        self.unavailable
            .clone()
            .unwrap_or_else(|| format!("{}_unavailable", self.name))
    }
}

#[derive(Debug, Deserialize)]
struct SharedTypeValue {
    name: String,
    product: Product,
    #[serde(rename = "type")]
    shared_type: String,
    description: String,
}

/// A type both Products share (ADR 0095), as one package spells it: the
/// values its Product adds, which an SDK keeps open to a value it does not
/// know (ADR 0079).
#[derive(Debug)]
pub(super) struct SharedType {
    /// Its `snake_case` name, such as `block_cause`.
    pub(super) name: String,
    /// Whether Collie's client package spells it too, so that this layer's
    /// values add to Collie's.
    pub(super) extends_collie: bool,
    /// The values this layer adds, by name, each with its description.
    pub(super) values: Vec<(String, String)>,
}

/// The shared types of `values`, each with the values `own` keeps, by name.
fn shared_types(
    values: &[SharedTypeValue],
    own: impl Fn(Product) -> bool,
    extends_collie: impl Fn(&str) -> bool,
) -> Vec<SharedType> {
    let mut types: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
    for value in values.iter().filter(|value| own(value.product)) {
        types
            .entry(value.shared_type.as_str())
            .or_default()
            .push((value.name.clone(), value.description.clone()));
    }
    types
        .into_iter()
        .map(|(name, mut values)| {
            values.sort();
            SharedType {
                name: name.to_owned(),
                extends_collie: extends_collie(name),
                values,
            }
        })
        .collect()
}

/// The sections of a projection that the SDK layers read; any other section
/// is no SDK's (metrics, for instance).
#[derive(Deserialize)]
struct Projection {
    protocol_version: ProtocolVersion,
    operations: Vec<Operation>,
    events: Vec<Event>,
    error_groups: Vec<ErrorGroup>,
    error_codes: Vec<ErrorCode>,
    /// Absent from the codegen fixture's.
    #[serde(default)]
    protocol_failures: Vec<ProtocolFailure>,
    /// ADR 0069's exit-code table; absent from the codegen fixture's.
    #[serde(default)]
    exit_codes: Vec<ExitCodeRow>,
    plugin_kinds: Vec<PluginKind>,
    /// Absent from a catalog that defines no handler request.
    #[serde(default)]
    handler_requests: Vec<HandlerRequest>,
    /// Absent from a catalog that defines no kind part.
    #[serde(default)]
    kind_parts: Vec<KindPart>,
    /// Absent from a catalog that defines no shared type.
    #[serde(default)]
    shared_type_values: Vec<SharedTypeValue>,
    /// Absent from a catalog that defines no setting.
    #[serde(default)]
    settings: Vec<Setting>,
    #[serde(rename = "$defs")]
    definitions: Map<String, Value>,
}

/// A setting of the projection's settings section: the SDK layers read its
/// default, and type each scope's `settings` option with those a program's
/// code sets (ADR 0083).
#[derive(Clone, Deserialize)]
pub(super) struct Setting {
    /// Its key, a dotted `snake_case` path.
    pub(super) name: String,
    /// What it shapes.
    #[serde(default)]
    pub(super) description: String,
    /// The JSON Schema of its values.
    #[serde(default)]
    pub(super) value: Value,
    /// Its value when no layer sets it, `null` for a setting with none.
    #[serde(default)]
    pub(super) default: Value,
    /// Whether `null` clears it.
    #[serde(default)]
    pub(super) clearable: bool,
    /// The scopes whose own `settings` set it, outermost first: none for a
    /// setting only configuration or an Operator policy sets.
    #[serde(default)]
    pub(super) scopes: Vec<String>,
    /// Its deprecation, if any, which each SDK warns of once per process
    /// when a program sets it (ADR 0099).
    #[serde(default)]
    pub(super) deprecated: Option<Deprecation>,
}

/// Each setting's default, by name.
fn setting_defaults(settings: &[Setting]) -> BTreeMap<String, Value> {
    settings
        .iter()
        .map(|setting| (setting.name.clone(), setting.default.clone()))
        .collect()
}

/// A row of ADR 0069's exit-code table: an outcome's, a group's or an Error
/// code's exit code, by its name.
#[derive(Deserialize)]
struct ExitCodeRow {
    name: String,
    code: u8,
}

/// The group of each JSON-RPC code `failures` take: one group per code,
/// since an SDK reads no more than the code when a reply carries no Error
/// code.
fn protocol_failure_groups(failures: &[ProtocolFailure]) -> Result<BTreeMap<i64, String>> {
    let mut groups = BTreeMap::new();
    for failure in failures {
        let group = groups
            .entry(failure.json_rpc_code)
            .or_insert_with(|| failure.group.clone());
        anyhow::ensure!(
            *group == failure.group,
            "the protocol failures of code {} fall in two groups, `{group}` and `{}`",
            failure.json_rpc_code,
            failure.group
        );
    }
    Ok(groups)
}

/// One SDK package's layer.
pub(super) struct Layer {
    pub(super) product: Product,
    /// The protocol version the catalog speaks.
    pub(super) protocol_version: ProtocolVersion,
    /// The Product version the workspace carries, which the client package's
    /// `hello` names.
    pub(super) product_version: String,
    pub(super) operations: Vec<Operation>,
    pub(super) events: Vec<Event>,
    /// The seven groups, generated once, in Collie's client package.
    pub(super) error_groups: Vec<ErrorGroup>,
    /// The group of each JSON-RPC code a protocol failure takes, generated
    /// once, in Collie's client package, beside the groups.
    pub(super) protocol_failure_groups: BTreeMap<i64, String>,
    pub(super) error_codes: Vec<ErrorCode>,
    pub(super) plugin_kinds: Vec<PluginKind>,
    /// The types both Products share that this layer adds values to.
    pub(super) shared_types: Vec<SharedType>,
    /// The types this layer defines.
    pub(super) definitions: Map<String, Value>,
    /// The subset of `definitions` reached only by Experimental catalog
    /// entries across both Products (ADRs 0030 and 0099).
    pub(super) experimental_types: BTreeSet<String>,
    /// The types this layer's entries take from Collie's client package.
    pub(super) collie_types: BTreeSet<String>,
    /// The definitions of `collie_types`, which say where they hold points
    /// in time.
    collie_definitions: Map<String, Value>,
    /// Each setting's default, by name, which the Python handles document
    /// a call's own `timeout` with (ADR 0080).
    setting_defaults: BTreeMap<String, Value>,
    /// The settings this layer's Product honours, which its scopes'
    /// `settings` options are typed with.
    pub(super) settings: Vec<Setting>,
}

impl Layer {
    /// Whether any of the layer's Error codes reads `retry_after` as `kind`,
    /// so its errors module needs the helper that reads it.
    pub(super) fn reads_retry_after(&self, kind: RetryAfter) -> bool {
        self.error_codes
            .iter()
            .any(|code| code.retry_after() == Some(kind))
    }

    /// The layer of `product`'s package: Collie's entries for Collie's client
    /// package, with the types of the bundle's `connection` section, which
    /// every engine speaks and the client package's runtime sends, and those
    /// of the formats it reads itself, which Collie's projection holds; Foxhound's
    /// own for Foxhound's, which builds on it.
    pub(super) fn new(
        bundle: &Value,
        collie: &Value,
        foxhound: &Value,
        product: Product,
        product_version: &str,
    ) -> Result<Self> {
        let mut collie: Projection =
            Projection::deserialize(collie).context("reading Collie's projection")?;
        without_meta(&mut collie.definitions);
        match product {
            Product::Collie => {
                let mut foxhound_projection = if foxhound.is_null() {
                    None
                } else {
                    let mut parsed: Projection = Projection::deserialize(foxhound)
                        .context("reading Foxhound's projection")?;
                    without_meta(&mut parsed.definitions);
                    Some(parsed)
                };
                let mut definitions = collie.definitions.clone();
                let bundle_definitions = bundle
                    .get("$defs")
                    .and_then(Value::as_object)
                    .context("the bundle has no `$defs`")?;
                let connection = bundle.get("connection").cloned().unwrap_or(Value::Null);
                definitions.extend(compat::reached(&connection, bundle_definitions)?);
                without_meta(&mut definitions);
                lifted_fields::without_lifted_fields(
                    &mut definitions,
                    details_types(&collie.error_codes),
                )?;
                shared_values::with_own_values(&mut definitions, &collie.shared_type_values);
                definitions.sort_keys();
                let experimental_types = experimental_types(
                    bundle,
                    &collie,
                    foxhound_projection.as_ref(),
                    &definitions,
                )?;
                drop(foxhound_projection.take());
                let shared_types = shared_types(&collie.shared_type_values, |_| true, |_| false);
                for group in &mut collie.error_groups {
                    group.exit_code = collie
                        .exit_codes
                        .iter()
                        .find(|row| row.name == group.name)
                        .map(|row| row.code);
                }
                Ok(Self {
                    product,
                    protocol_version: collie.protocol_version,
                    product_version: product_version.to_owned(),
                    operations: collie
                        .operations
                        .into_iter()
                        .filter(Operation::offered)
                        .collect(),
                    events: collie.events,
                    error_groups: collie.error_groups,
                    protocol_failure_groups: protocol_failure_groups(&collie.protocol_failures)?,
                    error_codes: collie.error_codes,
                    plugin_kinds: collie.plugin_kinds,
                    shared_types,
                    definitions,
                    experimental_types,
                    collie_types: BTreeSet::new(),
                    collie_definitions: Map::new(),
                    setting_defaults: setting_defaults(&collie.settings),
                    settings: collie.settings,
                })
            }
            Product::Foxhound => {
                let mut foxhound_projection: Projection =
                    Projection::deserialize(foxhound).context("reading Foxhound's projection")?;
                without_meta(&mut foxhound_projection.definitions);
                Self::foxhound(bundle, &collie, foxhound_projection, product_version)
            }
        }
    }

    /// Foxhound's layer: its own entries, and the types they reach that
    /// Collie's projection does not define, those it does taken from
    /// Collie's client package.
    fn foxhound(
        bundle: &Value,
        collie: &Projection,
        mut all: Projection,
        product_version: &str,
    ) -> Result<Self> {
        let own = |entry_product: Product| entry_product == Product::Foxhound;
        let operations: Vec<Operation> = all
            .operations
            .iter()
            .filter(|entry| own(entry.product) && entry.offered())
            .cloned()
            .collect();
        let events: Vec<Event> = all
            .events
            .iter()
            .filter(|entry| own(entry.product))
            .cloned()
            .collect();
        let error_codes: Vec<ErrorCode> = all
            .error_codes
            .iter()
            .filter(|entry| own(entry.product))
            .cloned()
            .collect();
        lifted_fields::without_lifted_fields(&mut all.definitions, details_types(&error_codes))?;
        let plugin_kinds: Vec<PluginKind> = all
            .plugin_kinds
            .iter()
            .filter(|entry| own(entry.product))
            .cloned()
            .collect();
        let shared_types = shared_types(&all.shared_type_values, own, |name| {
            collie
                .shared_type_values
                .iter()
                .any(|value| value.shared_type == name)
        });
        let handler_requests: Vec<HandlerRequest> = all
            .handler_requests
            .iter()
            .filter(|entry| own(entry.product))
            .cloned()
            .collect();
        let kind_parts: Vec<KindPart> = all
            .kind_parts
            .iter()
            .filter(|entry| own(entry.product))
            .cloned()
            .collect();
        let roots = roots(
            &operations,
            &events,
            &error_codes,
            &plugin_kinds,
            &handler_requests,
            &kind_parts,
        );
        let reached = compat::reached(&roots, &all.definitions)?;
        // A value union both Products share that Foxhound adds values to
        // stays Foxhound's, with every value, where Collie's names its own.
        let extended_unions: BTreeSet<String> = shared_types
            .iter()
            .filter(|shared| shared.extends_collie)
            .map(|shared| super::pascal(&shared.name))
            .filter(|name| {
                all.definitions
                    .get(name)
                    .is_some_and(shared_values::is_value_union)
            })
            .collect();
        let (collie_types, own_types): (BTreeSet<String>, BTreeSet<String>) =
            reached.into_keys().partition(|name| {
                collie.definitions.contains_key(name) && !extended_unions.contains(name)
            });
        let collie_definitions: Map<String, Value> = all
            .definitions
            .iter()
            .filter(|(name, _)| collie_types.contains(*name))
            .map(|(name, schema)| (name.clone(), schema.clone()))
            .collect();
        let definitions: Map<String, Value> = all
            .definitions
            .iter()
            .filter(|(name, _)| own_types.contains(*name))
            .map(|(name, schema)| (name.clone(), schema.clone()))
            .collect();
        let experimental_types = experimental_types(bundle, collie, Some(&all), &definitions)?;
        Ok(Self {
            product: Product::Foxhound,
            protocol_version: all.protocol_version,
            product_version: product_version.to_owned(),
            operations,
            events,
            error_groups: Vec::new(),
            protocol_failure_groups: BTreeMap::new(),
            error_codes,
            plugin_kinds,
            shared_types,
            collie_definitions,
            definitions,
            experimental_types,
            collie_types,
            setting_defaults: setting_defaults(&all.settings),
            settings: all.settings,
        })
    }

    /// Whether `operation` takes a scope's settings as raw JSON: its params'
    /// `settings` is an object of any keys, nested by wire segment, such as
    /// `run.resume`'s run layer, which no settings type checks, so its
    /// generated member warns of each deprecated key they set (ADR 0099).
    pub(super) fn takes_raw_settings(&self, operation: &Operation) -> bool {
        self.definition(&operation.params.0)
            .and_then(|schema| schema.pointer("/properties/settings"))
            .is_some_and(|settings| {
                settings.get("type").and_then(Value::as_str) == Some("object")
                    && settings.get("properties").is_none()
            })
    }

    /// The definition of the type `name`: this layer's own, else the one it
    /// takes from Collie's client package.
    pub(super) fn definition(&self, name: &str) -> Option<&Value> {
        self.definitions
            .get(name)
            .or_else(|| self.collie_definitions.get(name))
    }

    /// The catalog default of the setting `key`, if this layer defines one.
    pub(super) fn setting_default(&self, key: &str) -> Option<&Value> {
        self.setting_defaults.get(key)
    }

    /// Every type the layer's entries reach: those it takes from Collie's
    /// client package, then its own, which win over Collie's of the same
    /// name, as [`Layer::definition`] answers.
    pub(super) fn reachable(&self) -> Map<String, Value> {
        let mut definitions = self.collie_definitions.clone();
        definitions.extend(self.definitions.clone());
        definitions
    }

    /// Whether `name` is a type of Collie's client package rather than this
    /// layer's.
    pub(super) fn is_collie_type(&self, name: &str) -> bool {
        self.collie_types.contains(name)
    }

    /// Whether `name` is reached only by Experimental catalog entries across
    /// both Products (ADRs 0030 and 0099).
    pub(super) fn is_experimental_type(&self, name: &str) -> bool {
        self.experimental_types.contains(name)
    }

    /// The `$defs` a generator turns into types: this layer's own, with each
    /// reference to one of Collie's types replaced by `replacement(name)`,
    /// the generator's way of naming a type it imports. Also returns the
    /// names it replaced.
    pub(super) fn generator_input(
        &self,
        title: &str,
        replacement: impl Fn(&str) -> (&'static str, String),
    ) -> (Value, BTreeSet<String>) {
        let mut definitions = Value::Object(self.definitions.clone());
        let mut replaced = BTreeSet::new();
        replace_collie_references(
            &mut definitions,
            &self.collie_types,
            &replacement,
            &mut replaced,
        );
        let input = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": title,
            "description": "The root of the layer's types, which holds no value of its own.",
            "$defs": definitions,
        });
        (input, replaced)
    }
}

/// `definitions` without `_meta`, the Trace context and raw mark the bundle adds to
/// every request's params: an envelope field each SDK's runtime fills in,
/// to which no generator gives a member, nor a type, so that no public
/// type of any SDK names it (ADRs 0099 and 0132).
fn without_meta(definitions: &mut Map<String, Value>) {
    definitions.remove(RequestMeta::schema_name().as_ref());
    for definition in definitions.values_mut() {
        if let Some(properties) = definition
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            properties.remove(META);
        }
    }
}

/// The names of the types `codes` read their details as.
fn details_types(codes: &[ErrorCode]) -> impl Iterator<Item = &str> {
    codes
        .iter()
        .filter_map(|code| code.details.as_ref())
        .map(|name| name.0.as_str())
}

/// The types of `own` that are reached only by Experimental catalog entries
/// across both Products (ADRs 0030 and 0099): any type reachable from a
/// stable operation, event, Plugin kind, handler request, Error code details,
/// stable kind part, connection schema or client-read format in either
/// Product stays stable.
fn experimental_types(
    bundle: &Value,
    collie: &Projection,
    foxhound: Option<&Projection>,
    own: &Map<String, Value>,
) -> Result<BTreeSet<String>> {
    let mut all_definitions = Map::new();
    if let Some(bundle_defs) = bundle.get("$defs").and_then(Value::as_object) {
        all_definitions.extend(bundle_defs.clone());
    }
    all_definitions.extend(collie.definitions.clone());
    if let Some(foxhound) = foxhound {
        all_definitions.extend(foxhound.definitions.clone());
    }

    let projections = std::iter::once(collie).chain(foxhound);
    let mut entry_stability: BTreeMap<&str, Stability> = BTreeMap::new();
    for projection in projections.clone() {
        for operation in &projection.operations {
            entry_stability
                .entry(operation.name.as_str())
                .and_modify(|existing| {
                    if operation.stability == Stability::Stable {
                        *existing = Stability::Stable;
                    }
                })
                .or_insert(operation.stability);
        }
        for event in &projection.events {
            entry_stability
                .entry(event.name.as_str())
                .and_modify(|existing| {
                    if event.stability == Stability::Stable {
                        *existing = Stability::Stable;
                    }
                })
                .or_insert(event.stability);
        }
    }

    let reference = |name: &TypeName| serde_json::json!({ "$ref": format!("#/$defs/{}", name.0) });
    let mut stable_roots = Vec::new();
    let mut experimental_roots = Vec::new();
    let push = |stability: Stability,
                value: Value,
                stable: &mut Vec<Value>,
                experimental: &mut Vec<Value>| match stability {
        Stability::Stable => stable.push(value),
        Stability::Experimental => experimental.push(value),
    };
    for projection in projections {
        for operation in &projection.operations {
            push(
                operation.stability,
                reference(&operation.params),
                &mut stable_roots,
                &mut experimental_roots,
            );
            push(
                operation.stability,
                reference(&operation.result),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for event in &projection.events {
            push(
                event.stability,
                reference(&event.payload),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for kind in &projection.plugin_kinds {
            for type_name in kind.type_names() {
                push(
                    kind.stability,
                    reference(type_name),
                    &mut stable_roots,
                    &mut experimental_roots,
                );
            }
        }
        for request in &projection.handler_requests {
            push(
                request.stability,
                reference(&request.params),
                &mut stable_roots,
                &mut experimental_roots,
            );
            push(
                request.stability,
                reference(&request.result),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for code in &projection.error_codes {
            if let Some(details) = &code.details {
                stable_roots.push(reference(details));
            }
        }
        for part in &projection.kind_parts {
            let stability = entry_stability
                .get(part.name.as_str())
                .copied()
                .unwrap_or(Stability::Stable);
            push(
                stability,
                reference(&part.part),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
    }
    if let Some(connection) = bundle.get("connection") {
        stable_roots.push(connection.clone());
    }
    for format_schema in super::projection::client_read_formats(bundle) {
        stable_roots.push(format_schema.clone());
    }

    let stable_reached = compat::reached(&Value::Array(stable_roots), &all_definitions)?;
    let experimental_reached =
        compat::reached(&Value::Array(experimental_roots), &all_definitions)?;
    Ok(own
        .keys()
        .filter(|name| {
            experimental_reached.contains_key(name.as_str())
                && !stable_reached.contains_key(name.as_str())
        })
        .cloned()
        .collect())
}

/// A value whose `$ref`s are every type the entries name.
fn roots(
    operations: &[Operation],
    events: &[Event],
    error_codes: &[ErrorCode],
    plugin_kinds: &[PluginKind],
    handler_requests: &[HandlerRequest],
    kind_parts: &[KindPart],
) -> Value {
    let reference = |name: &TypeName| serde_json::json!({ "$ref": format!("#/$defs/{}", name.0) });
    let operations = operations
        .iter()
        .flat_map(|operation| [reference(&operation.params), reference(&operation.result)]);
    let events = events.iter().map(|event| reference(&event.payload));
    let details = error_codes
        .iter()
        .filter_map(|code| code.details.as_ref())
        .map(reference);
    let methods = plugin_kinds
        .iter()
        .flat_map(PluginKind::type_names)
        .map(reference);
    let handler_requests = handler_requests
        .iter()
        .flat_map(|request| [reference(&request.params), reference(&request.result)]);
    let kind_parts = kind_parts.iter().map(|part| reference(&part.part));
    Value::Array(
        operations
            .chain(events)
            .chain(details)
            .chain(methods)
            .chain(handler_requests)
            .chain(kind_parts)
            .collect(),
    )
}

fn replace_collie_references(
    value: &mut Value,
    collie_types: &BTreeSet<String>,
    replacement: &impl Fn(&str) -> (&'static str, String),
    replaced: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(object) => {
            let collie_type = object
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .filter(|name| collie_types.contains(*name))
                .map(str::to_owned);
            if let Some(name) = collie_type {
                object.remove("$ref");
                let (key, value) = replacement(&name);
                object.insert(key.to_owned(), Value::String(value));
                replaced.insert(name);
            }
            for child in object.values_mut() {
                replace_collie_references(child, collie_types, replacement, replaced);
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_collie_references(item, collie_types, replacement, replaced);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::catalog::Product;
    use serde_json::{Value, json};

    use super::Layer;

    /// An operation of a projection, offered on the surfaces `reach` names.
    fn operation(name: &str, product: &str, reach: &str) -> Value {
        json!({
            "name": name,
            "product": product,
            "description": "An operation.",
            "class": "read",
            "kind": "round_trip",
            "reach": reach,
            "params": { "$ref": "#/$defs/Empty" },
            "result": { "$ref": "#/$defs/Empty" },
            "cancellable": false,
            "stability": "experimental",
            "deprecated": null,
        })
    }

    fn projection(operations: &[Value]) -> Value {
        json!({
            "protocol_version": "0.1",
            "operations": operations,
            "events": [],
            "error_groups": [],
            "error_codes": [],
            "plugin_kinds": [],
            "$defs": { "Empty": { "type": "object" } },
        })
    }

    /// Covers: story:3-75
    #[test]
    fn an_sdk_layer_offers_no_persons_answer() {
        let collie = projection(&[
            operation("widget.spin", "collie", "all_surfaces"),
            operation("widget.lend", "collie", "sdk_only"),
            operation("widget.raise", "collie", "person_only"),
        ]);
        let foxhound = projection(&[
            operation("crawl.spin", "foxhound", "all_surfaces"),
            operation("crawl.accept", "foxhound", "person_only"),
        ]);
        let bundle = json!({ "$defs": {} });

        let offered = |product| {
            Layer::new(&bundle, &collie, &foxhound, product, "0.0.0")
                .unwrap()
                .operations
                .into_iter()
                .map(|operation| operation.name)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            (offered(Product::Collie), offered(Product::Foxhound)),
            (
                vec!["widget.spin".to_owned(), "widget.lend".to_owned()],
                vec!["crawl.spin".to_owned()]
            )
        );
    }

    /// Raising a Limit is a person's answer (ADRs 0029 and 0041): the
    /// committed catalog marks `usage.raise` person-only, and neither
    /// Product's SDK layer offers it, so no program or agent is generated a
    /// way to lift the cap that stopped it.
    ///
    /// Covers: story:12-100
    #[test]
    fn no_sdk_layer_offers_the_raising_of_a_limit() {
        let generated = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/goodfetch-protocol/generated");
        let read = |name: &str| -> Value {
            serde_json::from_str(&std::fs::read_to_string(generated.join(name)).unwrap()).unwrap()
        };
        let (bundle, collie, foxhound) = (
            read("bundle.json"),
            read("collie.json"),
            read("foxhound.json"),
        );
        let reach = collie["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|operation| operation["name"] == "usage.raise")
            .map(|operation| operation["reach"].clone());
        let offers = |product| {
            Layer::new(&bundle, &collie, &foxhound, product, "0.0.0")
                .unwrap()
                .operations
                .iter()
                .any(|operation| operation.name == "usage.raise")
        };

        assert_eq!(
            (reach, offers(Product::Collie), offers(Product::Foxhound)),
            (Some(json!("person_only")), false, false)
        );
    }

    /// A Product's handler requests are the engine's to send and its
    /// program's to answer, so its layer defines the types they take, as it
    /// does its operations'.
    #[test]
    fn the_foxhound_layer_defines_the_types_its_handler_requests_take() {
        let collie = projection(&[]);
        let mut foxhound = projection(&[]);
        foxhound["handler_requests"] = json!([{
            "name": "crawl_request.handle",
            "product": "foxhound",
            "description": "A handler request.",
            "params": { "$ref": "#/$defs/HandleParams" },
            "result": { "$ref": "#/$defs/Handled" },
            "stability": "experimental",
            "deprecated": null,
        }]);
        foxhound["$defs"]["HandleParams"] = json!({ "type": "object" });
        foxhound["$defs"]["Handled"] = json!({ "type": "object" });
        let bundle = json!({ "$defs": {} });

        let layer = Layer::new(&bundle, &collie, &foxhound, Product::Foxhound, "0.0.0").unwrap();

        assert_eq!(
            layer.definitions.keys().cloned().collect::<Vec<_>>(),
            vec!["HandleParams".to_owned(), "Handled".to_owned()]
        );
    }

    /// What a kind of Run adds to an entry of the other Product, such as a
    /// crawl's parts of `run.progress`, is its own Product's: its layer
    /// defines the type, which Collie's layer never sees.
    #[test]
    fn the_foxhound_layer_defines_the_types_its_kind_parts_take() {
        let collie = projection(&[]);
        let mut foxhound = projection(&[]);
        foxhound["kind_parts"] = json!([{
            "name": "run.progress",
            "kind": "crawl",
            "product": "foxhound",
            "description": "A crawl's parts.",
            "type": { "$ref": "#/$defs/CrawlParts" },
            "arrived_in": "0.1",
        }]);
        foxhound["$defs"]["CrawlParts"] = json!({ "type": "object" });
        let bundle = json!({ "$defs": {} });

        let defined = |product| {
            Layer::new(&bundle, &collie, &foxhound, product, "0.0.0")
                .unwrap()
                .definitions
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };

        assert_eq!(
            (defined(Product::Collie), defined(Product::Foxhound)),
            (vec!["Empty".to_owned()], vec!["CrawlParts".to_owned()])
        );
    }

    /// Covers: story:3-146
    #[test]
    fn no_sdk_layer_gives_a_requests_trace_context_a_member() {
        let params = json!({
            "type": "object",
            "properties": {
                "size": { "type": "integer" },
                "_meta": { "$ref": "#/$defs/RequestMeta" },
            },
        });
        let mut collie = projection(&[operation("widget.spin", "collie", "all_surfaces")]);
        collie["$defs"]["Empty"] = params.clone();
        let mut crawl = operation("crawl.spin", "foxhound", "all_surfaces");
        crawl["params"] = json!({ "$ref": "#/$defs/CrawlSpinParams" });
        let mut foxhound = projection(&[crawl]);
        foxhound["$defs"]["CrawlSpinParams"] = params;
        for projection in [&mut collie, &mut foxhound] {
            projection["$defs"]["RequestMeta"] = json!({ "type": "object" });
        }
        let bundle = json!({ "$defs": {} });

        let members = |product, name: &str| {
            let layer = Layer::new(&bundle, &collie, &foxhound, product, "0.0.0").unwrap();
            let (input, _) = layer.generator_input("Layer", |name| ("import", name.to_owned()));
            input["$defs"][name]["properties"]
                .as_object()
                .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
        };

        assert_eq!(
            (
                members(Product::Collie, "Empty"),
                members(Product::Foxhound, "CrawlSpinParams")
            ),
            (Some(vec!["size".to_owned()]), Some(vec!["size".to_owned()]))
        );
    }
}
