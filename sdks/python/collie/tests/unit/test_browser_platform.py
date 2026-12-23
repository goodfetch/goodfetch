"""Unit tests for Chrome for Testing host-platform detection."""

from __future__ import annotations

import platform
import sys

import pytest
from browser_platform import has_chrome_for_testing_build, linux_ldd_is_musl


@pytest.mark.parametrize(
    ("sys_platform", "machine", "is_musl"),
    [
        ("darwin", "arm64", None),
        ("darwin", "aarch64", None),
        ("darwin", "x86_64", None),
        ("darwin", "x64", None),
        ("win32", "AMD64", None),
        ("win32", "x86_64", None),
        ("win32", "x64", None),
        ("win32", "ARM64", None),
        ("win32", "arm64", None),
        ("linux", "x86_64", False),
        ("linux", "amd64", False),
        ("linux", "x64", False),
    ],
)
def test_has_chrome_for_testing_build_true_on_supported_platforms(
    sys_platform: str, machine: str, is_musl: bool | None
) -> None:
    """Platforms with a pinned Chrome for Testing build return True."""
    assert has_chrome_for_testing_build(
        sys_platform=sys_platform, machine=machine, is_musl=is_musl
    )


@pytest.mark.parametrize(
    ("sys_platform", "machine", "is_musl"),
    [
        ("linux", "aarch64", False),
        ("linux", "arm64", False),
        ("linux", "aarch64", True),
        ("linux", "arm64", True),
        ("linux", "x86_64", True),
        ("linux", "x64", True),
        ("darwin", "i386", None),
        ("win32", "x86", None),
        ("freebsd", "x86_64", None),
    ],
)
def test_has_chrome_for_testing_build_false_on_nobuild_platforms(
    sys_platform: str, machine: str, is_musl: bool | None
) -> None:
    """Linux arm64, Linux musl, and unsupported platforms return False."""
    assert not has_chrome_for_testing_build(
        sys_platform=sys_platform, machine=machine, is_musl=is_musl
    )


def test_linux_ldd_is_musl_mirrors_engine_contract() -> None:
    """`/usr/bin/ldd` parsing matches `browser_cache/platform.rs`'s `linux_os`."""
    glibc_ldd = b"#!/bin/bash\n# This file is part of the GNU C Library.\n"
    musl_ldd = b"musl libc (x86_64)\nVersion 1.2.5\n"
    mixed_ldd = b"GNU C Library compat wrapper on musl\n"

    assert not linux_ldd_is_musl(glibc_ldd)
    assert linux_ldd_is_musl(musl_ldd)
    assert linux_ldd_is_musl(mixed_ldd)
    assert linux_ldd_is_musl(b"")
    assert linux_ldd_is_musl(None)


def test_has_chrome_for_testing_build_is_consistent_for_current_host() -> None:
    """Repeated calls resolve the current host consistently."""
    first = has_chrome_for_testing_build()
    second = has_chrome_for_testing_build()
    assert first is second
    assert first is has_chrome_for_testing_build(
        sys_platform=sys.platform, machine=platform.machine()
    )
