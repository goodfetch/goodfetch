//! Numeric routes in the local Proving ground. Plain page numbers have
//! a unique spelling. Numbered identifiers keep their fixed-width padding.

use std::ops::RangeInclusive;

pub(crate) fn canonical_number(text: &str) -> Option<u64> {
    let number = text.parse::<u64>().ok()?;
    (number.to_string() == text).then_some(number)
}

pub(crate) struct NumberedId {
    prefix: &'static str,
    digits: usize,
}

impl NumberedId {
    pub(crate) const fn new(prefix: &'static str, digits: usize) -> Self {
        Self { prefix, digits }
    }

    pub(crate) fn format(&self, number: u64) -> String {
        format!("{}{number:0width$}", self.prefix, width = self.digits)
    }

    pub(crate) fn parse(&self, id: &str, range: RangeInclusive<u64>) -> Option<u64> {
        let text = id.strip_prefix(self.prefix)?;
        if text.len() != self.digits || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let number = text.parse().ok()?;
        range.contains(&number).then_some(number)
    }
}
