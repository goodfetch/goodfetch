//! A page's fields read in one call (ADR 0147): `page.read` takes named
//! fields, each declared as the code-free crawl declares one (ADR 0123),
//! and answers each one's value, or null with the reason the page did not
//! give it (ADR 0079). It is a query (ADR 0099): it reads the document as
//! it is, never waits and never escalates, an absent element being an
//! answer, so every fetch tier serves it, and in the browser it is one
//! engine read whatever the number of fields.
//!
//! A field is a value field, read from the first element its locator
//! finds; a list, `{"list": <value field>}`, read from every element its
//! locator finds; or rows, `{"rows": <locator>, "fields": {…}}`, a value
//! field of each name read under each element the base locator finds, the
//! first element under it each one's locator finds. A row lacking a field
//! keeps its other fields. A value field's locator may be the first rung of
//! a ladder, its `fallbacks` tried in turn when it finds nothing (issue
//! 1972).
//!
//! The declaration's types live here, on Collie's side of the protocol, and
//! Foxhound's code-free crawl takes the same in its `extraction.fields`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::de::value::{BorrowedStrDeserializer, MapAccessDeserializer, StringDeserializer};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::{ARRIVED_IN, PageId};
use crate::catalog::{Operation, OperationClass, OperationKind, Reach, Stability, schema_of};
use crate::point_in_time::PointInTime;

/// One named field (ADR 0147): a value field, a list or rows.
// It reads from an object as serde's untagged enum of the three, with no
// copy of it first, and from nothing else (hand-written `Deserialize`
// below, issue 3324).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum PageField {
    /// The first element its locator finds.
    Value(ValueField),
    /// Every element its locator finds.
    List(ListField),
    /// Fields read under each element a base locator finds.
    Rows(RowsField),
}

/// A list: the value field read from every element its locator finds, in
/// document order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListField {
    /// The field read from each element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub list: ValueField,
}

/// Rows: for each element the base locator finds, in document order, one
/// object of the named value fields, each read from the first element its
/// locator finds under that element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RowsField {
    /// What finds each row's element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub rows: FieldLocator,
    /// Each row's fields, by name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: BTreeMap<String, ValueField>,
}

/// A value field (ADRs 0123 and 0147): the first element its locator
/// ladder finds in the page, its locator tried first, then each of its
/// `fallbacks` in turn until one finds an element; its text, its runs of
/// white space read as one space and trimmed, or one of its attributes, an
/// `href` or `src` resolved against the document's base URL; optionally a
/// capture group of a regular expression over that text; then its Value
/// transform. A field the page does not give is null, with why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValueField {
    /// What finds its element.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: FieldLocator,
    /// Its locator ladder's further rungs: when `locator` finds no
    /// element, the first of these, in order, that finds one supplies it;
    /// in a list, the first that finds any; in rows, the first that finds
    /// one under the row's element. Each is checked as `locator` is when
    /// the call or crawl starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fallbacks: Vec<FieldLocator>,
    /// The attribute read in place of the element's text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub attribute: Option<String>,
    /// The `match` that picks the text its transform reads.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub matched: Option<FieldMatch>,
    /// Its Value transform: `text` by default.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub transform: FieldTransform,
}

impl ValueField {
    /// Its locator ladder's rungs, in the order they are tried: its
    /// `locator`, then each of its `fallbacks`.
    pub fn rungs(&self) -> impl Iterator<Item = &FieldLocator> {
        std::iter::once(&self.locator).chain(&self.fallbacks)
    }
}

