"""Pytest configuration for `source-goodfetch-foxhound` tests."""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import pytest


def pytest_configure(config: pytest.Config) -> None:
    """Register Airbyte CDK standard-tests markers under `strict_markers = true`."""
    config.addinivalue_line(
        "markers",
        "image_tests: Airbyte CDK Docker image test marker.",
    )
    config.addinivalue_line(
        "markers",
        "requires_creds: Airbyte CDK credentialed scenario marker.",
    )
