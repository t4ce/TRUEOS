#!/usr/bin/env python3
"""Run every testpy guardrail in parallel from one repository-level entry point."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
import re
import subprocess
import sys
import time


ROOT = Path(__file__).resolve().parents[2]
TESTPY = ROOT / "tools/testpy"


@dataclass(frozen=True)
class Task:
    label: str
    command: tuple[str, ...]


def tasks(jobs: int, output: Path, categories: set[str]) -> list[Task]:
    selected: list[Task] = []
    if "gates" in categories:
        selected.extend(
            [
                Task(
                    "gate:source-unit",
                    (sys.executable, str(TESTPY / "run_src_unit_tests.py"), "--jobs", str(jobs)),
                ),
                Task(
                    "gate:native-contracts",
                    (sys.executable, str(TESTPY / "run_native_contracts.py"), "--output", str(output / "native-receipts")),
                ),
                Task(
                    "gate:workspace-host",
                    (sys.executable, str(TESTPY / "run_workspace_host_tests.py")),
                ),
            ]
        )
    if "scripts" in categories:
        for script in sorted(TESTPY.glob("test_*.py")):
            command = [sys.executable, str(script)]
            source = script.read_text(errors="ignore")
            if re.search(
                r"add_argument\([^\n]*['\"]--output['\"][^\n]*required\s*=\s*True",
                source,
            ):
                command.extend(("--output", str(output / script.stem)))
            selected.append(Task(script.name, tuple(command)))
    return selected


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("--timeout", type=int, default=1800)
    parser.add_argument("--output", type=Path, default=ROOT / "tgt/testpy-all")
    parser.add_argument(
        "--category", action="append", choices=("gates", "scripts"), default=None,
        help="run only the selected category (repeatable; default: both)",
    )
    parser.add_argument("--select", action="append", default=[], help="substring filter for task labels")
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    categories = set(args.category or ("gates", "scripts"))
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    selected = tasks(max(1, args.jobs), output, categories)
    if args.select:
        selected = [
            task for task in selected
            if any(needle in task.label for needle in args.select)
        ]
    if args.list:
        print("\n".join(task.label for task in selected))
        return 0
    if not selected:
        print("no testpy tasks matched", file=sys.stderr)
        return 2

    failures: list[str] = []
    started = time.monotonic()

    def execute(task: Task) -> tuple[Task, float, int, str]:
        task_started = time.monotonic()
        try:
            result = subprocess.run(
                task.command,
                cwd=ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=args.timeout,
            )
            detail = result.stdout
            code = result.returncode
        except subprocess.TimeoutExpired as error:
            detail = str(error.stdout or "") + f"\nTimeout after {args.timeout}s\n"
            code = 124
        log = output / (re.sub(r"[^A-Za-z0-9_.-]+", "_", task.label) + ".log")
        log.write_text(detail)
        return task, time.monotonic() - task_started, code, str(log)

    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futures = {pool.submit(execute, task): task for task in selected}
        for future in as_completed(futures):
            task, seconds, code, log = future.result()
            if code:
                failures.append(task.label)
                print(f"FAIL {task.label} ({seconds:.1f}s) log={log}", flush=True)
            else:
                print(f"ok   {task.label} ({seconds:.1f}s)", flush=True)

    print(
        f"\n{len(selected) - len(failures)} of {len(selected)} testpy tasks passed "
        f"in {time.monotonic() - started:.1f}s"
    )
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