/// One find a field's read makes in a page, every tier finding each of a
/// field's in turn and the extractor keeping, of a ladder's, the first
/// rung's that found an element (issue 1972).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldFind<'field> {
    /// The first element a rung of a value field's ladder finds.
    One(&'field FieldLocator),
    /// Every element a rung of a list's ladder finds.
    List(&'field FieldLocator),
    /// Every element `rows` finds, and under each, the first element each
    /// of `fields` finds.
    Rows {
        /// What finds each row's element.
        rows: &'field FieldLocator,
        /// Each rung of each of the row's fields' ladders, by the field's
        /// name, in the order of their names, then in the order of its
        /// rungs.
        fields: Vec<(&'field str, &'field FieldLocator)>,
    },
}

impl PageField {
    /// The finds its read makes, in order: one per rung of a value field's
    /// or a list's ladder, and rows' one.
    #[must_use]
    pub fn finds(&self) -> Vec<FieldFind<'_>> {
        match self {
            Self::Value(field) => field.rungs().map(FieldFind::One).collect(),
            Self::List(list) => list.list.rungs().map(FieldFind::List).collect(),
            Self::Rows(rows) => vec![FieldFind::Rows {
                rows: &rows.rows,
                fields: rows
                    .fields
                    .iter()
                    .flat_map(|(name, field)| field.rungs().map(move |rung| (name.as_str(), rung)))
                    .collect(),
            }],
        }
    }
}

/// What finds a field's element, named by `kind`: a CSS selector or an
/// `XPath` expression, each read alike on every tier, a page a fetch tier
/// serves from its document reading it as a browser reads it.
// It reads from an object as serde's internally tagged enum, with no copy
// of it first, and from nothing else (hand-written `Deserialize` below,
// issue 3324).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FieldLocator {
    /// A CSS selector.
    Css {
        /// The selector.
        #[schemars(extend("arrived_in" = "0.1"))]
        selector: String,
    },
    /// An `XPath` 1.0 expression that finds nodes, with no namespace
    /// prefix and no variable; a value field reads the first node it finds
    /// in document order, when that node is an element, and a list every
    /// element it finds. Under a row's element it is evaluated with that
    /// element as its context node.
    Xpath {
        /// The expression.
        #[schemars(extend("arrived_in" = "0.1"))]
        selector: String,
    },
}

/// The `match` before a field's transform (ADR 0123): a capture group of a
/// regular expression, in the `regex` crate's syntax (ADR 0081), over the
/// text read; that group's text is what the transform reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FieldMatch {
    /// The expression's source.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pattern: String,
    /// The capture group, 1 by default; 0 is the whole match.
    #[serde(default = "first_group")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub group: u32,
}

const fn first_group() -> u32 {
    1
}

/// A field's Value transform (ADR 0123), named by `kind`, each
/// locale-dependent one stating its locale, a BCP 47 tag. A `number`,
/// `date` or `date_time` reads the machine-readable value of a `<time
/// datetime>`, a `<data value>` or an element's `content` attribute in its
/// invariant form (ISO 8601, a plain decimal with a dot), whatever the
/// locale; a text printed for people is read under its locale's CLDR
/// forms: a number in its digits, separators and grouping, a date or a
/// date and time in one of its short, medium or long forms with a
/// four-digit year; any other text is not a value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FieldTransform {
    /// The text read: a string.
    #[default]
    Text,
    /// An integer or decimal: a JSON number, never through a float, so a
    /// decimal a JSON number cannot hold exactly is not a value.
    Number {
        /// Its locale.
        #[schemars(extend("arrived_in" = "0.1"))]
        locale: String,
    },
    /// A date: `YYYY-MM-DD`.
    Date {
        /// Its locale.
        #[schemars(extend("arrived_in" = "0.1"))]
        locale: String,
    },
    /// A date and time: RFC 3339 with its offset, the one the text states,
    /// else `time_zone`'s at that time; one stating neither is not a value.
    DateTime {
        /// Its locale.
        #[schemars(extend("arrived_in" = "0.1"))]
        locale: String,
        /// The time zone, an IANA name, of a text that states none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        time_zone: Option<String>,
    },
}

/// A field its page did not give, so its value is null (ADRs 0079 and
/// 0123).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnreadField {
    /// The field, a JSON Pointer into the values read: `/price`, or
    /// `/offers/1/price` for a row's.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub field: String,
    /// Why.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: UnreadReason,
    /// The text read, where one was: the text its `match` did not match, or
    /// that its transform does not read as a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: Option<String>,
}

