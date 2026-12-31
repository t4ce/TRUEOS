#!/usr/bin/env python3
"""Run the inline #[test] suites of live no_std workspace crates on Linux.

The kernel's Cargo configuration enables build-std for the TRUEOS JSON target.
Invoking Cargo from outside the repository, while naming the manifest explicitly,
keeps the host target on its normal std sysroot. Each package is listed here so
that adding or removing a suite is an explicit coverage change.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
PACKAGES = (
    "microemoji",
    "microflake",
    "o1ui5",
    "trueos-credential-store",
    "trueos-crypto",
    "trueos-fs",
    "trueos-helio",
    "trueos-lily-pack",
    "trueos-math",
    "trueos-path",
    "trueos-terminal",
    "trueos-wall",
)
RESULT = re.compile(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; "
    r"(\d+) ignored; (\d+) measured; (\d+) filtered out"
)


def toolchain() -> str:
    match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    if not match:
        raise RuntimeError("repository Rust toolchain channel missing")
    return match.group(1)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target-dir",
        type=Path,
        default=ROOT / "tgt/workspace-host-tests",
        help="Cargo target directory (default: %(default)s)",
    )
    parser.add_argument(
        "--package",
        action="append",
        choices=PACKAGES,
        help="run only the selected package (repeatable)",
    )
    parser.add_argument("--list", action="store_true", help="list the gated packages")
    args = parser.parse_args()

    packages = tuple(args.package or PACKAGES)
    if args.list:
        print("\n".join(packages))
        return 0

    command = [
        "cargo",
        f"+{toolchain()}",
        "test",
        "--offline",
        "--locked",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--manifest-path",
        str(ROOT / "Cargo.toml"),
        "--lib",
        "--no-fail-fast",
    ]
    for package in packages:
        command.extend(("-p", package))

    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(args.target_dir.resolve())
    print("packages: " + ", ".join(packages), flush=True)
    process = subprocess.Popen(
        command,
        cwd="/tmp",
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    passed = failed = ignored = suites = 0
    assert process.stdout is not None
    for line in process.stdout:
        sys.stdout.write(line)
        match = RESULT.match(line.rstrip())
        if match:
            suites += 1
            passed += int(match.group(2))
            failed += int(match.group(3))
            ignored += int(match.group(4))
    status = process.wait()
    print(
        f"\nworkspace host tests: {passed} passed, {failed} failed, "
        f"{ignored} ignored across {suites} test binaries"
    )
    if status:
        return status
    return int(failed != 0 or suites == 0)


if __name__ == "__main__":
    raise SystemExit(main())
