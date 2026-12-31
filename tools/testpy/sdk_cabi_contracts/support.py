"""Shared source extraction and host-rustc execution for CABI contracts."""

from __future__ import annotations

from pathlib import Path
import re
import subprocess
import tempfile

from source_slice import item


ROOT = Path(__file__).resolve().parents[3]
SDK_ROOT = ROOT.parent / "TRUEOS-V"
TESTPY = ROOT / "tools/testpy"


def toolchain() -> str:
    match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    if not match:
        raise RuntimeError("repository Rust toolchain channel missing")
    return match.group(1)


def compile_and_run(label: str, source: str, channel: str) -> None:
    with tempfile.TemporaryDirectory(prefix=f"trueos-cabi-{label}-") as temporary:
        directory = Path(temporary)
        rust = directory / "tests.rs"
        binary = directory / "tests"
        rust.write_text(source)
        subprocess.run(
            [
                "rustc",
                "+" + channel,
                "--edition=2024",
                "--test",
                "-Dwarnings",
                "--target",
                "x86_64-unknown-linux-gnu",
                str(rust),
                "-o",
                str(binary),
            ],
            check=True,
            timeout=60,
        )
        print(f"=== {label} ===", flush=True)
        subprocess.run([str(binary), "--test-threads=1"], check=True, timeout=60)
