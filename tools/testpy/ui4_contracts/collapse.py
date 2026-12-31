#!/usr/bin/env python3
"""Run production terminal collapse code against mocked leases and UI4 storage."""
from pathlib import Path
import subprocess
import tempfile

from source_contract import between, function, toolchain

ROOT = Path(__file__).resolve().parents[3]


def main():
    terminal = between("src/ui4/blueprint_ui4/collapse_api.rs", "// Terminal icons use")
    with tempfile.TemporaryDirectory(prefix="trueos-ui4-collapse-") as directory:
        work = Path(directory)
        (work / "src").mkdir()
        (work / "Cargo.toml").write_text('''[package]
name = "trueos-ui4-collapse-tests"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
spin = "0.10.0"
''')
        (work / "src/lib.rs").write_bytes((ROOT / "tools/testpy/ui4_collapse/harness.rs").read_bytes())
        (work / "src/terminal.rs").write_text(terminal)
        binding = "\n".join(function("src/shell3/tui.rs", name) for name in (
            "bind_ui4_window", "has_local_lease", "window_for_vm", "vm_for_window", "vm_run_for_window",
        ))
        (work / "src/shell_binding.rs").write_text(binding)
        subprocess.run(["cargo", "+" + toolchain(), "test", "--offline", "--target", "x86_64-unknown-linux-gnu"],
                       cwd=work, check=True)


if __name__ == "__main__":
    main()
