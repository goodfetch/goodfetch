"""Whether Chrome for Testing ships a pinned build for a host platform.

Mirrors `crates/goodfetch-engine/src/browser_cache/platform.rs`
(`default_source` and `linux_os`) and
`crates/goodfetch-test-support/src/browsers.rs` (`platform_folder`).
Platforms without a Chrome for Testing build (`linux` on `arm64`, or Linux
with musl libc) use distribution Chromium instead of downloading a pinned
Chrome for Testing archive.
"""

from __future__ import annotations

import functools
import platform
import sys
from pathlib import Path

CHROME_FOR_TESTING_UNAVAILABLE = (
    "Chrome for Testing ships no build for this platform"
    " (`linux/arm64` and `linux-musl` use distribution Chromium)"
)
"""Skip reason for tests that require a pinned Chrome for Testing build."""

DISTRIBUTION_CHROMIUM_FIX = (
    "Install the distribution's Chromium package, or name a browser by its"
    " path; Collie runs Chrome for Testing where it has a build"
)
"""`BrowserNotInstalledError.fix` on platforms without Chrome for Testing."""

LDD_PATH = Path("/usr/bin/ldd")
"""Where a Linux host keeps `ldd`, which names its C library."""

LDD_READ_LIMIT = 64 * 1024
"""Maximum bytes of `/usr/bin/ldd` read to identify glibc vs musl."""

_X64_ARCHES = frozenset({"x86_64", "amd64", "x64"})
_ARM64_ARCHES = frozenset({"aarch64", "arm64"})


def linux_ldd_is_musl(ldd_bytes: bytes | None) -> bool:
    """Whether `/usr/bin/ldd` bytes identify a musl Linux host rather than glibc.

    Mirrors `crates/goodfetch-engine/src/browser_cache/platform.rs`'s
    `linux_os`: glibc when `/usr/bin/ldd` mentions `GNU C Library` and not
    `musl`, otherwise musl.
    """
    if ldd_bytes is None:
        return True
    return not (b"GNU C Library" in ldd_bytes and b"musl" not in ldd_bytes)


@functools.lru_cache(maxsize=1)
def _read_host_is_musl() -> bool:
    if not sys.platform.startswith("linux"):
        return False
    try:
        with LDD_PATH.open("rb") as handle:
            data = handle.read(LDD_READ_LIMIT)
    except OSError:
        return platform.libc_ver()[0] != "glibc"
    return linux_ldd_is_musl(data)


def has_chrome_for_testing_build(
    *,
    sys_platform: str | None = None,
    machine: str | None = None,
    is_musl: bool | None = None,
) -> bool:
    """Whether Chrome for Testing ships a pinned build for the host platform.

    Matches `goodfetch-engine`'s `default_source`: true for `darwin` and
    `win32` on `x64`/`arm64`, and for glibc `linux` on `x64` (including static
    musl engine binaries running on a glibc host); false for `linux` on `arm64`
    and for musl Linux hosts.
    """
    resolved_platform = sys.platform if sys_platform is None else sys_platform
    resolved_machine = (platform.machine() if machine is None else machine).lower()
    if resolved_platform in {"darwin", "win32"}:
        return resolved_machine in _X64_ARCHES or resolved_machine in _ARM64_ARCHES
    if resolved_platform.startswith("linux"):
        if resolved_machine not in _X64_ARCHES:
            return False
        musl = _read_host_is_musl() if is_musl is None else is_musl
        return not musl
    return False
