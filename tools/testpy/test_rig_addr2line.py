#!/usr/bin/env python3
"""Tests for feeding kernel addresses from rig logs to addr2line."""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/rig-addr2line.py"


class RigAddr2lineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.repo = Path(self.temporary.name)
        self.record = self.repo / "addr2line-record.json"
        self.addr2line = self.repo / "fake-addr2line"
        self.addr2line.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "addresses = sys.stdin.read().splitlines()\n"
            "Path(os.environ['FAKE_ADDR2LINE_RECORD']).write_text(json.dumps({\n"
            "    'argv': sys.argv[1:],\n"
            "    'stdin': addresses,\n"
            "}))\n"
            "unknown = int(os.environ.get('FAKE_ADDR2LINE_UNKNOWN', '0'), 0)\n"
            "for line in addresses:\n"
            "    value = int(line, 16)\n"
            "    if value == unknown:\n"
            "        print('?? ??:0')\n"
            "    else:\n"
            "        print(f'fn_{value:x} at src/fixture.rs:{value & 0xff}')\n"
        )
        self.addr2line.chmod(0o755)

    def invoke(self, *arguments: str, unknown: str = "0") -> tuple[subprocess.CompletedProcess[str], dict]:
        env = dict(
            os.environ,
            TRUEOS_REPO=str(self.repo),
            FAKE_ADDR2LINE_RECORD=str(self.record),
            FAKE_ADDR2LINE_UNKNOWN=unknown,
        )
        completed = subprocess.run(
            [sys.executable, str(SCRIPT), *arguments],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        record = json.loads(self.record.read_text()) if self.record.exists() else {}
        return completed, record

    def test_symbolizes_kernel_fields_and_ignores_guest_rips(self) -> None:
        elf = self.repo / "kernel.elf"
        elf.write_bytes(b"fixture")
        log = self.repo / "rig.log"
        log.write_text(
            "[global] [info] boot: ok\n"
            "[global] [warn] stack trace (3 frames)\n"
            "[global] [warn]   #0  rbp=0xFFFF800000001000 rip=0xFFFFFFFF80123450\n"
            "[global] [warn]   #1  rbp=0xFFFF800000001020 rip=0xFFFFFFFF809ABCDE\n"
            "[global] [error] panic-context: rip=0xFFFFFFFF80ABCDEF rsp=0xFFFF800000002000 rbp=0xFFFF800000001000\n"
            "[hv] [info] hv-guest-alloc: vm0 global ok caller=0xFFFFFFFF80123450 caller1=0x0 caller2=0xFFFFFFFF8056AF51\n"
            "[global] [error] RIP=0xffffffff80deadbeef CS=0x8\n"
            "[hv] [info] hv: vm0 reporting: host stop request consumed at rip=0xFFFFFFFF8056AF51\n"
            "[hv] [info] hv: vm0-1 reporting: symbolize_hint=addr2line -e TRUEOS.full.elf 0xFFFFFFFF8056AF51\n"
            "[hv] [warn] hv: vm0 reporting: vmwrite failed field=0x1 val=0x0 instr_err=1 rip=0xFFFFFFFF80FEDCBA\n"
            "[global] [info] unrelated pointer 0xFFFFFFFF80123450\n"
        )

        completed, record = self.invoke(
            str(log), "--elf", str(elf), "--addr2line", str(self.addr2line)
        )

        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(record["argv"], ["-f", "-C", "-p", "-e", str(elf)])
        self.assertEqual(
            record["stdin"],
            [
                "0xffffffff80123450",
                "0xffffffff809abcde",
                "0xffffffff80abcdef",
                "0xffffffff8056af51",
                "0xffffffff80deadbeef",
                "0xffffffff80fedcba",
            ],
        )
        output = completed.stdout
        self.assertIn("# elf: kernel.elf", output)
        self.assertIn(
            "rig.log:3: [global] [warn]   #0  rbp=0xFFFF800000001000 rip=0xFFFFFFFF80123450",
            output,
        )
        self.assertIn(
            "    rip 0xffffffff80123450: fn_ffffffff80123450 at src/fixture.rs:80",
            output,
        )
        self.assertIn("rip 0xffffffff80abcdef: fn_ffffffff80abcdef at src/fixture.rs:", output)
        self.assertIn("RIP 0xffffffff80deadbeef: fn_ffffffff80deadbeef at src/fixture.rs:", output)
        self.assertIn("caller 0xffffffff80123450: fn_ffffffff80123450 at src/fixture.rs:", output)
        self.assertIn("caller2 0xffffffff8056af51: fn_ffffffff8056af51 at src/fixture.rs:", output)
        self.assertNotIn("caller1 0x", output)
        self.assertNotIn("host stop request consumed", output)
        self.assertNotIn("symbolize_hint", output)
        self.assertNotIn("unrelated pointer", output)

    def test_uses_newest_tgt_elf_and_latest_log_by_default(self) -> None:
        log_dir = self.repo / "bld/baremetal-logs"
        log_dir.mkdir(parents=True)
        log = log_dir / "trueos-baremetal.0.log"
        log.write_text("[global] [error] panic-context: rip=0xFFFFFFFF80123450\n")
        (log_dir / "LatestOfThree.logs").symlink_to(log.name)

        debug = self.repo / "tgt/x86_64-unknown-trueos/debug/TRUEOS"
        release = self.repo / "tgt/x86_64-unknown-trueos/release/TRUEOS"
        for path in (debug, release):
            path.parent.mkdir(parents=True)
            path.write_bytes(path.parent.name.encode())
        os.utime(debug, ns=(1_000_000_000, 1_000_000_000))
        os.utime(release, ns=(2_000_000_000, 2_000_000_000))

        completed, record = self.invoke("--addr2line", str(self.addr2line))
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(record["argv"], ["-f", "-C", "-p", "-e", str(release)])
        self.assertIn("bld/baremetal-logs/LatestOfThree.logs:1:", completed.stdout)
        self.assertIn("# elf: tgt/x86_64-unknown-trueos/release/TRUEOS", completed.stdout)

        self.record.unlink()
        completed, record = self.invoke(
            "--profile", "debug", "--addr2line", str(self.addr2line)
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(record["argv"], ["-f", "-C", "-p", "-e", str(debug)])

    def test_reports_empty_logs_and_unstripped_elf_hint(self) -> None:
        elf = self.repo / "kernel.elf"
        elf.write_bytes(b"fixture")
        empty = self.repo / "empty.log"
        empty.write_text("[global] [info] boot: ok\n")

        completed, record = self.invoke(
            str(empty), "--elf", str(elf), "--addr2line", str(self.addr2line)
        )
        self.assertEqual(completed.returncode, 0)
        self.assertEqual(record, {})
        self.assertIn("no kernel addresses found", completed.stderr)

        log = self.repo / "panic.log"
        log.write_text("[global] [error] panic-context: rip=0xFFFFFFFF80123450\n")
        completed, _ = self.invoke(
            str(log),
            "--elf",
            str(elf),
            "--addr2line",
            str(self.addr2line),
            unknown="0xffffffff80123450",
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn("no symbols resolved", completed.stderr)

        completed, _ = self.invoke(str(log), "--elf", str(self.repo / "missing.elf"))
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("kernel ELF not found", completed.stderr)

    def test_kernel_profiles_keep_symbols_and_line_tables(self) -> None:
        profiles = tomllib.loads((ROOT / "Cargo.toml").read_text())["profile"]
        for name in ("dev", "release"):
            self.assertEqual(profiles[name]["debug"], "line-tables-only")
            self.assertEqual(profiles[name]["strip"], "none")


if __name__ == "__main__":
    unittest.main()
