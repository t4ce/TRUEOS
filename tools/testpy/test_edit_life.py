#!/usr/bin/env python3
"""Unified host contracts for Edit/Life, its encoder, geometry, and font path."""

from __future__ import annotations

import argparse
from pathlib import Path
import time

from edit_life_contracts import (
    capture,
    division,
    encoder,
    failure,
    hex_font,
    hex_paint,
    hex_shader,
    imports,
    lane,
    math,
    model,
    native,
    publication,
    terminal,
)


CASES = (
    ("terminal", terminal.main),
    ("capture", capture.main),
    ("division", division.main),
    ("encoder", encoder.main),
    ("failure", failure.main),
    ("imports", imports.main),
    ("lane", lane.main),
    ("math", lambda: math.run()),
    ("native", native.main),
    ("publication", lambda: publication.run()),
    ("hex-font", hex_font.main),
    ("hex-paint", hex_paint.main),
    ("hex-shader", hex_shader.main),
)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", choices=[name for name, _ in CASES])
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--compiler", help="C++ compiler used by the shader math contract")
    parser.add_argument("--benchmark", action="store_true", help="also run the optional CPU fallback timing probe")
    parser.add_argument("--before-source", type=Path, help="publication-only regression against an older renderer")
    args = parser.parse_args()
    if args.list:
        print("\n".join(name for name, _ in CASES))
        return
    selected = set(args.case or (name for name, _ in CASES))
    started = time.monotonic()
    for name, contract in CASES:
        if name not in selected:
            continue
        case_started = time.monotonic()
        if name == "math":
            math.run(compiler_override=args.compiler)
        elif name == "publication":
            publication.run(before_source=args.before_source)
        else:
            contract()
        print(f"ok {name} ({time.monotonic() - case_started:.2f}s)")
    if args.benchmark:
        model.run(benchmark=True)
    print(f"{len(selected)} Edit/Life contracts passed in {time.monotonic() - started:.2f}s")


if __name__ == "__main__":
    main()
