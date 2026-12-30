#!/usr/bin/env python3
"""Run Chroma color, geometry, motion, pipe, and DSB invariants together."""

from __future__ import annotations

import argparse
import time

from ui4_contracts import chroma_color, chroma_dsb_transport, chroma_geometry, chroma_motion, chroma_pipes


CASES = (
    ("color", chroma_color.main),
    ("geometry", chroma_geometry.main),
    ("motion", chroma_motion.main),
    ("pipes", chroma_pipes.main),
    ("dsb-transport", chroma_dsb_transport.main),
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
        print(f"ok chroma/{name} ({time.monotonic() - before:.2f}s)", flush=True)
    print(f"{count} Chroma pipeline contracts passed in {time.monotonic() - started:.2f}s")


if __name__ == "__main__":
    main()
