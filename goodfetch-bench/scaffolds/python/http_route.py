"""Route Proving ground HTTP traffic without changing the site's logical origin."""

from __future__ import annotations

from ipaddress import ip_address
from urllib.parse import urlsplit


class HttpRoute:
    """Keep the original authority for Host, discovery and the delivered URL."""

    def __init__(self, address: str) -> None:
        """Bind to the supplied numeric peer, including a shaped network address."""
        self.address = address
        peer = urlsplit(f"//{address}")
        self.host = str(ip_address(peer.hostname or ""))
        self.port = peer.port

    def connect(self, url: str) -> tuple[str, str]:
        """Return the transport URL and the original HTTP Host header."""
        logical = urlsplit(url)
        if logical.scheme != "http" or logical.port != self.port:
            msg = f"URL is outside the trial's HTTP endpoint: {url}"
            raise ValueError(msg)
        return logical._replace(netloc=self.address).geturl(), logical.netloc

    def delivered(self, original: str, final: str) -> str:
        """Retain the final path after redirects while restoring the site host."""
        parsed = urlsplit(final)
        if parsed.netloc == self.address:
            return parsed._replace(netloc=urlsplit(original).netloc).geturl()
        return final
