//! Composed Playwright-style locator constructors, composition methods, `all()`,
//! and ergonomic action signatures emitted on Rust's `Page` and `Locator`
//! handles (async and blocking twins; ADRs 0085, 0092 and 0099).

use std::fmt::Write as _;

use super::{MemberModel, Twin, comment, indent};

/// Emits `AsRef` and `From` conversions from `Locator` (async or blocking) to
/// the wire `goodfetch_protocol::page::Locator` so `Filter::has`, `Filter::has_not`
/// and `Locator::drag_to` accept `&Locator` and `Locator` seamlessly.
pub(super) fn locator_trait_impls() -> &'static str {
    "\nimpl AsRef<::goodfetch_protocol::page::Locator> for Locator {\n    fn as_ref(&self) -> &::goodfetch_protocol::page::Locator {\n        self.id()\n    }\n}\n\nimpl From<&Locator> for ::goodfetch_protocol::page::Locator {\n    fn from(locator: &Locator) -> Self {\n        locator.id().clone()\n    }\n}\n\nimpl From<Locator> for ::goodfetch_protocol::page::Locator {\n    fn from(locator: Locator) -> Self {\n        locator.id().clone()\n    }\n}\n"
}

/// Semantic `get_by_*` constructors emitted on `Page` and `blocking::Page`.
pub(super) fn page_members(twin: Twin) -> String {
    let mut out = String::new();
    let constructors: [(&str, &str, &str, &str, &str); 7] = [
        (
            "get_by_role",
            "role: impl Into<crate::ByRole>",
            "role",
            "Matches elements by explicit or implicit WAI-ARIA role and optional accessible name / state filters (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), role.into().into_wire())",
        ),
        (
            "get_by_text",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches the deepest elements whose normalized text matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_text(text.into()))",
        ),
        (
            "get_by_label",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches form controls associated with a `<label>`, `aria-labelledby`, or `aria-label` matching `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_label(text.into()))",
        ),
        (
            "get_by_placeholder",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches elements whose `placeholder` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_placeholder(text.into()))",
        ),
        (
            "get_by_alt_text",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches elements whose `alt` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_alt_text(text.into()))",
        ),
        (
            "get_by_title",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches elements whose `title` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_title(text.into()))",
        ),
        (
            "get_by_test_id",
            "test_id: impl Into<crate::TextMatch>",
            "test_id",
            "Matches elements whose configured `locator.test_id_attribute` (`data-testid` by default) matches `test_id` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::page_by(self.host.id().clone(), crate::locator::by_test_id(test_id.into()))",
        ),
    ];
    for (name, param, arg, doc, wire) in constructors {
        let body = match twin {
            Twin::Async => format!("Locator {{ host: self.host.child({wire}) }}"),
            Twin::Blocking => format!("Locator {{ inner: self.inner.{name}({arg}) }}"),
        };
        let _ = write!(
            out,
            "\n{}    #[must_use]\n    pub fn {name}(&self, {param}) -> Locator {{\n        {body}\n    }}\n",
            indent(&comment(doc)),
        );
    }
    out
}

/// Nested constructors, composition methods (`filter`, `and`, `or`, `first`,
/// `last`, `nth`), and non-waiting `all()` emitted on `Locator` and
/// `blocking::Locator`.
pub(super) fn locator_members(twin: Twin, locator_doc: &str) -> String {
    let mut out = String::new();
    let child_doc = format!(
        "{}\n\nScoped under this locator. Built without a call (ADR 0099).",
        locator_doc.trim()
    );
    let locator_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::child_selector(self.host.id(), selector)) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.locator(selector) }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn locator(&self, selector: impl Into<String>) -> Locator {{\n        {locator_body}\n    }}\n",
        indent(&comment(&child_doc)),
    );

    let constructors: [(&str, &str, &str, &str, &str); 7] = [
        (
            "get_by_role",
            "role: impl Into<crate::ByRole>",
            "role",
            "Matches descendant elements by explicit or implicit WAI-ARIA role and optional accessible name / state filters (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), role.into().into_wire())",
        ),
        (
            "get_by_text",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches descendant elements whose normalized text matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_text(text.into()))",
        ),
        (
            "get_by_label",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches descendant form controls associated with a label matching `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_label(text.into()))",
        ),
        (
            "get_by_placeholder",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches descendant elements whose `placeholder` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_placeholder(text.into()))",
        ),
        (
            "get_by_alt_text",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches descendant elements whose `alt` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_alt_text(text.into()))",
        ),
        (
            "get_by_title",
            "text: impl Into<crate::TextMatch>",
            "text",
            "Matches descendant elements whose `title` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_title(text.into()))",
        ),
        (
            "get_by_test_id",
            "test_id: impl Into<crate::TextMatch>",
            "test_id",
            "Matches descendant elements whose configured `locator.test_id_attribute` matches `test_id` (ADR 0085). Built without a call (ADR 0099).",
            "crate::locator::child_by(self.host.id(), crate::locator::by_test_id(test_id.into()))",
        ),
    ];
    for (name, param, arg, doc, wire) in constructors {
        let body = match twin {
            Twin::Async => format!("Locator {{ host: self.host.child({wire}) }}"),
            Twin::Blocking => format!("Locator {{ inner: self.inner.{name}({arg}) }}"),
        };
        let _ = write!(
            out,
            "\n{}    #[must_use]\n    pub fn {name}(&self, {param}) -> Locator {{\n        {body}\n    }}\n",
            indent(&comment(doc)),
        );
    }

    locator_composition_members(&mut out, twin);
    out
}

