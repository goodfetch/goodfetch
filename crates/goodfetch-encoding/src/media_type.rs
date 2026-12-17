//! A `Content-Type` value: its essence and charset, and which declaration
//! in a document's own bytes its type reads.

/// Which declaration in its own bytes a document's type reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `text/html`: the `<meta>` prescan, then an XML declaration.
    Html,
    /// An XML type: its XML declaration.
    Xml,
    /// Any other type: none.
    Other,
}

impl Kind {
    /// The kind of the MIME type whose essence is `essence`, lowercase.
    #[must_use]
    pub fn of(essence: &str) -> Self {
        match essence {
            "text/html" => Self::Html,
            "application/xhtml+xml" | "text/xml" | "application/xml" => Self::Xml,
            other if other.ends_with("+xml") => Self::Xml,
            _ => Self::Other,
        }
    }
}

/// The essence of the `Content-Type` value `value`, lowercase, and its
/// `charset` parameter, unquoted.
#[must_use]
pub fn content_type(value: &str) -> (String, Option<&str>) {
    let mut parts = value.split(';');
    let essence = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let charset = parts.find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"'))
    });
    (essence, charset)
}

/// The essences a `Content-Type` names no usable type by, beside an empty one
/// and one with no slash: the body is sniffed instead (ADR 0119).
const UNKNOWN_ESSENCES: [&str; 3] = ["*/*", "unknown/unknown", "application/unknown"];

/// Returns `header` when it names a usable MIME type (`type/subtype` outside
/// `UNKNOWN_ESSENCES`); returns `None` when absent or unusable so the body is
/// sniffed. A declared `application/octet-stream` stays declared.
#[must_use]
pub fn declared_content_type(header: Option<&str>) -> Option<&str> {
    header.filter(|value| {
        let (essence, _) = content_type(value);
        essence.contains('/') && !UNKNOWN_ESSENCES.contains(&essence.as_str())
    })
}

#[cfg(test)]
mod tests;
