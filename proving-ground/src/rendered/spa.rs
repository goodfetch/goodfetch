//! Deterministic single-page-application bundle parse and DOM hydration fixture
//! on `rendered.test` (Spec #4661 / Ticket #4695).
//!
//! Serves an unhydrated HTML shell at `/spa` and `/spa/items/<id>`, an external
//! ES2020 JavaScript bundle (`/spa/bundle.js`, >64 KiB of real parseable VDOM,
//! reactive store, router, and 64 actively bootstrapped component modules), a
//! stylesheet (`/spa/app.css`), and seed-derived JSON hydration APIs
//! (`/api/spa/bootstrap` with 120 items and `/api/spa/items/<id>`). Strictly
//! non-antibot and deterministic from the seed alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use hyper::StatusCode;
use hyper::body::Bytes;
use serde::Serialize;

use crate::exchange::Reply;
use crate::generator;

/// Generator family place shared with `rendered.rs`; `SPA_PLACE` partitions the
/// SPA corpus into a disjoint 4-element address space so existing `rendered/1`
/// and `rendered/2` data and task digests never change.
const FAMILY_PLACE: u64 = 2;
const SPA_PLACE: u64 = 100;

const SPA_ITEMS: u64 = 120;
const SPA_MODULES: usize = 64;
const RELATED_COUNT: usize = 3;

const ADJECTIVE_PLACE: u64 = 1;
const NOUN_PLACE: u64 = 2;
const CATEGORY_PLACE: u64 = 3;
const PRICE_PLACE: u64 = 4;
const RATING_PLACE: u64 = 5;
const REVIEWS_PLACE: u64 = 6;
const STOCK_PLACE: u64 = 7;
const MATERIAL_PLACE: u64 = 8;
const FINISH_PLACE: u64 = 9;
const USE_CASE_PLACE: u64 = 10;
const TAGS_PLACE: u64 = 11;
const WEIGHT_PLACE: u64 = 12;
const WARRANTY_PLACE: u64 = 13;
const RELATED_PLACE: u64 = 14;

const ADJECTIVES: [&str; 16] = [
    "Alpine",
    "Bespoke",
    "Cobalt",
    "Drafting",
    "Ebonized",
    "Fluted",
    "Granite",
    "Harbor",
    "Ivory",
    "Joined",
    "Kiln",
    "Lattice",
    "Mineral",
    "Nordic",
    "Ochre",
    "Precision",
];

const NOUNS: [&str; 16] = [
    "Bookcase",
    "Cabinet",
    "Credenza",
    "Desk",
    "Drafting Table",
    "Fixture",
    "Lamp",
    "Lounger",
    "Organizer",
    "Pendant",
    "Planter",
    "Sconce",
    "Shelving",
    "Sideboard",
    "Stool",
    "Workbench",
];

const CATEGORIES: [&str; 6] = [
    "Furniture",
    "Lighting",
    "Seating",
    "Storage",
    "Textiles",
    "Workspace",
];

const MATERIALS: [&str; 8] = [
    "ash wood",
    "anodized aluminum",
    "brushed brass",
    "cast stoneware",
    "merino felt",
    "powdered steel",
    "tempered glass",
    "white oak",
];

const FINISHES: [&str; 8] = [
    "chamfered",
    "hand-oiled",
    "honed",
    "matte",
    "micro-textured",
    "raw",
    "satin",
    "waxed",
];

const USE_CASES: [&str; 8] = [
    "compact studio desks",
    "daily workshop service",
    "long-form reading rooms",
    "modular living layouts",
    "multi-monitor benches",
    "quiet architectural interiors",
    "shared library tables",
    "sunlit gallery spaces",
];

const TAGS: [&str; 12] = [
    "archival",
    "compact",
    "durable",
    "ergonomic",
    "flat-pack",
    "hand-finished",
    "low-glare",
    "modular",
    "recyclable",
    "repairable",
    "stackable",
    "tool-free",
];

