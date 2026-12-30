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
import os
from pathlib import Path
import re
import subprocess
import tempfile

from source_contract import constant, item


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
    "src/efi/smbios.rs",
    "src/intel/render/picasso_vue_compare.rs",
    "src/intel/render/shader_control_quarantine.rs",
    "src/net/iwl_ax201_scan.rs",
    "src/r/services/hull_font_service.rs",
    "src/spirit/gpu_logger.rs",
)

COMMON_PRELUDE = r'''
#[macro_export] macro_rules! log_info { ($($tokens:tt)*) => {}; }
#[macro_export] macro_rules! log_warn { ($($tokens:tt)*) => {}; }
#[macro_export] macro_rules! log_error { ($($tokens:tt)*) => {}; }
#[macro_export] macro_rules! log_debug { ($($tokens:tt)*) => {}; }
#[macro_export] macro_rules! log_important { ($($tokens:tt)*) => {}; }
'''

# A shim supplies only the kernel-side boundary named by an otherwise pure
# module. The production module and every inline test are included unchanged.
SHIMS = {
    "src/intel/render/picasso_vue_compare.rs": r'''
mod intel { pub fn dma_flush(_: *const u8, _: usize) {} }
struct ResidentRenderBuffer { gpu_base: u64, storage_bytes: usize, storage_virt: *mut u8 }
#[derive(Clone, Copy)]
struct VsStorageBinding { gpu_addr: u64, byte_len: u32 }
struct NativeVf { vs_storage_bindings: [VsStorageBinding; 3] }
struct ResidentChurnForward {
    geometry: ResidentRenderBuffer, camera: ResidentRenderBuffer,
    instances: ResidentRenderBuffer, compacted_indices: ResidentRenderBuffer,
    indirect_args: ResidentRenderBuffer, native_vf: NativeVf,
    vertex_gpu_addr: u64, vertex_bytes: u32, vertex_stride: u32,
    index_gpu_addr: u64, index_bytes: u32,
}
@PICASSO_RECORD@
''',
    "src/r/services/hull_font_service.rs": r'''
extern crate self as embassy_sync;
extern crate self as spin;
extern crate self as trueos_time;
pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self { Self(std::sync::Mutex::new(value)) }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> { self.0.lock().unwrap() }
}
#[derive(Clone, Copy)]
pub struct Duration(u64);
impl Duration { pub const fn from_millis(ms: u64) -> Self { Self(ms) } }
pub struct Timer;
impl Timer { pub async fn after(_: Duration) {} }
pub mod signal {
    use std::{marker::PhantomData, sync::Mutex};
    pub struct Signal<M, T>(Mutex<Option<T>>, PhantomData<M>);
    impl<M, T> Signal<M, T> {
        pub const fn new() -> Self { Self(Mutex::new(None), PhantomData) }
        pub fn signal(&self, value: T) { *self.0.lock().unwrap() = Some(value); }
        pub async fn wait(&self) -> T {
            loop {
                if let Some(value) = self.0.lock().unwrap().take() { return value; }
                std::thread::yield_now();
            }
        }
    }
}
mod wait { pub struct EmbassySpinRawMutex; }
mod ui4 {
    pub mod text_blit {
        pub fn stamp() -> u64 { 0 }
        pub fn nanos(ticks: u64) -> u64 { ticks }
    }
    pub fn output_dimensions() -> Option<(u32, u32)> { None }
    pub fn physical_extent_pixels(_: u32, _: u32) -> Option<(u32, u32)> { None }
}
mod intel {
    pub fn physical_extent_pixels_fraction(_: u32, _: u32, _: u32) -> Option<(u32, u32)> { None }
}
mod r { pub mod blocking {
    pub type BlockingJobFn = Box<dyn FnOnce() + Send + 'static>;
    pub fn try_spawn_blocking_job_with_purpose(
        _: BlockingJobFn, _: &'static str,
    ) -> Result<(), BlockingJobFn> { Err(Box::new(|| {})) }
} }
''',
    "src/spirit/gpu_logger.rs": r'''
extern crate self as spin;
extern crate self as trueos_time;
pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self { Self(std::sync::Mutex::new(value)) }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> { self.0.lock().unwrap() }
}
#[derive(Clone, Copy)]
pub struct Instant(std::time::Instant);
impl Instant {
    pub fn now() -> Self { Self(std::time::Instant::now()) }
    pub fn as_millis(&self) -> u64 { self.0.elapsed().as_millis() as u64 }
}
struct SpiritSurfaceLayout { width: u32, height: u32, pitch_bytes: u32, byte_len: usize }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GpgpuRect { x: i32, y: i32, width: u32, height: u32 }
impl GpgpuRect {
    const fn new(x: i32, y: i32, width: u32, height: u32) -> Self { Self { x, y, width, height } }
}
#[derive(Clone, Copy)]
struct GpgpuSolidRect { rect: GpgpuRect, color_rgba: u32 }
mod intel { pub mod gpgpu { pub(crate) use crate::{GpgpuRect, GpgpuSolidRect}; } }
''',
    "src/net/iwl_ax201_scan.rs": r'''
mod net {
    #[path = "@ROOT@/src/net/iwl_ax201_fw.rs"]
    pub mod iwl_ax201_fw;
    pub mod wifi {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum WifiSecurity { Open, WEP, WPA, WPA2, WPA3, Unknown }
        #[derive(Clone, Debug)]
        pub struct WifiNetwork {
            pub ssid: String,
            pub bssid: [u8; 6],
            pub channel: u8,
            pub signal_dbm: i8,
            pub security: WifiSecurity,
            pub frequency_mhz: u16,
        }
    }
}
''',
    "src/efi/smbios.rs": r'''
mod limine {
    pub fn smbios_entry_point_addresses() -> Option<(u64, u64)> { None }
    pub fn try_as_phys_addr(_: u64) -> Option<u64> { None }
    pub fn memmap_contains_phys_range(_: u64, _: usize) -> bool { false }
}
mod pci { pub mod mmio {
    pub fn map_mmio_region_exact(_: u64, _: usize) -> Result<std::ptr::NonNull<u8>, ()> { Err(()) }
} }
''',
}

