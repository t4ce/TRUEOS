#!/usr/bin/env python3
"""Run display-plane, DBUF, flip, raster, and TGL/WD invariants."""

from __future__ import annotations

import argparse
import time

from ui4_contracts import (
    application_planes, atomic_flip, bringup_diag, button_outline,
    compositor_contention, frame_extent, overlay_raster, sprite_overlay,
    surface_arenas, tgl_scaler_takeover, tgl_ui4_layout, tgl_unused_planes,
    wd_frame_interrupt, wd_pipe_b,
)


CASES = (
    ("application-planes", application_planes.main),
    ("atomic-flip", atomic_flip.main),
    ("bringup-diag", bringup_diag.main),
    ("button-outline", button_outline.main),
    ("compositor-contention", compositor_contention.main),
    ("frame-extent", frame_extent.main),
    ("overlay-raster", overlay_raster.main),
    ("sprite-overlay", sprite_overlay.main),
    ("surface-arenas", surface_arenas.main),
    ("tgl-ui4-layout", tgl_ui4_layout.main),
    ("tgl-scaler-takeover", tgl_scaler_takeover.main),
    ("tgl-unused-planes", tgl_unused_planes.main),
    ("wd-frame-interrupt", wd_frame_interrupt.main),
    ("wd-pipe-b", wd_pipe_b.main),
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
        print(f"ok display/{name} ({time.monotonic() - before:.2f}s)", flush=True)
    print(f"{count} display-plane contracts passed in {time.monotonic() - started:.2f}s")


if __name__ == "__main__":
    main()