const SPA_STYLESHEET: &str = r#":root {
  --bg: #f6f7f9;
  --surface: #ffffff;
  --ink: #14181f;
  --muted: #526071;
  --border: #d8dee6;
  --accent: #1d4ed8;
}
* { box-sizing: border-box; }
body { margin: 0; font-family: system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--ink); line-height: 1.45; }
#spa-root { max-width: 1200px; margin: 0 auto; padding: 24px 20px 48px; }
.spa-header { display: flex; flex-direction: column; gap: 12px; margin-bottom: 18px; }
.spa-controls { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
.spa-facets { display: flex; flex-wrap: wrap; gap: 6px; }
.spa-facet { border: 1px solid var(--border); background: var(--surface); padding: 6px 12px; border-radius: 999px; cursor: pointer; font-size: 13px; }
.spa-facet[aria-pressed="true"] { background: var(--accent); color: #ffffff; border-color: var(--accent); }
.spa-search, .spa-sort { border: 1px solid var(--border); background: var(--surface); padding: 6px 10px; border-radius: 6px; font-size: 13px; }
.spa-summary { display: flex; flex-wrap: wrap; gap: 16px; background: var(--surface); border: 1px solid var(--border); border-radius: 8px; padding: 12px 16px; margin-bottom: 18px; font-size: 14px; }
.spa-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(260px, 1fr)); gap: 14px; }
.spa-card { background: var(--surface); border: 1px solid var(--border); border-radius: 10px; padding: 14px; display: flex; flex-direction: column; gap: 8px; }
.spa-card-title { margin: 0; font-size: 16px; }
.spa-card-title a { color: var(--ink); text-decoration: none; }
.spa-card-title a:hover { color: var(--accent); text-decoration: underline; }
.spa-card-meta { display: flex; justify-content: space-between; font-size: 12px; color: var(--muted); }
.spa-card-price { margin: 0; font-weight: 700; font-size: 15px; }
.spa-card-rating { margin: 0; font-size: 13px; color: var(--muted); }
.spa-card-description { margin: 0; font-size: 13px; color: var(--muted); }
.spa-card-tags { list-style: none; display: flex; flex-wrap: wrap; gap: 4px; padding: 0; margin: 0; }
.spa-tag { font-size: 11px; background: #eef2ff; color: #1e3a8a; padding: 2px 7px; border-radius: 4px; }
.spa-card-tier { font-size: 11px; color: var(--muted); }
.spa-detail { background: var(--surface); border: 1px solid var(--border); border-radius: 10px; padding: 24px; max-width: 720px; }
.spa-detail-specs { display: grid; grid-template-columns: max-content 1fr; gap: 6px 16px; margin: 16px 0; }
.spa-detail-specs dt { font-weight: 600; color: var(--muted); }
.spa-detail-specs dd { margin: 0; }
.spa-footer { margin-top: 24px; font-size: 12px; color: var(--muted); }
.spa-skeleton { padding: 32px; background: var(--surface); border: 1px dashed var(--border); border-radius: 8px; color: var(--muted); }
"#;

const SPA_CORE_RUNTIME: &str = r#"(() => {
  "use strict";

  function fnv1aHex(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i += 1) {
      hash ^= text.charCodeAt(i);
      hash = Math.imul(hash, 0x01000193) >>> 0;
    }
    return hash.toString(16).padStart(8, "0");
  }

  function flattenChildren(input, out) {
    for (let i = 0; i < input.length; i += 1) {
      const child = input[i];
      if (child === null || child === undefined || child === false) {
        continue;
      }
      if (Array.isArray(child)) {
        flattenChildren(child, out);
      } else {
        out.push(child);
      }
    }
    return out;
  }

  function h(tag, props, ...rawChildren) {
    return {
      tag,
      props: props || null,
      children: flattenChildren(rawChildren, []),
    };
  }

  function renderNode(vnode) {
    if (typeof vnode === "string" || typeof vnode === "number") {
      return document.createTextNode(String(vnode));
    }
    const el = document.createElement(vnode.tag);
    if (vnode.props !== null) {
      const keys = Object.keys(vnode.props);
      for (let i = 0; i < keys.length; i += 1) {
        const key = keys[i];
        const value = vnode.props[key];
        if (value === null || value === undefined || value === false) {
          continue;
        }
        if (key === "className") {
          el.className = String(value);
        } else if (key === "dataset") {
          const dataKeys = Object.keys(value);
          for (let j = 0; j < dataKeys.length; j += 1) {
            el.dataset[dataKeys[j]] = String(value[dataKeys[j]]);
          }
        } else if (key.startsWith("on") && typeof value === "function") {
          el.addEventListener(key.slice(2).toLowerCase(), value);
        } else if (key === "value" && ("value" in el)) {
          el.value = String(value);
        } else {
          el.setAttribute(key, value === true ? "" : String(value));
        }
      }
    }
    for (let i = 0; i < vnode.children.length; i += 1) {
      el.appendChild(renderNode(vnode.children[i]));
    }
    return el;
  }

  function hydrateRoot(container, vnode) {
    const fragment = document.createDocumentFragment();
    fragment.appendChild(renderNode(vnode));
    container.replaceChildren(fragment);
  }

  class ModuleRegistry {
    constructor() {
      this.entries = [];
      this.byName = new Map();
    }

    register(name, factory) {
      const instance = factory();
      this.entries.push(instance);
      this.byName.set(name, instance);
      return instance;
    }

    evaluate(item, index) {
      const mod = this.entries[index % this.entries.length];
      return mod.analyze(item);
    }

    count() {
      return this.entries.length;
    }
  }

  const registry = new ModuleRegistry();