fn locator_composition_members(out: &mut String, twin: Twin) {
    // Composition steps: filter, and, or, first, last, nth.
    let filter_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_filter(self.host.id(), filter)) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.filter(filter) }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn filter(&self, filter: crate::Filter) -> Locator {{\n        {filter_body}\n    }}\n",
        indent(&comment(
            "Narrows this locator by text, descendant locator, or visibility, resolved in the engine (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    let and_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_and(self.host.id(), locator.id())) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.and(&locator.inner) }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn and(&self, locator: &Locator) -> Locator {{\n        {and_body}\n    }}\n",
        indent(&comment(
            "Keeps only elements matched by both this locator and `locator` (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    let or_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_or(self.host.id(), locator.id())) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.or(&locator.inner) }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn or(&self, locator: &Locator) -> Locator {{\n        {or_body}\n    }}\n",
        indent(&comment(
            "Matches elements from either this locator or `locator`, in document order without duplicates (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    let first_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_first(self.host.id())) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.first() }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn first(&self) -> Locator {{\n        {first_body}\n    }}\n",
        indent(&comment(
            "Opts out of strictness: picks the first matching element (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    let last_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_last(self.host.id())) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.last() }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn last(&self) -> Locator {{\n        {last_body}\n    }}\n",
        indent(&comment(
            "Opts out of strictness: picks the last matching element (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    let nth_body = match twin {
        Twin::Async => {
            "Locator { host: self.host.child(crate::locator::with_nth(self.host.id(), index)) }"
        }
        Twin::Blocking => "Locator { inner: self.inner.nth(index) }",
    };
    let _ = write!(
        out,
        "\n{}    #[must_use]\n    pub fn nth(&self, index: i64) -> Locator {{\n        {nth_body}\n    }}\n",
        indent(&comment(
            "Opts out of strictness: picks the zero-based `index`-th matching element, negative counting from the end (ADR 0085). Built without a call (ADR 0099)."
        )),
    );

    // Non-waiting `all()`: returns `Query<Vec<Locator>, LocatorQueryParams>`, taking no timeout.
    let all_doc = "Answers immediately, without waiting, one `Locator` per currently matching element (in one `locator.count` round trip). Takes no timeout (ADR 0085).\n\n# Errors\n\nOnce sent, `closed` when its handle or the Connection is closed, the engine's error, and `internal` when its answer does not fit its type.";
    let all_method = match twin {
        Twin::Async => {
            "    pub fn all(&self) -> crate::Query<Vec<Locator>, ::goodfetch_protocol::page::LocatorQueryParams> {\n        let base = self.clone();\n        self.count().map(move |count| {\n            (0..count)\n                .map(|index| base.nth(i64::try_from(index).unwrap_or(i64::MAX)))\n                .collect()\n        })\n    }\n"
        }
        Twin::Blocking => {
            "    pub fn all(&self) -> crate::blocking::Query<Vec<Locator>, ::goodfetch_protocol::page::LocatorQueryParams> {\n        crate::blocking::Query::new(\n            self.inner\n                .all()\n                .map(|items| items.into_iter().map(|inner| Locator { inner }).collect()),\n            self.inner.host.runtime(),\n        )\n    }\n"
        }
    };
    let _ = write!(out, "\n{}{all_method}", indent(&comment(all_doc)));
}

/// Overrides ergonomic parameter types on generated `Locator` operations
/// (`drag_to`, `fill`, `press_sequentially`, `select_option`) when the
/// catalog has composed locators.
pub(super) fn override_member(member: &MemberModel, twin: Twin) -> Option<String> {
    let mut out = String::new();
    match member.method.as_str() {
        "locator.drag_to" => {
            let _ = write!(out, "\n{}", indent(&member.doc));
            let _ = writeln!(
                out,
                "    pub fn drag_to(&self, target: impl Into<::goodfetch_protocol::page::Locator>) -> {} {{",
                member.returns(twin)
            );
            match twin {
                Twin::Async => {
                    if let Some(warning) = &member.warning {
                        let _ = writeln!(out, "        {warning}");
                    }
                    out.push_str(
                        "        self.host.call(\n            \"locator.drag_to\",\n            ::goodfetch_protocol::page::actions::DragToParams {\n                locator: self.host.id().clone(),\n                target: target.into(),\n                force: None,\n            },\n        )\n    }\n",
                    );
                }
                Twin::Blocking => {
                    out.push_str(
                        "        crate::blocking::Call::new(self.inner.drag_to(target), self.inner.host.runtime())\n    }\n",
                    );
                }
            }
            Some(out)
        }
        "locator.fill" => {
            let _ = write!(out, "\n{}", indent(&member.doc));
            let _ = writeln!(
                out,
                "    pub fn fill(&self, value: impl Into<crate::TextInput>) -> {} {{",
                member.returns(twin)
            );
            match twin {
                Twin::Async => {
                    if let Some(warning) = &member.warning {
                        let _ = writeln!(out, "        {warning}");
                    }
                    out.push_str(
                        "        let (value, secret) = value.into().into_wire();\n        self.host.call(\n            \"locator.fill\",\n            ::goodfetch_protocol::page::FillParams {\n                locator: self.host.id().clone(),\n                value,\n                secret,\n                force: None,\n            },\n        )\n    }\n",
                    );
                }
                Twin::Blocking => {
                    out.push_str(
                        "        crate::blocking::Call::new(self.inner.fill(value), self.inner.host.runtime())\n    }\n",
                    );
                }
            }
            Some(out)
        }
        "locator.press_sequentially" => {
            let _ = write!(out, "\n{}", indent(&member.doc));
            let _ = writeln!(
                out,
                "    pub fn press_sequentially(&self, text: impl Into<crate::TextInput>) -> {} {{",
                member.returns(twin)
            );
            match twin {
                Twin::Async => {
                    if let Some(warning) = &member.warning {
                        let _ = writeln!(out, "        {warning}");
                    }
                    out.push_str(
                        "        let (text, secret) = text.into().into_wire();\n        self.host.call(\n            \"locator.press_sequentially\",\n            ::goodfetch_protocol::page::actions::PressSequentiallyParams {\n                locator: self.host.id().clone(),\n                text,\n                secret,\n                delay: None,\n                force: None,\n            },\n        )\n    }\n",
                    );
                }
                Twin::Blocking => {
                    out.push_str(
                        "        crate::blocking::Call::new(self.inner.press_sequentially(text), self.inner.host.runtime())\n    }\n",
                    );
                }
            }
            Some(out)
        }
        "locator.select_option" => {
            let _ = write!(out, "\n{}", indent(&member.doc));
            let _ = writeln!(
                out,
                "    pub fn select_option(&self, values: impl Into<crate::SelectOptions>) -> {} {{",
                member.returns(twin)
            );
            match twin {
                Twin::Async => {
                    if let Some(warning) = &member.warning {
                        let _ = writeln!(out, "        {warning}");
                    }
                    out.push_str(
                        "        let call: crate::Call<\n            ::goodfetch_protocol::page::actions::SelectedOptions,\n            ::goodfetch_protocol::page::actions::SelectOptionParams,\n        > = self.host.call(\n            \"locator.select_option\",\n            ::goodfetch_protocol::page::actions::SelectOptionParams {\n                locator: self.host.id().clone(),\n                values: values.into().into_vec(),\n                force: None,\n            },\n        );\n        call.map(|result| result.values)\n    }\n",
                    );
                }
                Twin::Blocking => {
                    out.push_str(
                        "        crate::blocking::Call::new(self.inner.select_option(values), self.inner.host.runtime())\n    }\n",
                    );
                }
            }
            Some(out)
        }
        _ => None,
    }
}
