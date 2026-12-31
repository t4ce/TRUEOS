#!/usr/bin/env python3
"""Run the SDK-versus-kernel CABI contracts from one parameterized table."""

from __future__ import annotations

import argparse

from sdk_cabi_contracts.kernel_cases import (
    blob_reset_admission,
    create_dir,
    http_request,
    remove_leaf,
)
from sdk_cabi_contracts.sdk_fetch import build as build_fetch
from sdk_cabi_contracts.sdk_vfs import build as build_vfs
from sdk_cabi_contracts.support import compile_and_run, toolchain


CASES = (
    ("sdk-vfs-operations", build_vfs),
    ("sdk-fetch", build_fetch),
    ("kernel-create-dir", create_dir),
    ("kernel-remove-leaf", remove_leaf),
    ("kernel-blob-reset-admission", blob_reset_admission),
    ("kernel-http-request", http_request),
)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", choices=[name for name, _ in CASES])
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    selected = [(name, build) for name, build in CASES if not args.case or name in args.case]
    if args.list:
        print("\n".join(name for name, _ in selected))
        return 0
    channel = toolchain()
    for name, build in selected:
        compile_and_run(name, build(), channel)
    print(f"\n{len(selected)} CABI contract targets passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