"#;

const SPA_APP_ENTRYPOINT: &str = r#"
  function createStore(initial) {
    let state = Object.assign({}, initial);
    const listeners = [];
    return {
      getState() {
        return state;
      },
      setState(patch) {
        state = Object.assign({}, state, patch);
        for (let i = 0; i < listeners.length; i += 1) {
          listeners[i](state);
        }
      },
      subscribe(listener) {
        listeners.push(listener);
      },
    };
  }

  function selectVisibleItems(state) {
    const needle = state.query.trim().toLowerCase();
    const filtered = state.items.filter((item) => {
      if (state.activeCategory !== "all" && item.category !== state.activeCategory) {
        return false;
      }
      if (needle.length === 0) {
        return true;
      }
      const haystack = [
        item.id,
        item.sku,
        item.name,
        item.category,
        item.description,
        item.tags.join(" "),
      ].join(" ").toLowerCase();
      return haystack.indexOf(needle) !== -1;
    });

    const sorted = filtered.slice();
    sorted.sort((left, right) => {
      if (state.sortBy === "price-asc") {
        return (left.price_cents - right.price_cents) || left.id.localeCompare(right.id);
      }
      if (state.sortBy === "price-desc") {
        return (right.price_cents - left.price_cents) || left.id.localeCompare(right.id);
      }
      if (state.sortBy === "rating-desc") {
        return (Number(right.rating) - Number(left.rating)) || left.id.localeCompare(right.id);
      }
      return left.id.localeCompare(right.id);
    });
    return sorted;
  }

  function computeCatalogSummary(items) {
    let inStock = 0;
    let totalCents = 0;
    const digestParts = [];
    for (let i = 0; i < items.length; i += 1) {
      const item = items[i];
      if (item.in_stock) {
        inStock += 1;
      }
      totalCents += item.price_cents;
      digestParts.push(
        item.id + ":" + item.sku + ":" + item.name + ":" + item.price + ":" + item.category + ":" + item.tierCode
      );
    }
    const meanCents = items.length > 0 ? Math.round(totalCents / items.length) : 0;
    return {
      count: items.length,
      inStock,
      meanPrice: (meanCents / 100).toFixed(2),
      checksum: fnv1aHex(digestParts.join("|")),
    };
  }

  function renderCatalogApp(root, store) {
    const state = store.getState();
    const visible = selectVisibleItems(state);
    const allSummary = computeCatalogSummary(state.items);
    const visibleSummary = computeCatalogSummary(visible);

    const facetButtons = [
      h(
        "button",
        {
          type: "button",
          className: "spa-facet",
          "aria-pressed": state.activeCategory === "all" ? "true" : "false",
          dataset: { category: "all" },
          onClick: () => store.setState({ activeCategory: "all" }),
        },
        "All (" + state.items.length + ")"
      ),
      ...state.categories.map((entry) =>
        h(
          "button",
          {
            type: "button",
            className: "spa-facet",
            "aria-pressed": state.activeCategory === entry.name ? "true" : "false",
            dataset: { category: entry.name },
            onClick: () => store.setState({ activeCategory: entry.name }),
          },
          entry.name + " (" + entry.count + ")"
        )
      ),
    ];

    const cards = visible.map((item) =>
      h(
        "article",
        {
          className: "spa-card",
          dataset: {
            id: item.id,
            sku: item.sku,
            category: item.category,
            priceCents: item.price_cents,
            tier: item.tierCode,
          },
        },
        h(
          "h2",
          { className: "spa-card-title" },
          h("a", { className: "spa-item-link", href: item.url }, item.name)
        ),
        h(
          "div",
          { className: "spa-card-meta" },
          h("span", { className: "spa-sku" }, item.sku),
          h("span", { className: "spa-category" }, item.category)
        ),
        h(
          "p",
          { className: "spa-card-price", dataset: { price: item.price } },
          "$" + item.price
        ),
        h(
          "p",
          { className: "spa-card-rating", dataset: { rating: item.rating } },
          item.rating + " / 5 (" + item.reviews + " reviews)"
        ),
        h("p", { className: "spa-card-description" }, item.description),
        h(
          "ul",
          { className: "spa-card-tags" },
          item.tags.map((tag) => h("li", { className: "spa-tag" }, tag))
        ),
        h(
          "span",
          { className: "spa-card-tier" },
          item.tierLabel + " \u00b7 score " + item.qualityScore
        )
      )
    );

    const tree = h(
      "div",
      { className: "spa-app", dataset: { view: "catalog" } },
      h(
        "header",
        { className: "spa-header" },
        h("h1", { className: "spa-title" }, "Rendered SPA Catalog"),
        h(
          "div",
          { className: "spa-controls" },
          h("div", { className: "spa-facets", role: "group", "aria-label": "Categories" }, facetButtons),
          h("input", {
            type: "search",
            className: "spa-search",
            placeholder: "Filter catalog",
            "aria-label": "Filter catalog",
            value: state.query,
            onInput: (event) => store.setState({ query: event.target.value }),
          }),
          h(
            "select",
            {
              className: "spa-sort",
              "aria-label": "Sort items",
              value: state.sortBy,
              onChange: (event) => store.setState({ sortBy: event.target.value }),
            },
            h("option", { value: "id" }, "Default order"),
            h("option", { value: "price-asc" }, "Price: low to high"),
            h("option", { value: "price-desc" }, "Price: high to low"),
            h("option", { value: "rating-desc" }, "Highest rated")
          )
        )
      ),
      h(
        "section",
        {
          className: "spa-summary",
          dataset: {
            visibleCount: visibleSummary.count,
            totalCount: allSummary.count,
            checksum: visibleSummary.checksum,
          },
        },
        h("span", { className: "spa-summary-count" }, "Showing " + visibleSummary.count + " of " + allSummary.count + " items"),
        h("span", { className: "spa-summary-stock" }, "In stock: " + visibleSummary.inStock),
        h("span", { className: "spa-summary-mean" }, "Mean price: $" + visibleSummary.meanPrice),
        h("span", { className: "spa-summary-checksum" }, "Digest: " + visibleSummary.checksum)
      ),
      h("div", { className: "spa-grid" }, cards),
      h(
        "footer",
        {
          className: "spa-footer",
          dataset: {
            modulesLoaded: registry.count(),
            renderedItems: visible.length,
          },
        },
        "Hydrated " + visible.length + " items across " + registry.count() + " SPA modules."
      )
    );

    hydrateRoot(root, tree);
    root.dataset.hydrated = "true";
    root.dataset.itemCount = String(allSummary.count);
    root.dataset.visibleCount = String(visibleSummary.count);
    root.dataset.checksum = visibleSummary.checksum;
    root.dataset.modules = String(registry.count());
    document.documentElement.dataset.spaState = "ready";
    window.__SPA_READY__ = {
      route: state.route,
      modules: registry.count(),
      itemCount: allSummary.count,
      visibleCount: visibleSummary.count,
      checksum: visibleSummary.checksum,
    };
  }

  function renderDetailApp(root, item) {
    const enriched = Object.assign({}, item, registry.evaluate(item, Number(item.id.slice(2)) - 1));
    const checksum = fnv1aHex(
      [
        enriched.id,
        enriched.sku,
        enriched.name,
        enriched.price,
        enriched.category,
        enriched.specs.material,
        enriched.specs.finish,
        enriched.tierCode,
      ].join("|")
    );

    const tree = h(
      "div",
      { className: "spa-app", dataset: { view: "detail" } },
      h(
        "article",
        {
          className: "spa-detail",
          dataset: {
            id: enriched.id,
            sku: enriched.sku,
            category: enriched.category,
            tier: enriched.tierCode,
          },
        },
        h("h1", { className: "spa-detail-name" }, enriched.name),
        h(
          "div",
          { className: "spa-card-meta" },
          h("span", { className: "spa-detail-sku" }, enriched.sku),
          h("span", { className: "spa-detail-category" }, enriched.category)
        ),
        h(
          "p",
          { className: "spa-detail-price", dataset: { price: enriched.price } },
          "$" + enriched.price
        ),
        h(
          "p",
          { className: "spa-detail-rating", dataset: { rating: enriched.rating } },
          enriched.rating + " / 5 (" + enriched.reviews + " reviews)"
        ),
        h("p", { className: "spa-detail-description" }, enriched.description),
        h(
          "dl",
          { className: "spa-detail-specs" },
          h("dt", null, "Material"),
          h("dd", { className: "spa-spec-material" }, enriched.specs.material),
          h("dt", null, "Finish"),
          h("dd", { className: "spa-spec-finish" }, enriched.specs.finish),
          h("dt", null, "Weight"),
          h("dd", { className: "spa-spec-weight" }, enriched.specs.weight_grams + " g"),
          h("dt", null, "Warranty"),
          h("dd", { className: "spa-spec-warranty" }, enriched.specs.warranty_months + " months"),
          h("dt", null, "Availability"),
          h("dd", { className: "spa-spec-stock" }, enriched.in_stock ? "In stock" : "Backordered")
        ),
        h("h2", null, "Related items"),
        h(
          "ul",
          { className: "spa-related" },
          enriched.related.map((rel) =>
            h("li", null, h("a", { className: "spa-item-link", href: rel.url }, rel.name))
          )
        ),
        h("p", null, h("a", { className: "spa-back-link", href: "/spa" }, "Back to catalog"))
      ),
      h(
        "footer",
        { className: "spa-footer", dataset: { modulesLoaded: registry.count() } },
        "Hydrated detail view across " + registry.count() + " SPA modules."
      )
    );

    hydrateRoot(root, tree);
    root.dataset.hydrated = "true";
    root.dataset.itemId = enriched.id;
    root.dataset.checksum = checksum;
    root.dataset.modules = String(registry.count());
    document.documentElement.dataset.spaState = "ready";
    window.__SPA_READY__ = {
      route: root.dataset.route,
      modules: registry.count(),
      itemId: enriched.id,
      checksum,
    };
  }

  async function boot() {
    const root = document.getElementById("spa-root");
    if (root === null) {
      return;
    }
    const route = root.dataset.route || location.pathname;
    if (route === "/spa") {
      const response = await fetch(root.dataset.bootstrap || "/api/spa/bootstrap");
      if (!response.ok) {
        throw new Error("bootstrap fetch failed with status " + response.status);
      }
      const payload = await response.json();
      const enriched = payload.items.map((item, index) =>
        Object.assign({}, item, registry.evaluate(item, index))
      );
      const store = createStore({
        route,
        items: enriched,
        categories: payload.categories,
        activeCategory: "all",
        sortBy: "id",
        query: "",
      });
      store.subscribe(() => renderCatalogApp(root, store));
      renderCatalogApp(root, store);
      return;
    }
    if (route.startsWith("/spa/items/")) {
      const response = await fetch(root.dataset.itemApi || ("/api" + route));
      if (!response.ok) {
        throw new Error("item fetch failed with status " + response.status);
      }
      const item = await response.json();
      renderDetailApp(root, item);
    }
  }

  boot().catch((error) => {
    document.documentElement.dataset.spaState = "error";
    document.documentElement.dataset.spaError = String(error && error.message ? error.message : error);
  });
})();
"#;

