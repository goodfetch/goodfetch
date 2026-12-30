//! The keys of the settings schema, read from the catalog's entries with
//! the Product each one's mark gives (ADRs 0087 and 0095): finding a key,
//! telling a prefix of keys from an unknown name, and the closest key to a
//! misspelt one, and each key's catalog default.

use std::sync::{LazyLock, OnceLock};

use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::entries::MODULES;
use serde_json::Value;

/// A key of the schema and the smallest Product that honours it.
#[derive(Clone, Copy)]
pub(crate) struct Key {
    pub(crate) setting: &'static Setting,
    pub(crate) product: Product,
}

/// Total number of settings across every catalog module.
const SETTING_COUNT: usize = {
    let mut count = 0;
    let mut module_index = 0;
    while module_index < MODULES.len() {
        count += MODULES[module_index].settings.len();
        module_index += 1;
    }
    count
};

/// The first setting declared in the catalog, used as the compile-time
/// initializer for [`SETTINGS`].
const fn first_setting() -> &'static Setting {
    let mut module_index = 0;
    while module_index < MODULES.len() {
        if let [first, ..] = MODULES[module_index].settings {
            return first;
        }
        module_index += 1;
    }
    panic!("invariant: catalog defines at least one setting")
}

/// Every setting in declaration order, computed at compile time and held in
/// one `static` table so [`ALL`] and [`default_of`] share identical
/// `&'static Setting` addresses for the pointer fast-path.
static SETTINGS: [&Setting; SETTING_COUNT] = {
    let mut settings = [first_setting(); SETTING_COUNT];
    let mut cursor = 0;
    let mut module_index = 0;
    while module_index < MODULES.len() {
        let slice = MODULES[module_index].settings;
        let mut setting_index = 0;
        while setting_index < slice.len() {
            settings[cursor] = &slice[setting_index];
            cursor += 1;
            setting_index += 1;
        }
        module_index += 1;
    }
    assert!(cursor == SETTING_COUNT);
    settings
};

/// Every key of either Product, in declaration order, computed once so
/// `all()` and `find()` do not re-run [`Product::of_module`] on every scan.
static ALL: LazyLock<[Key; SETTING_COUNT]> = LazyLock::new(|| {
    let mut keys = [Key {
        setting: SETTINGS[0],
        product: Product::Collie,
    }; SETTING_COUNT];
    let mut cursor = 0;
    for entries in MODULES {
        if entries.settings.is_empty() {
            continue;
        }
        let product = Product::of_module(entries.defined_in);
        for _ in entries.settings {
            keys[cursor] = Key {
                setting: SETTINGS[cursor],
                product,
            };
            cursor += 1;
        }
    }
    debug_assert_eq!(cursor, SETTING_COUNT);
    keys
});

/// Every key of either Product, in declaration order.
pub(crate) fn all() -> impl Iterator<Item = Key> {
    ALL.iter().copied()
}

/// The key named `name`.
pub(crate) fn find(name: &str) -> Option<Key> {
    ALL.iter().copied().find(|key| key.setting.name == name)
}

/// The keys whose feature is not built (`Setting::unbuilt`), in the
/// catalog's order, read once: no product code reads one, so a scope that
/// sets one away from its default is refused as it opens (ADR 0083).
static UNBUILT: LazyLock<Vec<(&'static Setting, &'static str)>> = LazyLock::new(|| {
    SETTINGS
        .iter()
        .copied()
        .filter_map(|setting| setting.unbuilt.map(|feature| (setting, feature)))
        .collect()
});

/// Each setting whose feature is not built, with the feature.
pub(crate) fn unbuilt() -> impl Iterator<Item = (&'static Setting, &'static str)> {
    UNBUILT.iter().copied()
}

/// The keys fixed for a Run's life (`Setting::fixed_for_run`), read once.
static FIXED_FOR_RUN: LazyLock<Vec<&'static Setting>> = LazyLock::new(|| {
    SETTINGS
        .iter()
        .copied()
        .filter(|setting| setting.fixed_for_run)
        .collect()
});

/// Whether the key named `name` is fixed for a Run's life (ADRs 0102 and
/// 0120).
pub(crate) fn fixed_for_run(name: &str) -> bool {
    FIXED_FOR_RUN.iter().any(|setting| setting.name == name)
}

/// Every key fixed for a Run's life, in declaration order.
pub(crate) fn fixed_keys() -> impl Iterator<Item = &'static Setting> {
    FIXED_FOR_RUN.iter().copied()
}

/// Each key's catalog default, populated lazily on first read of that key in
/// `.bss` so engine startups pay nothing for keys they never read.
static DEFAULTS: [OnceLock<Value>; SETTING_COUNT] = [const { OnceLock::new() }; SETTING_COUNT];

/// `setting`'s index in [`SETTINGS`], matching by static pointer first and
/// falling back to its key name for `const`-copied `Setting` references.
fn index_of(setting: &Setting) -> usize {
    SETTINGS
        .iter()
        .position(|&entry| std::ptr::eq(entry, setting))
        .or_else(|| SETTINGS.iter().position(|entry| entry.name == setting.name))
        .expect("invariant: every setting is a key of the catalog")
}

/// `setting`'s catalog default.
pub(crate) fn default_of(setting: &Setting) -> &'static Value {
    let index = index_of(setting);
    DEFAULTS[index].get_or_init(SETTINGS[index].default)
}

/// Whether `path` is the first segments of at least one key.
pub(crate) fn is_prefix(path: &str) -> bool {
    SETTINGS.iter().any(|setting| {
        setting
            .name
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// The key closest to `name`, when one is within a third of its length in
/// edits (at least two).
pub(crate) fn closest(name: &str) -> Option<&'static str> {
    nearest(name, SETTINGS.iter().map(|setting| setting.name))
}

/// The name of `candidates` closest to `name`, when one is within a third of
/// its length in edits (at least two).
pub(crate) fn nearest(
    name: &str,
    candidates: impl IntoIterator<Item = &'static str>,
) -> Option<&'static str> {
    let allowed = (name.chars().count() / 3).max(2);
    candidates
        .into_iter()
        .map(|candidate| (distance(name, candidate), candidate))
        .filter(|(edits, _)| *edits <= allowed)
        .min()
        .map(|(_, candidate)| candidate)
}

/// Levenshtein's distance between `left` and `right`, by characters.
fn distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (row, left) in left.chars().enumerate() {
        let mut current = vec![row + 1];
        for (column, right) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left != *right);
            let insertion = current[column] + 1;
            let deletion = previous[column + 1] + 1;
            current.push(substitution.min(insertion).min(deletion));
        }
        previous = current;
    }
    previous[right.len()]
}

/// The protocol version that added the setting `key`, when one has it.
pub fn arrived_in(key: &str) -> Option<goodfetch_protocol::catalog::ProtocolVersion> {
    find(key).map(|found| found.setting.arrived_in)
}
