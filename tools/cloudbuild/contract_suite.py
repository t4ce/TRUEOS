"""Shared table runner for Cloudbuild unittest contract modules."""

from __future__ import annotations

import sys
import unittest


def run(label: str, modules: tuple) -> None:
    loader = unittest.defaultTestLoader
    suite = unittest.TestSuite(loader.loadTestsFromModule(module) for module in modules)
    print(f"Cloudbuild {label} contract matrix", flush=True)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(0 if result.wasSuccessful() else 1)
