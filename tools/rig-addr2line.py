#!/usr/bin/env python3
"""Resolve kernel backtrace addresses from TRUEOS rig logs with addr2line."""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(os.environ.get("TRUEOS_REPO", Path(__file__).resolve().parents[1])).resolve()
DEFAULT_LOG = ROOT / "bld/baremetal-logs/LatestOfThree.logs"
KERNEL_ELFS = {
    "debug": ROOT / "tgt/x86_64-unknown-trueos/debug/TRUEOS",
    "release": ROOT / "tgt/x86_64-unknown-trueos/release/TRUEOS",
}

_STACK_FRAME = re.compile(r"#\s*\d+\b.*\brip=0x([0-9A-Fa-f]+)")
_RIP_FIELD = re.compile(r"\brip=0x([0-9A-Fa-f]+)")
_FAULT_RIP = re.compile(r"\bRIP=0x([0-9A-Fa-f]+)")
_CALLER = re.compile(r"\b(caller\d*)=0x([0-9A-Fa-f]+)")
_ALLOC_MARKERS = ("alloc-trace", "alloc_trace", "last-alloc", "hv-guest-alloc")
_HV_KERNEL_FAILURES = ("vmwrite failed", "vmlaunch/vmresume failed")


def kernel_addresses(line: str) -> list[tuple[str, int]]:
    """Return kernel (field, address) pairs from one rig log line."""
    found: list[tuple[str, int]] = []

    def keep(field: str, digits: str) -> None:
        value = int(digits, 16)
        if value:
            found.append((field, value))

    if "panic-context:" in line:
        if match := _RIP_FIELD.search(line):
            keep("rip", match.group(1))
        return found
    if match := _STACK_FRAME.search(line):
        keep("rip", match.group(1))
        return found
    if match := _FAULT_RIP.search(line):
        keep("RIP", match.group(1))
        return found
    if any(marker in line for marker in _ALLOC_MARKERS):
        for match in _CALLER.finditer(line):
            keep(match.group(1), match.group(2))
        return found
    if any(marker in line for marker in _HV_KERNEL_FAILURES):
        if match := _RIP_FIELD.search(line):
            keep("rip", match.group(1))
    return found


def display_path(path: Path) -> str:
    absolute = Path(os.path.abspath(path))
    try:
        return str(absolute.relative_to(ROOT))
    except ValueError:
        return str(absolute)


def select_elf(args: argparse.Namespace) -> Path:
    if args.elf is not None:
        elf = args.elf
    elif args.profile is not None:
        elf = KERNEL_ELFS[args.profile]
    else:
        existing = [path for path in KERNEL_ELFS.values() if path.is_file()]
        if not existing:
            raise ValueError(
                f"no kernel ELF found under {display_path(ROOT / 'tgt/x86_64-unknown-trueos')}; "
                "build with cargo rig or cargo rigreal"
            )
        elf = max(existing, key=lambda path: (path.stat().st_mtime_ns, path.parent.name == "release"))
    if not elf.is_file():
        raise ValueError(f"kernel ELF not found: {elf}")
    return elf


def resolve(executable: str, elf: Path, addresses: list[int]) -> dict[int, str]:
    payload = "".join(f"0x{address:x}\n" for address in addresses)
    try:
        completed = subprocess.run(
            [executable, "-f", "-C", "-p", "-e", str(elf)],
            input=payload,
            text=True,
            capture_output=True,
        )
    except OSError as error:
        raise ValueError(f"cannot run {executable}: {error}") from error
    if completed.returncode != 0:
        detail = completed.stderr.strip() or f"exit status {completed.returncode}"
        raise ValueError(f"{executable} failed: {detail}")
    lines = completed.stdout.splitlines()
    if len(lines) != len(addresses):
        raise ValueError(
            f"{executable} returned {len(lines)} lines for {len(addresses)} addresses"
        )
    return dict(zip(addresses, lines))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "logs",
        nargs="*",
        type=Path,
        help=f"rig log file(s); '-' reads stdin (default: {display_path(DEFAULT_LOG)})",
    )
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--elf", type=Path, help="unstripped kernel ELF to symbolize against")
    selection.add_argument(
        "--profile",
        choices=sorted(KERNEL_ELFS),
        help="kernel profile whose tgt ELF should be used",
    )
    parser.add_argument("--addr2line", default="addr2line", help="addr2line executable to run")
    args = parser.parse_args(argv)

    try:
        elf = select_elf(args)
    except ValueError as error:
        parser.exit(1, f"rig-addr2line: {error}\n")

    logs = args.logs or [DEFAULT_LOG]
    records: list[tuple[str, int, str, list[tuple[str, int]]]] = []
    addresses: list[int] = []
    seen: set[int] = set()
    sources: list[str] = []

    for log in logs:
        source = "<stdin>" if str(log) == "-" else display_path(log)
        sources.append(source)
        try:
            stream = sys.stdin if str(log) == "-" else log.open("r", encoding="utf-8", errors="replace")
        except OSError as error:
            parser.exit(1, f"rig-addr2line: cannot read {log}: {error}\n")
        with stream:
            for lineno, raw in enumerate(stream, 1):
                line = raw.rstrip("\r\n")
                found = kernel_addresses(line)
                if not found:
                    continue
                records.append((source, lineno, line, found))
                for _, value in found:
                    if value not in seen:
                        seen.add(value)
                        addresses.append(value)

    if not records:
        print(
            f"rig-addr2line: no kernel addresses found in {', '.join(sources)}",
            file=sys.stderr,
        )
        return 0

    try:
        resolved = resolve(args.addr2line, elf, addresses)
    except ValueError as error:
        parser.exit(1, f"rig-addr2line: {error}\n")

    print(f"# elf: {display_path(elf)}")
    for source, lineno, line, found in records:
        print(f"{source}:{lineno}: {line}")
        for label, value in found:
            print(f"    {label} 0x{value:016x}: {resolved[value]}")

    if all(text.startswith("??") for text in resolved.values()):
        print(
            "rig-addr2line: no symbols resolved; use the unstripped tgt kernel under "
            "tgt/x86_64-unknown-trueos/<debug|release>/TRUEOS, not the published TRUEOS.elf",
            file=sys.stderr,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