CARGO_MODULES = {"src/r/services/hull_font_service.rs"}


def toolchain() -> str:
    match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    if not match:
        raise RuntimeError("repository Rust toolchain channel missing")
    return match.group(1)


def harness(relative: str, source: Path) -> str:
    shim = SHIMS.get(relative, "").replace("@ROOT@", ROOT.as_posix())
    if relative == "src/intel/render/picasso_vue_compare.rs":
        pipeline = "src/intel/render/pipeline.rs"
        shim = shim.replace(
            "@PICASSO_RECORD@",
            constant(pipeline, "PICASSO_VUE_POSITION_RECORD_DWORDS") + "\n"
            + constant(pipeline, "PICASSO_VUE_PBR_RECORD_DWORDS") + "\n"
            + item(pipeline, "picasso_vue_record_dwords"),
        )
    if shim:
        return (
            "#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]\n"
            "extern crate alloc;\n"
            + COMMON_PRELUDE + shim
            + "mod subject { include!(" + json.dumps(str(source)) + "); use super::*; }\n"
        )
    return (
        "#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]\n"
        "extern crate alloc;\n"
        + COMMON_PRELUDE
        + shim
        + "\n"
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
    included_source = source
    if relative in SHIMS:
        # include! cannot retain inner module docs after the outer shim items.
        # Normalizing only those documentation markers keeps every executable
        # token and every inline test byte-for-byte unchanged in the fixture.
        included_source = module_dir / "source.rs"
        included_source.write_text(re.sub(r"(?m)^//!", "//", source.read_text()))
    harness_path.write_text(harness(relative, included_source))
    if relative in CARGO_MODULES:
        (module_dir / "Cargo.toml").write_text(
            '[package]\nname="trueos-source-unit"\nversion="0.0.0"\nedition="2024"\n'
            '[workspace]\n[lib]\npath="harness.rs"\n[dependencies]\n'
            f'microfont={{path={json.dumps(str(ROOT / "vendor/microfont"))},default-features=false,features=["raster"]}}\n'
            'libm="0.2"\n'
        )
        executed = subprocess.run(
            ["cargo", "+" + channel, "test", "--offline", "--quiet",
             "--manifest-path", str(module_dir / "Cargo.toml"),
             "--target", "x86_64-unknown-linux-gnu", "--", "--test-threads=1"],
            cwd=module_dir, capture_output=True, text=True,
            env={**os.environ, "CARGO_TARGET_DIR": str(ROOT / "tgt/host-src-unit-tests")},
        )
        if executed.returncode:
            return relative, 0, (executed.stdout + executed.stderr).strip()
        result = re.search(r"test result: ok\. (\d+) passed; 0 failed;", executed.stdout)
        if result is None:
            return relative, 0, "Cargo test exited without a pass summary"
        return relative, int(result.group(1)), None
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
