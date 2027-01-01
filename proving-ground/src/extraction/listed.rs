//! Handwritten Extraction collections. The index and expected Records use
//! the listed path, even when the page itself is served after a redirect.

use std::fmt::Write as _;
use std::sync::LazyLock;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::task::{Expected, Record};

pub(super) struct Collection {
    pub(super) ordinal: u32,
    pub(super) index: &'static str,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    pub(super) format: Format,
    pub(super) pages: LazyLock<Vec<ListedPage>>,
}

pub(super) enum Format {
    Markup,
    Json,
}

pub(super) struct ListedPage {
    pub(super) path: String,
    pub(super) moves_to: Option<String>,
    pub(super) html: String,
    pub(super) fields: Record,
}

pub(super) fn read<T: DeserializeOwned>(
    source: &str,
    page: impl Fn(T) -> ListedPage,
) -> Vec<ListedPage> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Pages<T> {
        pages: Vec<T>,
    }

    let pages: Pages<T> = toml::from_str(source)
        .expect("invariant: the committed Extraction pages parse, which the tests check");
    pages.pages.into_iter().map(page).collect()
}

impl Collection {
    pub(super) fn page(&self, path: &str) -> Option<String> {
        if path == self.index {
            return Some(self.index_html());
        }
        let path = path.strip_prefix(self.index)?.strip_prefix('/')?;
        self.pages
            .iter()
            .find(|page| page.moves_to.as_deref().unwrap_or(&page.path) == path)
            .map(|page| page.html.clone())
    }

    pub(super) fn moved(&self, path: &str) -> Option<String> {
        let path = path.strip_prefix(self.index)?.strip_prefix('/')?;
        let page = self.pages.iter().find(|page| page.path == path)?;
        page.moves_to
            .as_ref()
            .map(|to| format!("{}/{to}", self.index))
    }

    fn index_html(&self) -> String {
        let mut html = format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n</head>\n<body>\n<ul>\n",
            self.title,
        );
        for page in self.pages.iter() {
            writeln!(
                html,
                "<li><a href=\"{}/{path}\">{path}</a></li>",
                self.index,
                path = page.path
            )
            .expect("invariant: writing to a String succeeds");
        }
        html.push_str("</ul>\n</body>\n</html>\n");
        html
    }

    pub(super) fn expected(&self, origin: &str) -> Expected {
        let records = self
            .pages
            .iter()
            .map(|page| {
                let mut fields = match self.format {
                    Format::Markup => page.fields.clone(),
                    Format::Json => page
                        .fields
                        .iter()
                        .map(|(&key, value)| {
                            (key, value.replace("{origin}", origin).trim().to_owned())
                        })
                        .collect(),
                };
                fields.insert("id", format!("{}/{}", self.index, page.path));
                fields
            })
            .collect();
        Expected {
            markdown_site: matches!(self.format, Format::Markup).then_some(super::HOST),
            ..Expected::records(records)
        }
    }
}
