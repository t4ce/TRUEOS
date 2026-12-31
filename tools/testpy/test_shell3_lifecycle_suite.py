#!/usr/bin/env python3
"""Shell3 presentation, login, input, ownership, and restart lifecycle cases."""

from testpy_case_suite import run_suite

CASES = {
    "first-presentation": "shell3_case_shell3_first_presentation",
    "local-login": "shell3_case_shell3_local_login",
    "paint-damage": "shell3_case_shell3_paint_damage",
    "paste": "shell3_case_shell3_paste",
    "physical-size": "shell3_case_shell3_physical_size",
    "publication-ownership": "shell3_case_shell3_publication_ownership",
    "sessions": "shell3_case_shell3_sessions",
    "startup-retry": "shell3_case_shell3_startup_retry",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
