#!/usr/bin/env python3
"""Run the production typed MMIO register and region unit tests on the host."""

import json
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def main() -> None:
    source = ROOT / "src/mmio.rs"
    with tempfile.TemporaryDirectory(prefix="trueos-mmio-regs-") as directory:
        work = Path(directory)
        harness = work / "harness.rs"
        harness.write_text(f"#[path = {json.dumps(str(source))}] mod mmio;\n")
        binary = work / "tests"
        subprocess.run(
            ["rustc", "--edition=2024", "--test", str(harness), "-o", str(binary)],
            cwd=ROOT,
            check=True,
        )
        subprocess.run([str(binary)], check=True)


if __name__ == "__main__":
    main()
