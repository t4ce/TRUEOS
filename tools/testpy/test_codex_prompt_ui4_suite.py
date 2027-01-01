#!/usr/bin/env python3
"""Codex prompt, input transport, and UI4 presentation lifecycle cases."""

from testpy_case_suite import run_suite

CASES = {
    "surf-browser": "codex_case_surf_browser",
    "ide-client": "codex_case_ide_client",
    "input-transport": "codex_case_input_transport",
    "prompt-editor": "codex_case_prompt_editor",
    "prompt-launch": "codex_case_prompt_launch",
    "slot4-sprite": "codex_case_slot4_sprite",
    "thread-roles": "codex_case_thread_roles",
    "voice-notice": "codex_case_voice_notice",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
