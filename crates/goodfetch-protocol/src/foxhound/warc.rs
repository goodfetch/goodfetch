//! A crawl's WARC 1.1 archive output (ADRs 0103, 0105, 0122; spec #582):
//! `warc.enabled` writes WARC 1.1 files holding only whole committed records
//! through Collie's one `warc` writer so a Response recording replays them.
//! `warc.content` chooses `all` responses or only each crawl request's
//! `documents` and redirect hops; `warc.max_file_size` rolls over to a
//! replayable sequence; `warc.compression` chooses `gzip` or `none`; and
//! `warc.folder` places the files outside the Run's folder from user or
//! project configuration or Operator policy. Foxhound's own (ADR 0095).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, ProtocolVersion, Setting, SharedType, SharedTypeValue, ValueKind,
};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Default maximum WARC file size before rollover: 1 GiB (spec #582, shape).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 1 << 30;

/// The `holds` label value only Foxhound's engine reports for the storage
/// metrics (ADR 0122; CO-30): the filesystem holding a crawl's WARC output.
pub const SAMPLED_FOLDER_WARC: &str = "warc";

/// The shared type value of [`SharedType::SampledFolder`] for WARC output
/// (ADRs 0095 and 0122).
pub const WARC_SAMPLED_FOLDER: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::SampledFolder,
    name: SAMPLED_FOLDER_WARC,
    description: "A crawl's WARC output folder; only Foxhound's engine reports it (ADR 0122).",
    arrived_in: ARRIVED_IN,
};

/// Which responses a crawl writes to its WARC files (`warc.content`, spec #582, shape).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WarcContent {
    /// Every response the crawl fetches (documents, redirect hops, robots.txt, subresources).
    #[default]
    All,
    /// Only each crawl request's document and its redirect hops.
    Documents,
}

/// How each record of a crawl's WARC files is compressed (`warc.compression`, spec #582, shape).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WarcCompression {
    /// One gzip member per WARC record (`.warc.gz`, ISO 28500).
    #[default]
    Gzip,
    /// Plain uncompressed WARC 1.1 (`.warc`).
    None,
}

/// The values of `warc.content`.
pub const WARC_CONTENT_VALUES: &[&str] = &["all", "documents"];

/// The values of `warc.compression`.
pub const WARC_COMPRESSION_VALUES: &[&str] = &["gzip", "none"];

/// `warc.enabled` (spec #582, shape).
pub const WARC_ENABLED: Setting = Setting {
    name: "warc.enabled",
    description: "Whether a crawl writes WARC 1.1 files holding its committed responses so a Response recording can replay them: `false` by default. Set for the connection or the Run.",
    kind: ValueKind::Boolean,
    default: no,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `warc.content` (spec #582, shape).
pub const WARC_CONTENT: Setting = Setting {
    name: "warc.content",
    description: "Which responses a crawl writes to its WARC files when `warc.enabled` is true: `all`, the default, or `documents` (only each crawl request's document and its redirect hops). Set for the connection or the Run.",
    kind: ValueKind::Choice(WARC_CONTENT_VALUES),
    default: all,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `warc.max_file_size` (spec #582, shape).
pub const WARC_MAX_FILE_SIZE: Setting = Setting {
    name: "warc.max_file_size",
    description: "The size in bytes at which a crawl's WARC output rolls over to the next file in its replayable sequence: 1 GiB (1,073,741,824 bytes) by default. Set for the connection or the Run.",
    kind: ValueKind::Count,
    default: one_gib,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `warc.compression` (spec #582, shape).
pub const WARC_COMPRESSION: Setting = Setting {
    name: "warc.compression",
    description: "Whether each record of a crawl's WARC files is compressed as its own gzip member (`gzip`, the default, `.warc.gz`) or written uncompressed (`none`, `.warc`). Set for the connection or the Run.",
    kind: ValueKind::Choice(WARC_COMPRESSION_VALUES),
    default: gzip,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `warc.folder` (spec #582, shape).
pub const WARC_FOLDER: Setting = Setting {
    name: "warc.folder",
    description: "The folder a crawl writes its WARC files into when `warc.enabled` is true; `null` by default, which writes under the Run's folder (`warc/`). Set in user or project configuration or an Operator policy only.",
    kind: ValueKind::Text,
    default: null,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: true,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn no() -> Value {
    Value::Bool(false)
}

fn all() -> Value {
    Value::from("all")
}

fn one_gib() -> Value {
    json!(DEFAULT_MAX_FILE_SIZE)
}

fn gzip() -> Value {
    Value::from("gzip")
}

fn null() -> Value {
    Value::Null
}

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        WARC_ENABLED,
        WARC_CONTENT,
        WARC_MAX_FILE_SIZE,
        WARC_COMPRESSION,
        WARC_FOLDER,
    ],
    hook_stages: &[],
    shared_type_values: &[WARC_SAMPLED_FOLDER],
};

#[cfg(test)]
mod tests {
    use schemars::generate::SchemaSettings;
    use serde_json::{Value, json};

    use super::SAMPLED_FOLDER_WARC;
    use crate::catalog::sections::Sections;
    use crate::entries::MODULES;
    use crate::storage::SampledFolder;

    fn catalog() -> Value {
        let mut generator = SchemaSettings::draft2020_12().into_generator();
        let mut sections = Sections::new(
            crate::setting_scopes::of,
            crate::error_details::typed_details_of,
        );
        for entries in MODULES {
            sections.add(entries, &mut generator);
        }
        sections.into_catalog(&[], &[])
    }

    #[test]
    fn warc_alone_is_foxhounds_sampled_folder_in_the_catalog() {
        let catalog = catalog();
        let values: Vec<(&str, &str)> = catalog["shared_type_values"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|value| value["type"] == "sampled_folder")
            .map(|value| {
                (
                    value["name"].as_str().unwrap(),
                    value["product"].as_str().unwrap(),
                )
            })
            .collect();

        let mut collie: Vec<&str> = values
            .iter()
            .filter(|(_, product)| *product == "collie")
            .map(|(name, _)| *name)
            .collect();
        collie.sort_unstable();
        let mut expected_collie: Vec<&str> = SampledFolder::ALL
            .iter()
            .map(|folder| folder.as_str())
            .collect();
        expected_collie.sort_unstable();
        assert_eq!(collie, expected_collie);

        let foxhound: Vec<Value> = values
            .iter()
            .filter(|(_, product)| *product == "foxhound")
            .map(|(name, _)| json!(name))
            .collect();
        assert_eq!(foxhound, [json!(SAMPLED_FOLDER_WARC)]);
    }
}