/// Why a field is null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnreadReason {
    /// Its locator found no element.
    NoElement,
    /// Its element has no such attribute.
    NoAttribute,
    /// Its `match` did not match the text, or its group took no part.
    NoMatch,
    /// Its transform does not read the text as a value.
    NotParsed,
    /// A `date_time` whose text states no offset, with no `time_zone`.
    NoTimeZone,
}

/// Whether an attempted Value transform produced a value or failed (ADR 0123).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransformOutcome {
    /// The step produced its output.
    #[default]
    Succeeded,
    /// The step did not produce a value; `reason` names why.
    Failed,
}

/// How one attempted Value transform acted on a field (ADR 0123).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TransformProvenance {
    /// The field, a JSON Pointer into the Record.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub field: String,
    /// The page text exactly as read.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub text: String,
    /// The transform.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub transform: ValueTransform,
    /// Whether the step succeeded or failed; defaults to `succeeded` when
    /// omitted by older records.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: TransformOutcome,
    /// Why a failed step did not produce a value; absent when `outcome` is
    /// `succeeded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: Option<UnreadReason>,
    /// Its resolved locale, a BCP 47 tag, for a locale-dependent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locale: Option<String>,
    /// Its resolved time zone, an IANA name, for a date-time or a
    /// relative time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub time_zone: Option<String>,
    /// The stated CLDR pattern, such as `dd/MM/yyyy`, when one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pattern: Option<String>,
    /// The original observation time anchoring a localized date, date-time,
    /// or relative time; absent when invariant or unavailable.
    #[serde(
        with = "crate::point_in_time::nullable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<PointInTime>", extend("arrived_in" = "0.1"))]
    pub anchor: Option<SystemTime>,
}

/// One of the engine's closed list of Value transforms (ADR 0123).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ValueTransform {
    /// The element's text, or one attribute.
    Text,
    /// A capture group of a regular expression over that text.
    Match,
    /// A number or an amount under its locale.
    Number,
    /// A currency symbol or code under its locale.
    Currency,
    /// A date under its locale or a stated pattern.
    Date,
    /// A date and time with its time zone.
    DateTime,
    /// A relative time under its locale, anchored at the fetch time.
    RelativeTime,
    /// An exact text looked up in the transform's table.
    Map,
}

/// What `page.read` takes: the page and its named fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageReadParams {
    /// The page.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub page_id: PageId,
    /// The fields, by name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fields: BTreeMap<String, PageField>,
}

/// What `page.read` answers: each field's value by its name, each Value
/// transform attempted in order, and each value the page did not give,
/// with why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PageRead {
    /// Each field's value, by name: a value field's value or null, a
    /// list's array of values or nulls, rows' array of objects, each
    /// holding every field of its row, null where its row lacks it. Its
    /// names and types follow `fields` (`typed_by`), from which each SDK
    /// types it (ADR 0147).
    #[schemars(extend("arrived_in" = "0.1", "typed_by" = "fields"))]
    pub values: Map<String, Value>,
    /// Each Value transform attempted in order, including failed steps with
    /// their reason; absent where no transform ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value_transforms: Vec<TransformProvenance>,
    /// Each null the page did not give, in the order read; absent where
    /// every value was read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unread: Vec<UnreadField>,
}

/// `page.read`.
pub const PAGE_READ: Operation = Operation {
    name: "page.read",
    description: "Reads the named fields from the page's current document in one call and answers each one's value: a value field's from the first element its CSS or XPath locator finds, its text or one attribute, optionally a `match` group, then its Value transform; a list's from every element its locator finds; rows' from each element a base locator finds, each row one object of its fields read under that element. A value the page does not give is null, and `unread` names it with why: a row lacking a field keeps its other fields. It never waits: an absent element is an answer. It needs neither layout nor pixels, so every tier serves it, and in the browser it is one read of the page whatever the number of fields.",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::AllSurfaces,
    params: schema_of::<PageReadParams>,
    result: schema_of::<PageRead>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

// One-pass deserialization for `PageField` and `FieldLocator` (issue 3324).
// A derived untagged or internally tagged enum copies each object into serde's
// buffer before reading it, which was most of what reading `page.read`'s
// parameters cost. Every object the schema allows reads as serde's derived
// enums read it, to the same value, and each unknown, repeated, missing or
// ill-typed member fails in the same words. What only serde's buffer let
// through, and the schema refuses, is refused at every depth: a field or a
// locator given as an array, a `kind` given by its index, and, through the
// engine's strict read of params, a struct inside a field given as an array.

/// The words of serde's untagged enum for a value that is none of its
/// variants.
const NO_FIELD: &str = "data did not match any variant of untagged enum PageField";

impl<'de> Deserialize<'de> for PageField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(FieldVisitor)
    }
}