/// Cached deterministic SPA JavaScript bundle (~80 KiB of real parseable ES2020
/// code), constructed once so high-RPS benchmark serving allocates nothing per
/// request.
static SPA_BUNDLE_BYTES: LazyLock<Bytes> = LazyLock::new(|| Bytes::from(build_spa_bundle()));

static SPA_STYLESHEET_BYTES: LazyLock<Bytes> =
    LazyLock::new(|| Bytes::from_static(SPA_STYLESHEET.as_bytes()));

#[derive(Serialize)]
struct CategorySummary {
    name: &'static str,
    count: u64,
}

#[derive(Serialize)]
struct SpaItemSummary {
    id: String,
    sku: String,
    name: String,
    category: &'static str,
    price: String,
    price_cents: u64,
    rating: String,
    reviews: u64,
    in_stock: bool,
    description: String,
    tags: [&'static str; 3],
    url: String,
}

#[derive(Serialize)]
struct SpaSpecs {
    material: &'static str,
    finish: &'static str,
    weight_grams: u64,
    warranty_months: u64,
}

#[derive(Serialize)]
struct RelatedItem {
    id: String,
    name: String,
    url: String,
}

#[derive(Serialize)]
struct SpaItemDetail {
    #[serde(flatten)]
    summary: SpaItemSummary,
    specs: SpaSpecs,
    related: Vec<RelatedItem>,
}

#[derive(Serialize)]
struct SpaBootstrapPayload {
    version: u32,
    total: u64,
    categories: Vec<CategorySummary>,
    items: Vec<SpaItemSummary>,
}

/// Answers SPA routes on `rendered.test` (`/spa`, `/spa/…`, `/api/spa/…`);
/// returns `None` when `path` belongs to another `rendered` route.
pub(super) fn respond(seed: u64, path: &str) -> Option<Reply> {
    if path == "/spa" {
        return Some(Reply::html(catalog_shell()));
    }
    if path == "/spa/bundle.js" {
        return Some(Reply {
            status: StatusCode::OK,
            content_type: "application/javascript; charset=utf-8",
            headers: Vec::new(),
            body: SPA_BUNDLE_BYTES.clone(),
        });
    }
    if path == "/spa/app.css" {
        return Some(Reply {
            status: StatusCode::OK,
            content_type: "text/css; charset=utf-8",
            headers: Vec::new(),
            body: SPA_STYLESHEET_BYTES.clone(),
        });
    }
    if path == "/api/spa/bootstrap" {
        return Some(Reply::json(StatusCode::OK, &bootstrap_payload(seed)));
    }
    if let Some(id) = path.strip_prefix("/spa/items/") {
        return Some(match spa_item_number(id) {
            Some(number) => Reply::html(detail_shell(&spa_item_id(number))),
            None => Reply::not_found(),
        });
    }
    if let Some(id) = path.strip_prefix("/api/spa/items/") {
        return Some(match spa_item_number(id) {
            Some(number) => Reply::json(StatusCode::OK, &spa_item_detail(seed, number)),
            None => Reply::not_found(),
        });
    }
    if path.starts_with("/spa/") || path.starts_with("/api/spa/") {
        return Some(Reply::not_found());
    }
    None
}

fn catalog_shell() -> String {
    "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Rendered SPA Catalog</title>\n<link rel=\"stylesheet\" href=\"/spa/app.css\">\n</head>\n<body>\n<main id=\"spa-root\" data-hydrated=\"false\" data-route=\"/spa\" data-bootstrap=\"/api/spa/bootstrap\">\n<div class=\"spa-skeleton\" aria-busy=\"true\">Loading catalog\u{2026}</div>\n</main>\n<script defer src=\"/spa/bundle.js\"></script>\n</body>\n</html>\n".to_owned()
}

fn detail_shell(id: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Rendered SPA Item</title>\n<link rel=\"stylesheet\" href=\"/spa/app.css\">\n</head>\n<body>\n<main id=\"spa-root\" data-hydrated=\"false\" data-route=\"/spa/items/{id}\" data-item-api=\"/api/spa/items/{id}\">\n<div class=\"spa-skeleton\" aria-busy=\"true\">Loading item\u{2026}</div>\n</main>\n<script defer src=\"/spa/bundle.js\"></script>\n</body>\n</html>\n"
    )
}

