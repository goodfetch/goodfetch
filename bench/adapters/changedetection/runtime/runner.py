"""Isolated changedetection.io runner using html_tools and diff (spec #152, #183)."""

from __future__ import annotations

import json
import sys
import warnings
from typing import Any
from urllib.parse import urlsplit

warnings.filterwarnings("ignore")

import requests  # noqa: E402
from bs4 import BeautifulSoup  # noqa: E402
from changedetectionio import diff, html_tools  # noqa: E402


def _run(start_url: str, pg_addr: str, *, steps: int = 6) -> list[dict[str, Any]]:
    parsed = urlsplit(start_url)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    loopback_url = f"http://{pg_addr}{path}"

    previous_text: str | None = None
    seen_revisions: set[str] = set()
    records: list[dict[str, Any]] = []
    session = requests.Session()
    try:
        for step in range(steps):
            step_resp = session.put(
                f"http://{pg_addr}/time-step",
                json={"step": step},
                timeout=30,
            )
            if step_resp.status_code not in (200, 204):
                raise RuntimeError(
                    f"PUT /time-step {step} failed with status {step_resp.status_code}"
                )
            page_resp = session.get(
                loopback_url,
                headers={"Host": parsed.netloc},
                timeout=30,
            )
            page_resp.raise_for_status()
            html = page_resp.text
            extracted_html = html_tools.extract_element(
                find="article.notice", html_content=html
            )
            current_text = html_tools.html_to_text(extracted_html or html)
            changed = previous_text is None or bool(
                diff.render_diff(previous_text, current_text).strip()
            )
            previous_text = current_text
            if not changed:
                continue
            soup = BeautifulSoup(html, "html.parser")
            article = soup.select_one("article.notice")
            headline_el = soup.select_one("h1.headline")
            price_el = soup.select_one("[data-price]")
            rev = str(article.get("data-revision", "")) if article else ""
            if rev and rev not in seen_revisions:
                seen_revisions.add(rev)
                records.append(
                    {
                        "id": rev,
                        "headline": headline_el.get_text(strip=True)
                        if headline_el
                        else "",
                        "price": str(price_el.get("data-price", ""))
                        if price_el
                        else "",
                    }
                )
        return records
    finally:
        session.close()


def main() -> None:
    """CLI entry point invoked by goodfetch_bench_changedetection.adapter."""
    start_url, pg_addr = sys.argv[1], sys.argv[2]
    records = _run(start_url, pg_addr)
    sys.stdout.write(json.dumps(records))


if __name__ == "__main__":
    main()