/// Reads a field from an object, by its first key; any other value is none
/// of the three.
struct FieldVisitor;

impl<'de> Visitor<'de> for FieldVisitor {
    type Value = PageField;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a value field, a list or rows")
    }

    /// Only the variant its first key belongs to can read the object, as
    /// each denies the others' keys: `list` a list's, `rows` and `fields`
    /// rows', any other a value field's. Any error is the untagged enum's,
    /// one in the text itself too, such as an escape or a number the JSON
    /// reader cannot read, which the enum's copy would have met first.
    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<PageField, A::Error> {
        let Some(first) = members.next_key_seed(Key)? else {
            return Err(de::Error::custom(NO_FIELD));
        };
        let key = first.as_ref();
        let list = key == "list";
        let rows = key == "rows" || key == "fields";
        let object = MapAccessDeserializer::new(Replayed {
            first: Some(first),
            members,
        });
        let field = if list {
            ListField::deserialize(object).map(PageField::List)
        } else if rows {
            RowsField::deserialize(object).map(PageField::Rows)
        } else {
            ValueField::deserialize(object).map(PageField::Value)
        };
        field.map_err(|_: A::Error| de::Error::custom(NO_FIELD))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, _: A) -> Result<PageField, A::Error> {
        Err(de::Error::custom(NO_FIELD))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_unit<E: de::Error>(self) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }

    fn visit_none<E: de::Error>(self) -> Result<PageField, E> {
        Err(E::custom(NO_FIELD))
    }
}

impl<'de> Deserialize<'de> for FieldLocator {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LocatorVisitor)
    }
}

/// Reads a locator from an object as serde's internally tagged enum does,
/// in one pass. That enum finds the `kind` while it copies the other
/// members, failing at once on a second `kind` or on one that names no
/// variant, then reads the variant from the copy: its first wrong member
/// fails it, else a missing `selector`. Both variants hold the same one
/// member, so the members are read as they come, the first wrong one kept
/// until the `kind` is known. Any other value, an array too, is refused.
struct LocatorVisitor;

impl<'de> Visitor<'de> for LocatorVisitor {
    type Value = FieldLocator;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("internally tagged enum FieldLocator")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<FieldLocator, A::Error> {
        let mut kind = None;
        let mut selector = None;
        let mut wrong = None;
        while let Some(key) = members.next_key_seed(Key)? {
            if key == "kind" {
                if kind.is_some() {
                    return Err(de::Error::duplicate_field("kind"));
                }
                kind = Some(members.next_value_seed(KindSeed)?);
            } else if wrong.is_some() {
                members.next_value::<IgnoredAny>()?;
            } else if key == "selector" {
                let text = members.next_value_seed(Text(PhantomData))?;
                if selector.is_some() {
                    wrong = Some(de::Error::duplicate_field("selector"));
                } else {
                    match text {
                        Ok(text) => selector = Some(text),
                        Err(error) => wrong = Some(error),
                    }
                }
            } else {
                members.next_value::<IgnoredAny>()?;
                wrong = Some(de::Error::unknown_field(&key, &["selector"]));
            }
        }
        let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
        if let Some(wrong) = wrong {
            return Err(wrong);
        }
        let selector = selector.ok_or_else(|| de::Error::missing_field("selector"))?;
        Ok(match kind {
            Kind::Css => FieldLocator::Css { selector },
            Kind::Xpath => FieldLocator::Xpath { selector },
        })
    }
}

