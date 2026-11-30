//! Ordered HTTP header list with lower-cased names (issue 1730): preserves
//! insertion order and repeated headers while normalizing every name to ASCII
//! lowercase on insertion so lookups cannot disagree on casing.

/// Ordered HTTP headers whose names are stored in ASCII lowercase.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// An empty header list.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// An empty header list with space reserved for `capacity` entries.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Appends `name` (normalized to ASCII lowercase) and `value`, preserving
    /// insertion order.
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let mut name = name.into();
        name.make_ascii_lowercase();
        self.0.push((name, value.into()));
    }

    /// The first value for `name` (matched ASCII case-insensitively), if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Every value for `name` (matched ASCII case-insensitively), in insertion
    /// order.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Whether any header matches `name` (ASCII case-insensitively).
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Retains only headers for which `keep(name, value)` returns `true`,
    /// preserving order.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        self.0
            .retain(|(name, value)| keep(name.as_str(), value.as_str()));
    }

    /// Number of header entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the list holds no headers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates `(name, value)` pairs in insertion order, names lower-cased.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// The underlying `(lower_cased_name, value)` slice, read-only, for
    /// lower-layer engine interfaces that borrow header slices.
    #[must_use]
    pub fn as_pairs(&self) -> &[(String, String)] {
        &self.0
    }

    /// Consumes the list and returns its `(lower_cased_name, value)` pairs
    /// without allocating or re-lowercasing.
    #[must_use]
    pub fn into_pairs(self) -> Vec<(String, String)> {
        self.0
    }

    /// Builds a [`Headers`] from `pairs` by lower-casing header names in
    /// place, reusing the `Vec` allocation.
    #[must_use]
    pub fn from_pairs(mut pairs: Vec<(String, String)>) -> Self {
        for (name, _) in &mut pairs {
            name.make_ascii_lowercase();
        }
        Self(pairs)
    }

    /// Replaces the value of every existing entry matching `name` (ASCII
    /// case-insensitively) in place without allocating for other headers.
    pub fn replace_in_place(&mut self, name: &str, value: &str) {
        for (header, existing) in &mut self.0 {
            if header.eq_ignore_ascii_case(name) {
                existing.clear();
                existing.push_str(value);
            }
        }
    }

    /// Appends an entry whose `name` is already ASCII lowercase (for moving
    /// entries from another [`Headers`] without re-lowercasing).
    pub(crate) fn push_lowercased(&mut self, name: String, value: String) {
        debug_assert!(name.bytes().all(|byte| !byte.is_ascii_uppercase()));
        self.0.push((name, value));
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Headers {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut headers = Self::with_capacity(iter.size_hint().0);
        for (name, value) in iter {
            headers.push(name, value);
        }
        headers
    }
}

impl<K: Into<String>, V: Into<String>> Extend<(K, V)> for Headers {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        for (name, value) in iter {
            self.push(name, value);
        }
    }
}

impl IntoIterator for Headers {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Headers {
    type Item = (&'a str, &'a str);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (String, String)>,
        fn(&'a (String, String)) -> (&'a str, &'a str),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::Headers;

    #[test]
    fn push_keeps_insertion_order_and_lowercases_names() {
        let mut headers = Headers::new();
        headers.push("User-Agent", "agent/1");
        headers.push("Set-Cookie", "a=1");
        headers.push("Content-Type", "text/html");
        headers.push("SET-COOKIE", "b=2");

        let pairs: Vec<(&str, &str)> = headers.iter().collect();
        assert_eq!(
            pairs,
            vec![
                ("user-agent", "agent/1"),
                ("set-cookie", "a=1"),
                ("content-type", "text/html"),
                ("set-cookie", "b=2"),
            ]
        );
    }

    #[test]
    fn get_is_case_insensitive_and_returns_first_value() {
        let headers: Headers = [
            ("Content-Type", "text/html"),
            ("Set-Cookie", "first=1"),
            ("set-cookie", "second=2"),
        ]
        .into_iter()
        .collect();

        assert_eq!(headers.get("content-type"), Some("text/html"));
        assert_eq!(headers.get("CONTENT-TYPE"), Some("text/html"));
        assert_eq!(headers.get("Content-Type"), Some("text/html"));
        assert_eq!(headers.get("SET-COOKIE"), Some("first=1"));
        assert_eq!(headers.get("x-missing"), None);
    }

    #[test]
    fn all_returns_every_value_of_a_repeated_name_in_order() {
        let headers: Headers = [
            ("Set-Cookie", "a=1"),
            ("X-Other", "ignore"),
            ("set-cookie", "b=2"),
            ("SET-COOKIE", "c=3"),
        ]
        .into_iter()
        .collect();

        let cookies: Vec<&str> = headers.all("Set-Cookie").collect();
        assert_eq!(cookies, vec!["a=1", "b=2", "c=3"]);
        assert_eq!(headers.all("x-missing").count(), 0);
    }
}
