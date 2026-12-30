#!/usr/bin/env python3
"""Compile and run self-contained #[test] modules from the live kernel source.

The kernel is built for x86_64-unknown-trueos with its binary test target
disabled. Each module in MODULES is compiled unchanged on the host in its own
small test crate. This intentionally admits only modules that need no kernel
fixture; hardware-facing modules keep their purpose-built integration harnesses.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]

# Keep this list explicit: removing a module or its tests must show up as a
# reviewable test-coverage change instead of silently reducing discovery.
MODULES = (
    "src/allocators/watermark.rs",
    "src/disc/aligned_buf.rs",
    "src/efi/acpi/i2c_hid.rs",
    "src/gpu/native_xelp.rs",
    "src/hv/cooperative_stop.rs",
    "src/hv/execution_policy.rs",
    "src/hv/lifecycle.rs",
    "src/intel/display/tgl_ui4_layout.rs",
    "src/intel/gpgpu/artifacts/embedded.rs",
    "src/intel/interrupts/demux.rs",
    "src/intel/interrupts/generation.rs",
    "src/intel/media/hls.rs",
    "src/intel/media/sfc_cmd.rs",
    "src/intel/render/color_output_admission.rs",
    "src/intel/render/native_font_probe_contract.rs",
    "src/mio_compat/progress.rs",
    "src/mmio.rs",
    "src/net/interrupts/registers.rs",
    "src/net/iwl_ax201_data.rs",
    "src/net/iwl_ax201_fw.rs",
    "src/net/laptop_profile.rs",
    "src/net/poll_cadence.rs",
    "src/net/r8125/stall_deadline.rs",
    "src/net/tcp_tx_queue.rs",
    "src/net/tls_flow.rs",
    "src/net/wifi_boot.rs",
    "src/pci/firmware_bar_wire.rs",
    "src/power/hwp_policy.rs",
    "src/power/rapl_math.rs",
    "src/process_environment.rs",
    "src/r/blocking/thread_metrics.rs",
    "src/r/compute_budget.rs",
    "src/r/fs/native_request_progress.rs",
    "src/r/io/async_fs_progress.rs",
    "src/r/io/designware_i2c.rs",
    "src/r/io/hid_touchpad.rs",
    "src/r/io/i2c_hid.rs",
    "src/r/io/input_combo_policy.rs",
    "src/r/io/ps2_controller.rs",
    "src/r/io/ps2_keyboard.rs",
    "src/r/net/happy_eyeballs.rs",
    "src/r/services/download_queue.rs",
    "src/r/services/hid_udp_sequence.rs",
    "src/r/services/live_video_queue.rs",
    "src/r/services/shell3_hex_font.rs",
    "src/r/threads/exit_trace.rs",
    "src/r/threads/stack.rs",
    "src/spirit/codex_handoff/geometry.rs",
    "src/turbo/vnni.rs",
    "src/ui4/blueprint_ui4/display_registry.rs",
    "src/ui4/button_outline_geometry.rs",
    "src/ui4/chroma_geometry.rs",
    "src/ui4/chroma_layout.rs",
    "src/ui4/codex_attachments.rs",
    "src/ui4/codex_prompt_editor.rs",
    "src/ui4/collapse_animation/raster.rs",
    "src/ui4/damage.rs",
    "src/ui4/display_fade_curve.rs",
    "src/ui4/h264_capture_session.rs",
    "src/ui4/h264_capture_timing.rs",
    "src/ui4/layer_contract.rs",
    "src/ui4/rdp_media_queue.rs",
    "src/ui4/video_presentation_timing.rs",
    "src/ui4/window_arc.rs",
    "src/usb3/cdc.rs",
    "src/usb3/hid/mouse_report.rs",
    "src/usb3/hid/pointer_group.rs",
    "src/virtio_gpu_logo/scanout.rs",
    "src/workers/application_policy.rs",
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


def harness(source: Path) -> str:
    return (
        "#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]\n"
        "extern crate alloc;\n"
        f"#[path={json.dumps(str(source))}]\n"
        "mod subject;\n"
    )


def run_module(relative: str, work_root: Path, channel: str) -> tuple[str, int, str | None]:
    source = (ROOT / relative).resolve()
    if not source.is_file():
        return relative, 0, "source file is missing"
    if "#[test]" not in source.read_text():
        return relative, 0, "no #[test] functions remain in the source"

    module_dir = work_root / relative.replace("/", "_")
    module_dir.mkdir()
    harness_path = module_dir / "harness.rs"
    binary = module_dir / "unit-tests"
    harness_path.write_text(harness(source))
    compiled = subprocess.run(
        [
            "rustc",
            "+" + channel,
            "--edition=2024",
            "--test",
            "-Awarnings",
            str(harness_path),
            "-o",
            str(binary),
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if compiled.returncode:
        return relative, 0, compiled.stderr.strip()

    listing = subprocess.run(
        [str(binary), "--list"], capture_output=True, text=True
    )
    if listing.returncode:
        return relative, 0, listing.stderr.strip()
    discovered = sum(line.endswith(": test") for line in listing.stdout.splitlines())
    executed = subprocess.run(
        [str(binary)],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if executed.returncode:
        return relative, discovered, (executed.stdout + executed.stderr).strip()
    result = re.search(r"test result: ok\. (\d+) passed; 0 failed;", executed.stdout)
    if result is None:
        return relative, discovered, "test binary exited successfully without a test summary"
    passed = int(result.group(1))
    if passed != discovered:
        return relative, passed, f"discovered {discovered} tests but executed {passed}"
    return relative, passed, None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument(
        "--module",
        action="append",
        choices=MODULES,
        help="run only this repository-relative module (repeatable)",
    )
    parser.add_argument("--list", action="store_true", help="print registered modules")
    args = parser.parse_args()

    selected = tuple(args.module) if args.module else MODULES
    if args.list:
        print("\n".join(selected))
        return 0
    if len(set(MODULES)) != len(MODULES):
        raise RuntimeError("duplicate module in MODULES")

    channel = toolchain()
    failures: list[tuple[str, str]] = []
    passed = 0
    completed = 0
    with tempfile.TemporaryDirectory(prefix="trueos-src-unit-tests-") as temporary:
        work_root = Path(temporary)
        with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
            pending = {
                pool.submit(run_module, module, work_root, channel): module
                for module in selected
            }
            for future in as_completed(pending):
                module, count, error = future.result()
                completed += 1
                if error:
                    failures.append((module, error))
                    print(f"FAIL {module}")
                else:
                    passed += count
                    print(f"ok   {module} ({count} tests)")

    if failures:
        print(f"\n{len(failures)} of {completed} modules failed:")
        for module, error in sorted(failures):
            print(f"\n--- {module} ---\n{error}")
        return 1
    print(f"\n{completed} modules, {passed} source unit tests passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
