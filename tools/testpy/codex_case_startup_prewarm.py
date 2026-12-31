#!/usr/bin/env python3
"""Run startup-prewarm policy tests and verify current Session wiring anchors."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile

from source_contract import toolchain


ROOT = Path(__file__).resolve().parents[2]
CODEX = Path(os.environ.get("TRUEOS_CODEX_ROOT", ROOT.parent / "codex"))
SESSION = CODEX / "codex-rs/core/src/session"


def ordered(source: str, *anchors: str) -> None:
    position = 0
    for anchor in anchors:
        found = source.find(anchor, position)
        if found < 0:
            raise AssertionError(f"startup prewarm anchor missing: {anchor}")
        position = found + len(anchor)


def main() -> None:
    policy = SESSION / "startup_prewarm_policy.rs"
    startup_prewarm = (SESSION / "startup_prewarm.rs").read_text()
    session_setup = (SESSION / "session.rs").read_text()

    # The live wrappers remain the only callers, and explicit idle warmup stays
    # provider-gated while initial warmup follows the platform policy above.
    assert session_setup.count("sess.schedule_initial_prewarm(") == 1
    assert "sess.schedule_startup_prewarm(" not in session_setup
    ordered(
        startup_prewarm,
        "let websocket_connect_timeout = self.provider().await.websocket_connect_timeout();",
        "let mut state = self.state.lock().await;",
        "let Ok(active_turn) = self.active_turn.try_lock()",
        "if active_turn.is_some() || self.shutting_down.is_cancelled()",
        "self.schedule_model_startup_prewarm(",
        "PrewarmEligibility::Eligible",
    )
    ordered(
        startup_prewarm,
        "let websocket_enabled = self.services.model_client.responses_websocket_enabled();",
        "if !schedule.websocket_enabled(websocket_enabled)",
        "model_client.prewarm_auth().await",
        "return;",
        "state.set_session_startup_prewarm(",
    )
    assert 'codex_startup_timing::measure("core.startup_websocket_prewarm", prewarm)' in startup_prewarm
    assert "if measure_startup {" in startup_prewarm

    with tempfile.TemporaryDirectory(prefix="trueos-codex-startup-prewarm-") as temporary:
        binary = Path(temporary) / "policy-tests"
        subprocess.run(
            [
                "rustc",
                "+" + toolchain(),
                "--edition=2024",
                "--test",
                str(policy),
                "-o",
                str(binary),
            ],
            check=True,
            timeout=60,
        )
        subprocess.run([str(binary), "--test-threads=1"], check=True, timeout=30)


if __name__ == "__main__":
    main()
