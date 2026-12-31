"""Run parameterized testpy case modules with consistent isolation and logs."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import os
from pathlib import Path
import subprocess
import sys
import time


ROOT = Path(__file__).resolve().parents[2]
TESTPY = ROOT / "tools/testpy"


def run_suite(
    cases: dict[str, str], description: str, retired: dict[str, str] | None = None,
) -> int:
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--case", action="append", choices=cases)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--output", type=Path, default=ROOT / "tgt/testpy-case-suites")
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    selected = {name: cases[name] for name in (args.case or cases)}
    if args.list:
        for name, module in selected.items():
            print(f"{name:28} {module}.py")
        for name, reason in (retired or {}).items():
            print(f"retired {name}: {reason}")
        return 0

    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    failures: list[str] = []
    started = time.monotonic()

    def execute(name: str, module: str) -> tuple[str, float, int, str]:
        path = TESTPY / f"{module}.py"
        if not path.is_file():
            return name, 0.0, 2, f"case module is missing: {path}\n"
        log_path = output / f"{module}.log"
        case_started = time.monotonic()
        try:
            result = subprocess.run(
                [sys.executable, str(path)],
                cwd=ROOT,
                env=os.environ.copy(),
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=args.timeout,
            )
            detail = result.stdout
            code = result.returncode
        except subprocess.TimeoutExpired as error:
            detail = (error.stdout or "") + f"\nTimeout after {args.timeout}s\n"
            code = 124
        log_path.write_text(detail)
        return name, time.monotonic() - case_started, code, detail

    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futures = {
            pool.submit(execute, name, module): name
            for name, module in selected.items()
        }
        for future in as_completed(futures):
            name, seconds, code, _ = future.result()
            if code:
                failures.append(name)
                print(f"FAIL {name} ({seconds:.1f}s) log={output / (cases[name] + '.log')}", flush=True)
            else:
                print(f"ok   {name} ({seconds:.1f}s)", flush=True)

    passed = len(selected) - len(failures)
    print(
        f"\n{passed} of {len(selected)} cases passed in "
        f"{time.monotonic() - started:.1f}s"
    )
    return bool(failures)