fn spa_item_id(number: u64) -> String {
    format!("S-{number:04}")
}

fn spa_item_number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("S-")?;
    let number = digits.parse::<u64>().ok()?;
    (digits.len() == 4 && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(number)
        .filter(|number| (1..=SPA_ITEMS).contains(number))
}

fn draw_index(seed: u64, number: u64, place: u64, len: usize) -> usize {
    let bound = u64::try_from(len).expect("invariant: lookup table length fits u64");
    usize::try_from(generator::below(
        seed,
        &[FAMILY_PLACE, SPA_PLACE, number, place],
        bound,
    ))
    .expect("invariant: drawn index is below lookup table length")
}

fn spa_item(seed: u64, number: u64) -> (SpaItemSummary, SpaSpecs) {
    let id = spa_item_id(number);
    let adjective = ADJECTIVES[draw_index(seed, number, ADJECTIVE_PLACE, ADJECTIVES.len())];
    let noun = NOUNS[draw_index(seed, number, NOUN_PLACE, NOUNS.len())];
    let category = CATEGORIES[draw_index(seed, number, CATEGORY_PLACE, CATEGORIES.len())];
    let material = MATERIALS[draw_index(seed, number, MATERIAL_PLACE, MATERIALS.len())];
    let finish = FINISHES[draw_index(seed, number, FINISH_PLACE, FINISHES.len())];
    let use_case = USE_CASES[draw_index(seed, number, USE_CASE_PLACE, USE_CASES.len())];
    let price_cents = 1_200
        + generator::below(
            seed,
            &[FAMILY_PLACE, SPA_PLACE, number, PRICE_PLACE],
            148_800,
        );
    let rating_tenths =
        30 + generator::below(seed, &[FAMILY_PLACE, SPA_PLACE, number, RATING_PLACE], 21);
    let reviews =
        5 + generator::below(seed, &[FAMILY_PLACE, SPA_PLACE, number, REVIEWS_PLACE], 495);
    let in_stock = generator::below(seed, &[FAMILY_PLACE, SPA_PLACE, number, STOCK_PLACE], 10) < 8;
    let tag_indices = generator::distinct(
        seed,
        &[FAMILY_PLACE, SPA_PLACE, number, TAGS_PLACE],
        TAGS.len(),
        3,
    );
    let tags = [
        TAGS[tag_indices[0]],
        TAGS[tag_indices[1]],
        TAGS[tag_indices[2]],
    ];
    let sku_code = generator::below(seed, &[FAMILY_PLACE, SPA_PLACE, number, 99], 0x1_0000);
    let weight_grams = 450
        + generator::below(
            seed,
            &[FAMILY_PLACE, SPA_PLACE, number, WEIGHT_PLACE],
            24_550,
        );
    let warranty_months =
        12 * (1 + generator::below(seed, &[FAMILY_PLACE, SPA_PLACE, number, WARRANTY_PLACE], 5));

    let summary = SpaItemSummary {
        sku: format!("SKU-{number:04}-{sku_code:04X}"),
        name: format!("{adjective} {noun}"),
        category,
        price: format!("{}.{:02}", price_cents / 100, price_cents % 100),
        price_cents,
        rating: format!("{}.{}", rating_tenths / 10, rating_tenths % 10),
        reviews,
        in_stock,
        description: format!("Built from {material} with a {finish} finish, tuned for {use_case}."),
        tags,
        url: format!("/spa/items/{id}"),
        id,
    };
    let specs = SpaSpecs {
        material,
        finish,
        weight_grams,
        warranty_months,
    };
    (summary, specs)
}

