// Sample `node:test` runner test for `@goodfetch/foxhound/testing` (issue 1501, ADR 0105).
import assert from "node:assert/strict";
import { test } from "node:test";
import { TestEngine } from "@goodfetch/foxhound/testing";
import { catalog, listing, products } from "../../programs/catalog.ts";

const CATALOG_HTML = `<!doctype html>
<html>
  <body>
    <ul class="products">
      <li class="product" data-id="sku-1"><a href="/p/1">Alpha</a><span class="price">$12.50</span></li>
      <li class="product" data-id="sku-2"><a href="/p/2">Beta</a><span class="price">$19.95</span></li>
    </ul>
    <a rel="next" href="/catalog?page=2">Next</a>
  </body>
</html>`;

await test("unit-tests the tracer catalog handler with TestEngine.runHandler", async () => {
  await using engine = await TestEngine.start();
  const result = await engine.runHandler(catalog, listing, {
    url: "https://shop.test/catalog",
    response: { status: 200, contentType: "text/html; charset=utf-8", body: CATALOG_HTML },
  });
  assert.deepEqual(result.ended, { kind: "returned" });
  assert.equal(result.tier, "http");
  assert.deepEqual(result.records(products), [
    { id: "sku-1", name: "Alpha", price: "12.50" },
    { id: "sku-2", name: "Beta", price: "19.95" },
  ]);
  assert.equal(result.enqueued.length, 1);
  assert.equal(result.usage.model.calls, 0);
});
