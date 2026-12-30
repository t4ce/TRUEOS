#!/usr/bin/env python3
"""Run the native-provider receipt contracts from one parameterized table."""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import time


ROOT = Path(__file__).resolve().parents[2]
TESTPY = ROOT / "tools/testpy"

# Each row names an independently reviewable production boundary. The runner
# supplies output and toolchain environment uniformly, so adding a receipt is
# a table entry rather than another top-level test entry point.
CONTRACTS: dict[str, tuple[str, ...]] = {
    "blueprint": (
        "blueprint_archives",
        "blueprint_c_alloc",
        "blueprint_c_text",
        "blueprint_check",
        "blueprint_weak_imports",
    ),
    "codex": (
        "codex_app_server",
        "codex_control_socket",
        "codex_credential_stdin",
        "codex_daemon_policy",
        "codex_data",
        "codex_executable_discovery",
        "codex_history",
        "codex_install_lock",
        "codex_misc_imports",
        "codex_native_imports",
        "codex_nfs_startup",
        "codex_oauth_ca_storage",
        "codex_native_publication",
        "codex_private_logs",
        "codex_process_groups",
        "codex_session_index",
        "codex_signals",
        "codex_socket2",
        "codex_sync_http",
        "codex_terminal_probe",
    ),
    "runtime": (
        "dns",
        "git_identity",
        "gix_fs",
        "mio_transport",
        "net_std",
        "openssl",
        "rama_tcp",
        "rama_udp",
        "rama_unix",
        "same_file",
        "std_sync_net",
        "supports_color",
        "tcp_socket",
        "tempfile_reopen",
        "terminal_surface_resize",
        "tokio_network",
        "xerj_c",
        "xerj_fs_err",
    ),
}


def selected_contracts(suites: list[str], names: list[str]) -> list[tuple[str, str]]:
    allowed = set(suites) if suites else set(CONTRACTS)
    rows = [
        (suite, name)
        for suite in CONTRACTS
        if suite in allowed
        for name in CONTRACTS[suite]
    ]
    if names:
        unknown = set(names) - {name for _, name in rows}
        if unknown:
            raise SystemExit("unknown or unselected contracts: " + ", ".join(sorted(unknown)))
        rows = [(suite, name) for suite, name in rows if name in names]
    return rows


def script_for(name: str) -> Path:
    return TESTPY / f"native_case_{name}.py"


def toolchain() -> str:
    match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    if not match:
        raise RuntimeError("repository Rust toolchain channel missing")
    return match.group(1)


def unavailable_reason(name: str) -> str | None:
    """Report host prerequisites that a source-only checkout cannot provide."""
    registry = Path.home() / ".cargo/registry/src"
    if name == "xerj_fs_err" and not list(registry.glob("*/fs-err-3.3.1")):
        return "Cargo registry does not contain the pinned fs-err 3.3.1 source"
    if name == "xerj_c":
        overlay = ROOT.parent / "TRUEOS-Blueprints/src/codex_native_c_overlay.rs"
        if not overlay.is_file():
            return f"Blueprint provider overlay is missing: {overlay}"
        text = overlay.read_text()
        providers_text = text.split("const ADDITIONAL_PROVIDERS:", 1)[1].split("];", 1)[0]
        missing = [
            f"{crate}-{version}"
            for crate, version in re.findall(r'"([^"]+)", "([^"]+)"', providers_text)
            if not list(registry.glob(f"*/{crate}-{version}"))
        ]
        if missing:
            sample = ", ".join(missing[:4])
            more = f" and {len(missing) - 4} more" if len(missing) > 4 else ""
            return f"Cargo registry is missing {len(missing)} pinned providers: {sample}{more}"
    if name == "rama_tcp":
        sysroot = Path(
            subprocess.check_output(
                ["rustup", "run", toolchain(), "rustc", "--print", "sysroot"], text=True
            ).strip()
        )
        std_net = sysroot / "lib/rustlib/src/rust/library/std/src/net"
        if std_net.is_dir() and not any(
            "from_native_socket" in path.read_text(errors="ignore")
            for path in std_net.rglob("*.rs")
        ):
            return "host std lacks native socket transfer; this fixture requires the patched TRUEOS std"
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", action="append", choices=CONTRACTS)
    parser.add_argument("--case", action="append", help="contract name without the test_native_ prefix")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--output", type=Path, default=ROOT / "tgt/testpy-native-receipts")
    parser.add_argument("--cache", type=Path, default=ROOT / "tgt/testpy-native")
    args = parser.parse_args()
    rows = selected_contracts(args.suite, args.case)
    if args.list:
        for suite, name in rows:
            print(f"{suite:10} {name}")
        return 0

    missing = [(suite, name, script_for(name)) for suite, name in rows if not script_for(name).is_file()]
    if missing:
        for _, name, path in missing:
            print(f"missing {name}: {path}", file=sys.stderr)
        return 2

    output = args.output.resolve()
    failures: list[str] = []
    skipped: list[str] = []
    started = time.monotonic()
    for suite, name in rows:
        script = script_for(name)
        case_output = output / suite / name
        case_output.mkdir(parents=True, exist_ok=True)
        reason = unavailable_reason(name)
        if reason:
            (case_output / "SKIP.txt").write_text(reason + "\n")
            skipped.append(name)
            print(f"skip {suite}/{name}: {reason}", flush=True)
            continue
        env = dict(os.environ)
        # A wrapper changes rustc's crate cfg. Cargo does not distinguish
        # those effects from artifacts in another contract's cache entry.
        if "RUSTC_WRAPPER" in script.read_text():
            env.pop("TRUEOS_NATIVE_TARGET_CACHE", None)
        else:
            env["TRUEOS_NATIVE_TARGET_CACHE"] = str(args.cache.resolve())
        command = [sys.executable, str(script), "--output", str(case_output)]
        case_started = time.monotonic()
        with (case_output / "runner.log").open("w") as log:
            result = subprocess.run(
                command,
                cwd=ROOT,
                env=env,
                stdout=log,
                stderr=subprocess.STDOUT,
                timeout=600,
            )
        seconds = time.monotonic() - case_started
        if result.returncode:
            failures.append(name)
            print(f"FAIL {suite}/{name} ({seconds:.1f}s) log={case_output / 'runner.log'}", flush=True)
        else:
            print(f"ok   {suite}/{name} ({seconds:.1f}s)", flush=True)

    passed = len(rows) - len(failures) - len(skipped)
    print(
        f"\n{passed} of {len(rows)} contracts passed, {len(skipped)} skipped, "
        f"{len(failures)} failed in {time.monotonic() - started:.1f}s"
    )
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
