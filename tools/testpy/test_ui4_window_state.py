#!/usr/bin/env python3
"""Run UI4 window, dock, collapse, pointer, and lease-state invariants."""

from __future__ import annotations

import argparse
import time

from ui4_contracts import (
    collapse, collapse_animation, collapse_fallback, dock_collapse, interaction,
    pointer_groups, quad_resize, release_supersession, spirit_access,
    spirit_capture, spirit_queues, spirit_reference_drop, video_resize,
)


CASES = (
    ("collapse", collapse.main),
    ("collapse-animation", collapse_animation.main),
    ("collapse-fallback", collapse_fallback.main),
    ("dock-collapse", dock_collapse.main),
    ("interaction", interaction.main),
    ("pointer-groups", pointer_groups.main),
    ("quad-resize", quad_resize.main),
    ("release-supersession", release_supersession.main),
    ("spirit-access", spirit_access.main),
    ("spirit-capture", spirit_capture.main),
    ("spirit-queues", spirit_queues.main),
    ("spirit-reference-drop", spirit_reference_drop.main),
    ("video-resize", video_resize.main),
)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", choices=[name for name, _ in CASES])
    args = parser.parse_args()
    selected = set(args.case) if args.case else None
    started = time.monotonic()
    count = 0
    for name, case in CASES:
        if selected is not None and name not in selected:
            continue
        before = time.monotonic()
        case()
        count += 1
        print(f"ok window/{name} ({time.monotonic() - before:.2f}s)", flush=True)
    print(f"{count} UI4 window-state contracts passed in {time.monotonic() - started:.2f}s")


if __name__ == "__main__":
    main()