/// A locator's variant.
enum Kind {
    Css,
    Xpath,
}

/// The variants' names, in order.
const KINDS: &[&str] = &["css", "xpath"];

/// Reads a `kind` by its name, in the words of serde's variant identifier.
struct KindSeed;

impl<'de> DeserializeSeed<'de> for KindSeed {
    type Value = Kind;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Kind, D::Error> {
        deserializer.deserialize_identifier(self)
    }
}

impl Visitor<'_> for KindSeed {
    type Value = Kind;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("variant identifier")
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<Kind, E> {
        match name {
            "css" => Ok(Kind::Css),
            "xpath" => Ok(Kind::Xpath),
            _ => Err(E::unknown_variant(name, KINDS)),
        }
    }
}

/// Reads a `selector`: its text, or the error a string's reader gives any
/// other value, which the locator keeps while it reads on. Any other value
/// is read whole, so the members after it can still be read.
struct Text<E>(PhantomData<E>);

impl<'de, E: de::Error> DeserializeSeed<'de> for Text<E> {
    type Value = Result<String, E>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<E: de::Error> Text<E> {
    /// The error a string's reader gives a value of another type.
    fn no_string(unexpected: Unexpected<'_>) -> Result<String, E> {
        Err(E::invalid_type(unexpected, &"a string"))
    }
}

impl<'de, E: de::Error> Visitor<'de> for Text<E> {
    type Value = Result<String, E>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string")
    }

    fn visit_str<F: de::Error>(self, text: &str) -> Result<Self::Value, F> {
        Ok(Ok(text.to_owned()))
    }

    fn visit_string<F: de::Error>(self, text: String) -> Result<Self::Value, F> {
        Ok(Ok(text))
    }

    fn visit_bool<F: de::Error>(self, value: bool) -> Result<Self::Value, F> {
        Ok(Self::no_string(Unexpected::Bool(value)))
    }

    fn visit_i64<F: de::Error>(self, value: i64) -> Result<Self::Value, F> {
        Ok(Self::no_string(Unexpected::Signed(value)))
    }

    fn visit_u64<F: de::Error>(self, value: u64) -> Result<Self::Value, F> {
        Ok(Self::no_string(Unexpected::Unsigned(value)))
    }

    fn visit_f64<F: de::Error>(self, value: f64) -> Result<Self::Value, F> {
        Ok(Self::no_string(Unexpected::Float(value)))
    }

    fn visit_unit<F: de::Error>(self) -> Result<Self::Value, F> {
        Ok(Self::no_string(Unexpected::Unit))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Self::Value, A::Error> {
        while members.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::no_string(Unexpected::Map))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self::Value, A::Error> {
        while items.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::no_string(Unexpected::Seq))
    }
}

/// Reads an object's key, where it is when it holds no escape.
struct Key;

impl<'de> DeserializeSeed<'de> for Key {
    type Value = Cow<'de, str>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key {
    type Value = Cow<'de, str>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a key")
    }

    fn visit_borrowed_str<E: de::Error>(self, key: &'de str) -> Result<Self::Value, E> {
        Ok(Cow::Borrowed(key))
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        Ok(Cow::Owned(key.to_owned()))
    }

    fn visit_string<E: de::Error>(self, key: String) -> Result<Self::Value, E> {
        Ok(Cow::Owned(key))
    }
}

/// An object's members, its first key, read already, given again first.
struct Replayed<'de, A> {
    first: Option<Cow<'de, str>>,
    members: A,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Replayed<'de, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        match self.first.take() {
            Some(Cow::Borrowed(key)) => seed
                .deserialize(BorrowedStrDeserializer::new(key))
                .map(Some),
            Some(Cow::Owned(key)) => seed.deserialize(StringDeserializer::new(key)).map(Some),
            None => self.members.next_key_seed(seed),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.members.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        let first = usize::from(self.first.is_some());
        self.members.size_hint().map(|rest| rest + first)
    }
}

#[cfg(test)]
mod tests;
