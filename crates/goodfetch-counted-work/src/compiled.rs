//! Bounded compilation cache shared by clones of one engine's
//! [`crate::CountedWork`].

use std::any::Any;
use std::sync::{Arc, OnceLock};

use moka::Equivalent;

/// The most selectors the cache keeps: well above the 613 B1's default
/// Filter lists compile for a Run, and the few dozen the engine's own readers
/// and a Run's fields and handlers hold. A selector takes about a kilobyte,
/// so they stay under about 16 MB.
pub(crate) const CAPACITY: u64 = 16_384;

/// The most regular expressions, apart the most globs, and apart the most
/// built values, the cache keeps: a Run's fields, Scope and Payload rules
/// hold a few dozen, and its fields a few locales and `XPath` locators.
const PATTERN_CAPACITY: u64 = 1_024;

/// A compilation's key: the Clean-up rules' digest for one of their
/// selectors, or the type of a built value, and its text.
#[derive(Debug, Hash, PartialEq, Eq)]
struct Key {
    rules: Option<Box<str>>,
    text: Box<str>,
}

/// A [`Key`] borrowed for a lookup, so a hit allocates nothing. Its derived
/// hash is the key's, field for field.
#[derive(Hash)]
struct Lookup<'a> {
    rules: Option<&'a str>,
    text: &'a str,
}

impl Equivalent<Key> for Lookup<'_> {
    fn equivalent(&self, key: &Key) -> bool {
        self.rules == key.rules.as_deref() && self.text == &*key.text
    }
}

impl Lookup<'_> {
    fn owned(&self) -> Key {
        Key {
            rules: self.rules.map(Box::from),
            text: Box::from(self.text),
        }
    }
}

/// One kind's part of the cache: what its counted function answered for
/// each text kept, in a cache of at most `capacity` it builds for the first
/// text asked for.
pub(crate) struct Part<V> {
    capacity: u64,
    cache: OnceLock<moka::sync::Cache<Key, V>>,
}

impl<V: Clone + Send + Sync + 'static> Part<V> {
    const fn bounded(capacity: u64) -> Self {
        Self {
            capacity,
            cache: OnceLock::new(),
        }
    }

    /// What `compile` answers for `lookup`, compiled only when it is not
    /// kept, then kept. Two threads that miss the same text at once compile
    /// it once.
    fn kept(&self, lookup: &Lookup<'_>, compile: impl FnOnce() -> V) -> V {
        let cache = self
            .cache
            .get_or_init(|| moka::sync::Cache::new(self.capacity));
        if let Some(kept) = cache.get(lookup) {
            return kept;
        }
        cache.get_with(lookup.owned(), compile)
    }

    /// How many it keeps, as its cache counted them last; `None` before its
    /// first text built the cache.
    pub(crate) fn count(&self) -> Option<u64> {
        self.cache.get().map(moka::sync::Cache::entry_count)
    }

    /// How many it keeps now, its evictions done; none before its first
    /// text.
    #[cfg(test)]
    fn len(&self) -> u64 {
        self.cache.get().map_or(0, |cache| {
            cache.run_pending_tasks();
            cache.entry_count()
        })
    }
}

/// The engine's bounded cache of compiled selectors, regular expressions,
/// globs and built values, shared by every clone of one engine's
/// [`crate::CountedWork`].
pub(crate) struct Compiled {
    pub(crate) selectors: Part<Option<dom_query::Matcher>>,
    pub(crate) regexes: Part<Result<regex::Regex, regex::Error>>,
    pub(crate) globs: Part<Result<glob::Pattern, Arc<glob::PatternError>>>,
    built: Part<Option<Arc<dyn Any + Send + Sync>>>,
}

impl Default for Compiled {
    fn default() -> Self {
        Self {
            selectors: Part::bounded(CAPACITY),
            regexes: Part::bounded(PATTERN_CAPACITY),
            globs: Part::bounded(PATTERN_CAPACITY),
            built: Part::bounded(PATTERN_CAPACITY),
        }
    }
}

// Each part as how many it keeps, or `None` while its cache is not built.
impl std::fmt::Debug for Compiled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Compiled")
            .field("selectors", &self.selectors.count())
            .field("regexes", &self.regexes.count())
            .field("globs", &self.globs.count())
            .field("built", &self.built.count())
            .finish()
    }
}

impl Compiled {
    /// The selector `text`, of the Clean-up rules of the digest `rules` when
    /// some, as `compile` answers it.
    pub(crate) fn selector(
        &self,
        rules: Option<&str>,
        text: &str,
        compile: impl FnOnce() -> Option<dom_query::Matcher>,
    ) -> Option<dom_query::Matcher> {
        self.selectors.kept(&Lookup { rules, text }, compile)
    }

    /// The regular expression `text`, as `compile` answers it.
    pub(crate) fn regex(
        &self,
        text: &str,
        compile: impl FnOnce() -> Result<regex::Regex, regex::Error>,
    ) -> Result<regex::Regex, regex::Error> {
        self.regexes.kept(&Lookup { rules: None, text }, compile)
    }

    /// The glob `text`, as `compile` answers it.
    pub(crate) fn glob(
        &self,
        text: &str,
        compile: impl FnOnce() -> Result<glob::Pattern, glob::PatternError>,
    ) -> Result<glob::Pattern, Arc<glob::PatternError>> {
        self.globs.kept(&Lookup { rules: None, text }, || {
            compile().map_err(Arc::new)
        })
    }

    /// The value of type `T` built of `text`, as `build` answers it, kept
    /// apart from another type's of the same text.
    pub(crate) fn built<T: Send + Sync + 'static>(
        &self,
        text: &str,
        build: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        let lookup = Lookup {
            rules: Some(std::any::type_name::<T>()),
            text,
        };
        self.built
            .kept(&lookup, || {
                build().map(|built| Arc::new(built) as Arc<dyn Any + Send + Sync>)
            })
            .map(|built| {
                Arc::downcast(built).expect("invariant: a value is kept under its own type's name")
            })
    }

    /// How many selectors it keeps now, its evictions done.
    #[cfg(test)]
    pub(crate) fn selectors(&self) -> u64 {
        self.selectors.len()
    }
}
