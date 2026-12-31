#!/usr/bin/env python3
"""Codex startup, handoff, identity, and single-instance lifecycle cases."""

from testpy_case_suite import run_suite

CASES = {
    "app-home": "codex_case_app_home",
    "dotenv": "codex_case_dotenv",
    "handoff": "codex_case_handoff",
    "single-instance": "codex_case_single_instance",
    "startup-handoff": "codex_case_startup_handoff",
    "startup-prewarm": "codex_case_startup_prewarm",
    "startup-sink": "codex_case_startup_sink",
    "startup-skills": "codex_case_startup_skills",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
