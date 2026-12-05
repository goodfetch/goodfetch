"""Sample `unittest` test for `goodfetch_foxhound.testing` (issue 1501, ADR 0105)."""

from __future__ import annotations

import unittest

from foxhound_catalog import Catalog
from goodfetch_foxhound.testing import SavedResponse, TestEngine

CATALOG_HTML = """<!doctype html>
<html>
  <body>
    <ul class="products">
      <li class="product" data-id="sku-1">
        <a href="/p/1">Alpha</a><span class="price">$12.50</span>
      </li>
      <li class="product" data-id="sku-2">
        <a href="/p/2">Beta</a><span class="price">$19.95</span>
      </li>
    </ul>
    <a rel="next" href="/catalog?page=2">Next</a>
  </body>
</html>"""


class TestingKitUnittest(unittest.TestCase):
    """Runs the tracer catalog crawl handler under stdlib `unittest`."""

    def test_run_handler_on_saved_document(self) -> None:
        """Unit-tests the tracer catalog handler on an inline saved document."""
        catalog = Catalog()
        with TestEngine.start() as engine:
            result = engine.run_handler(
                catalog.crawl,
                catalog.listing,
                url="https://shop.test/catalog",
                response=SavedResponse(
                    status=200,
                    content_type="text/html; charset=utf-8",
                    body=CATALOG_HTML,
                ),
            )
            self.assertEqual(result.ended.kind, "returned")
            self.assertEqual(result.tier, "http")
            self.assertEqual(
                result.records(catalog.products),
                [
                    {"id": "sku-1", "name": "Alpha", "price": "12.50"},
                    {"id": "sku-2", "name": "Beta", "price": "19.95"},
                ],
            )
            self.assertEqual(len(result.enqueued), 1)
            self.assertEqual(result.usage.model.calls, 0)


if __name__ == "__main__":
    unittest.main()