fn bootstrap_payload(seed: u64) -> SpaBootstrapPayload {
    let mut items =
        Vec::with_capacity(usize::try_from(SPA_ITEMS).expect("invariant: SPA_ITEMS fits usize"));
    let mut counts: BTreeMap<&'static str, u64> =
        CATEGORIES.into_iter().map(|cat| (cat, 0)).collect();
    for number in 1..=SPA_ITEMS {
        let (summary, _) = spa_item(seed, number);
        if let Some(count) = counts.get_mut(summary.category) {
            *count += 1;
        }
        items.push(summary);
    }
    let categories = counts
        .into_iter()
        .map(|(name, count)| CategorySummary { name, count })
        .collect();
    SpaBootstrapPayload {
        version: 1,
        total: SPA_ITEMS,
        categories,
        items,
    }
}

fn spa_item_detail(seed: u64, number: u64) -> SpaItemDetail {
    let (summary, specs) = spa_item(seed, number);
    let pool_len = usize::try_from(SPA_ITEMS - 1).expect("invariant: SPA_ITEMS - 1 fits usize");
    let chosen = generator::distinct(
        seed,
        &[FAMILY_PLACE, SPA_PLACE, number, RELATED_PLACE],
        pool_len,
        RELATED_COUNT,
    );
    let related = chosen
        .into_iter()
        .map(|offset| {
            let candidate = u64::try_from(offset).expect("invariant: offset fits u64") + 1;
            let other_number = if candidate >= number {
                candidate + 1
            } else {
                candidate
            };
            let (other, _) = spa_item(seed, other_number);
            RelatedItem {
                id: other.id,
                name: other.name,
                url: other.url,
            }
        })
        .collect();
    SpaItemDetail {
        summary,
        specs,
        related,
    }
}

