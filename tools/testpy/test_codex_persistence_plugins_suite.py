#!/usr/bin/env python3
"""Codex native identity, persistence, and plugin policy lifecycle cases."""

from testpy_case_suite import run_suite

CASES = {
    "native-identity": "codex_case_native_identity",
    "persistence": "codex_case_persistence",
    "plugin-catalog": "codex_case_plugin_catalog",
    "plugin-policy": "codex_case_plugin_policy",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
