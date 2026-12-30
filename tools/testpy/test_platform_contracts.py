#!/usr/bin/env python3
"""Run the strict platform-import auditor against positive, negative, and real ELF inputs."""

from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile

import audit_platform_contracts as audit


ROOT = Path(__file__).resolve().parents[2]
AUDITOR = ROOT / "tools/testpy/audit_platform_contracts.py"


def object_tree(root: Path, symbol: str) -> Path:
    builtins = root / ("buildins-" + symbol)
    obj = builtins / "objects/fixture/module.stripped.o"
    obj.parent.mkdir(parents=True)
    source = root / f"{symbol}.c"
    source.write_text(f"extern void {symbol}(void); void fixture(void) {{ {symbol}(); }}\n")
    subprocess.run([
        "cc", "-O0", "-fno-pie", "-fno-stack-protector", "-c", str(source), "-o", str(obj),
    ], check=True)
    return builtins


def strict(builtins: Path, output: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run([
        sys.executable, str(AUDITOR), "--builtins", str(builtins), "--strict", "--output", str(output),
    ], capture_output=True, text=True)


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="trueos-platform-audit-") as temporary:
        root = Path(temporary)
        known = object_tree(root, "trueos_cabi_env_var")
        receipt = root / "known.json"
        passed = strict(known, receipt)
        assert passed.returncode == 0, passed.stderr
        data = json.loads(receipt.read_text())
        assert data["unknown_resolver_imports"] == []
        assert "trueos_cabi_env_var" in data["declared_kernel_exports"]

        unknown = object_tree(root, "trueos_missing_contract_symbol")
        rejected = strict(unknown, root / "unknown.json")
        assert rejected.returncode == 1
        assert "1 unresolved imported symbols" in rejected.stderr
        rejected_data = json.loads((root / "unknown.json").read_text())
        assert rejected_data["unknown_resolver_imports"] == ["trueos_missing_contract_symbol"]

    real = ROOT / "tgt/buildins/release"
    if list(real.glob("objects/*/module.stripped.o")):
        result = audit.audit(real)
        assert result["unknown_resolver_imports"] == [], result["unknown_resolver_imports"]
        assert result["declared_kernel_exports"]
        print(f"platform audit: {result['consumer_count']} real builtins, zero unresolved imports")
    else:
        print("platform audit: strict positive and negative fixture gates passed")


if __name__ == "__main__":
    main()