/// Builds the deterministic ES2020 SPA bundle: core VDOM/store runtime, 64
/// real actively-instantiated component/scoring modules (~1.1 KiB each so V8
/// genuinely parses, compiles, and executes realistic bundle AST), and the
/// async hydration entrypoint.
fn build_spa_bundle() -> String {
    let mut js = String::with_capacity(96 * 1024);
    js.push_str(SPA_CORE_RUNTIME);
    for module_index in 0..SPA_MODULES {
        let category = CATEGORIES[module_index % CATEGORIES.len()];
        let tier_threshold = 25_000 + (module_index as u64) * 1_500;
        let weight_a = 3 + (module_index % 7);
        let weight_b = 5 + (module_index % 11);
        let bias = 17 + (module_index * 13) % 89;
        writeln!(
            js,
            r#"
  registry.register("catalog-module-{module_index:02}", () => {{
    const focusCategory = "{category}";
    const tierThresholdCents = {tier_threshold};
    const tagWeights = {{
      archival: {w0}, compact: {w1}, durable: {w2}, ergonomic: {w3},
      "flat-pack": {w4}, "hand-finished": {w5}, "low-glare": {w6}, modular: {w7},
      recyclable: {w8}, repairable: {w9}, stackable: {w10}, "tool-free": {w11}
    }};
    class CatalogCardModule_{module_index:02} {{
      constructor() {{
        this.moduleId = "catalog-module-{module_index:02}";
        this.focusCategory = focusCategory;
        this.tierThresholdCents = tierThresholdCents;
        this.baseBias = {bias};
      }}
      classifyTier(priceCents) {{
        if (priceCents >= this.tierThresholdCents * 2) {{
          return {{ code: "signature", label: "Signature edition" }};
        }}
        if (priceCents >= this.tierThresholdCents) {{
          return {{ code: "studio", label: "Studio grade" }};
        }}
        return {{ code: "essential", label: "Core essential" }};
      }}
      scoreTags(tags) {{
        let total = this.baseBias;
        for (let i = 0; i < tags.length; i += 1) {{
          const weight = tagWeights[tags[i]] || 1;
          total += weight * (i + {weight_a});
        }}
        return total % 100;
      }}
      analyze(item) {{
        const tier = this.classifyTier(item.price_cents);
        const tagScore = this.scoreTags(item.tags || []);
        const ratingBoost = Math.round(Number(item.rating) * {weight_b});
        const categoryBonus = item.category === this.focusCategory ? 9 : 3;
        const qualityScore = ((tagScore + ratingBoost + categoryBonus) % 100) + 1;
        return {{
          moduleId: this.moduleId,
          tierCode: tier.code,
          tierLabel: tier.label,
          qualityScore,
        }};
      }}
    }}
    return new CatalogCardModule_{module_index:02}();
  }});"#,
            w0 = (module_index + 1) % 13 + 1,
            w1 = (module_index + 2) % 13 + 1,
            w2 = (module_index + 3) % 13 + 1,
            w3 = (module_index + 4) % 13 + 1,
            w4 = (module_index + 5) % 13 + 1,
            w5 = (module_index + 6) % 13 + 1,
            w6 = (module_index + 7) % 13 + 1,
            w7 = (module_index + 8) % 13 + 1,
            w8 = (module_index + 9) % 13 + 1,
            w9 = (module_index + 10) % 13 + 1,
            w10 = (module_index + 11) % 13 + 1,
            w11 = (module_index + 12) % 13 + 1,
        )
        .expect("invariant: writing to a String succeeds");
    }
    js.push_str(SPA_APP_ENTRYPOINT);
    js
}
