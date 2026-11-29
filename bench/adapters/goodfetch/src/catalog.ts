// The Goodfetch adapter's programs for the Proving ground's catalog,
// rendered-crawl, and extraction families, as a user writes them on each
// Product's public surface: Foxhound crawls listing pages (`catalog/1`) and
// JS-rendered feeds (`rendered/1`), and Collie extracts single products
// (`catalog/2`) and huge product tables (`extraction/5`).
import type { Page } from "@goodfetch/collie";
import { Crawl, type Dataset, type Label, type PageRead } from "@goodfetch/foxhound";

/** One product, as the listing or huge table gives it, the price without its currency sign. */
export interface Product {
  readonly id: string;
  readonly name: string;
  readonly price: string;
}

/** One JS-rendered item read from shadow DOM, AJAX price, and details iframe (`rendered/1`). */
export interface RenderedItem {
  readonly id: string;
  readonly name: string;
  readonly price: string;
  readonly description: string;
}

/** The crawl of the listing pages: each page's products into the keyed Dataset `products`, then its Next link. */
export const catalog: Crawl = new Crawl();
export const listing: Label = catalog.label("listing");
export const products: Dataset<Product> = catalog.dataset<Product>("products", { key: ["id"] });

catalog.handle(listing, async (context) => {
  const { values } = await context.page.read({
    ids: { list: { locator: { kind: "css", selector: "li.product" }, attribute: "data-id" } },
    names: { list: { locator: { kind: "css", selector: "li.product a" } } },
    prices: {
      list: {
        locator: { kind: "css", selector: "li.product span.price" },
        match: { pattern: "([0-9]+\\.[0-9]{2})" },
      },
    },
    next: { locator: { kind: "css", selector: "a[rel=next]" }, attribute: "href" },
  });
  const ids = texts(values, "ids");
  const names = texts(values, "names");
  const prices = texts(values, "prices");
  if (names.length !== ids.length || prices.length !== ids.length) {
    throw new Error(
      `the page lists ${ids.length} products but ${names.length} names and ${prices.length} prices`,
    );
  }
  for (const [index, id] of ids.entries()) {
    await context.push(products, { id, name: names[index] ?? "", price: prices[index] ?? "" });
  }
  const next = values["next"];
  if (typeof next === "string") await context.enqueue(next, listing);
});

/** The crawl of the JS-rendered feed (`rendered/1`): infinite scroll feed + shadow DOM/iframe items. */
export const rendered: Crawl = new Crawl();
export const renderedFeed: Label = rendered.label("feed", {
  settings: { fetch: { tier: "browser" } },
});
export const renderedItem: Label = rendered.label("item", {
  settings: { fetch: { tier: "browser" } },
});
export const renderedItems: Dataset<RenderedItem> = rendered.dataset<RenderedItem>("items", {
  key: ["id"],
});

rendered.handle(renderedFeed, async (context) => {
  const hrefs = await context.page.evaluate(
    `async () => {
      const wait = (ms) => new Promise((r) => setTimeout(r, ms));
      for (let step = 0; step < 30; step += 1) {
        const end = document.querySelector(".end");
        if (end) end.scrollIntoView();
        window.scrollTo(0, document.body.scrollHeight);
        if (end?.textContent?.includes("End of the feed")) break;
        await wait(100);
      }
      return Array.from(document.querySelectorAll("ul.items li.item a"), (a) => a.href);
    }`,
  );
  if (
    !Array.isArray(hrefs) ||
    !hrefs.every((value): value is string => typeof value === "string")
  ) {
    throw new Error("the rendered feed gave no item links");
  }
  for (const href of hrefs) {
    await context.enqueue(href, renderedItem);
  }
});

rendered.handle(renderedItem, async (context) => {
  const item = await context.page.evaluate(
    `async () => {
      const wait = (ms) => new Promise((r) => setTimeout(r, ms));
      for (let step = 0; step < 50; step += 1) {
        const card = document.querySelector("item-card");
        const id = card?.getAttribute("data-id") ?? "";
        const name = card?.shadowRoot?.querySelector("h1.name")?.textContent?.trim() ?? "";
        const price = document.querySelector(".price")?.getAttribute("data-price") ?? "";
        const frame = document.querySelector("iframe.details");
        const description =
          frame?.contentDocument?.querySelector("p.description")?.textContent?.trim() ?? "";
        if (id && name && price && description) {
          return { id, name, price, description };
        }
        await wait(50);
      }
      throw new Error("timed out waiting for rendered item shadow DOM, AJAX price, and frame");
    }`,
  );
  if (
    typeof item !== "object" ||
    item === null ||
    !("id" in item) ||
    typeof item.id !== "string" ||
    !("name" in item) ||
    typeof item.name !== "string" ||
    !("price" in item) ||
    typeof item.price !== "string" ||
    !("description" in item) ||
    typeof item.description !== "string"
  ) {
    throw new Error("the rendered item page gave an unexpected record");
  }
  await context.push(renderedItems, {
    id: item.id,
    name: item.name,
    price: item.price,
    description: item.description,
  });
});

/** The product a product page shows, read in one call (`catalog/2`). */
export async function productOf(page: Page): Promise<Readonly<Record<string, unknown>>> {
  const read = await page.read({
    id: { locator: { kind: "css", selector: "span.id" } },
    name: { locator: { kind: "css", selector: "h1.name" } },
    price: {
      locator: { kind: "css", selector: "span.price" },
      attribute: "data-price",
      transform: { kind: "number", locale: "en" },
    },
  });
  return read.values;
}

/** Every product in the huge extraction table (`extraction/5`), read through Collie's `page.read`. */
export async function hugeProductsOf(page: Page): Promise<readonly Product[]> {
  const { values } = await page.read({
    ids: { list: { locator: { kind: "css", selector: "tr.product" }, attribute: "data-id" } },
    names: { list: { locator: { kind: "css", selector: "tr.product td.name" } } },
    prices: {
      list: {
        locator: { kind: "css", selector: "tr.product td.price" },
        match: { pattern: "([0-9]+\\.[0-9]{2})" },
      },
    },
  });
  const ids = texts(values, "ids");
  const names = texts(values, "names");
  const prices = texts(values, "prices");
  if (names.length !== ids.length || prices.length !== ids.length) {
    throw new Error(
      `the huge page lists ${ids.length} products but ${names.length} names and ${prices.length} prices`,
    );
  }
  return ids.map((id, index) => ({
    id,
    name: names[index] ?? "",
    price: prices[index] ?? "",
  }));
}

/** The texts a list field read, or an error naming a field the page did not give in full. */
function texts(values: PageRead["values"], field: string): string[] {
  const list = values[field];
  if (!Array.isArray(list) || !list.every((value) => typeof value === "string")) {
    throw new Error(`the page gave no ${field}`);
  }
  return list;
}
