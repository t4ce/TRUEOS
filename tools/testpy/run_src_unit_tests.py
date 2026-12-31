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
    # Composite entries include their sibling #[path] fixtures in the same
    # compile: print2d also runs pwg_raster, and patch_cube also runs maxpix.
    "src/r/print2d_tests.rs",
    "src/power/hfi.rs",
    "src/intel/opencl/value.rs",
    "src/r/services/mcp_http.rs",
    "src/r/services/hyperv_mcp_http.rs",
    "src/ui4/chroma_animation.rs",
    "src/shell3/system/link_model.rs",
    "src/r/fs/content_type_boundary.rs",
    "src/r/net/image_retry.rs",
    "src/r/net/download_diagnostics.rs",
    "src/intel/gna/keyword_affine.rs",
    "src/r/io/calculator_cabi.rs",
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
    "src/intel/gna/keyword_affine.rs": r'''
#[derive(Clone, Copy)]
struct Device;
impl Device {
    pub async fn score(&mut self, _: &mut [u8], _: u32, _: u32, _: core::ops::Range<usize>)
        -> Result<(), &'static str> { Ok(()) }
}
''',
}

CARGO_DEPENDENCIES = {
    "src/r/services/hull_font_service.rs": (
        'microfont={path=' + json.dumps(str(ROOT / "vendor/microfont"))
        + ',default-features=false,features=["raster"]}\nlibm="0.2"\n'
    ),
    "src/r/services/mcp_http.rs": 'serde_json="1.0"\n',
    "src/r/services/hyperv_mcp_http.rs": 'serde_json="1.0"\n',
    "src/ui4/chroma_animation.rs": 'libm="0.2"\n',
    "src/shell3/system/link_model.rs": (
        'heapless="0.9.3"\nspin="0.10"\n'
        + 'trueos-terminal={path=' + json.dumps(str(ROOT / "crates/trueos-terminal")) + '}\n'
    ),
    "src/r/fs/content_type_boundary.rs": (
        'infer={path=' + json.dumps(str(ROOT.parent / "TRUEOS-V/vendor/infer")) + '}\n'
    ),
    "src/r/net/image_retry.rs": 'httpdate="1.0.3"\n',
    "src/r/net/download_diagnostics.rs": 'serde_json="1.0"\nsha2="=0.10.9"\n',
    "src/r/io/calculator_cabi.rs": (
        'trueos-math={path=' + json.dumps(str(ROOT / "crates/trueos-math")) + ',features=["alloc"]}\n'
    ),
}

DEFERRED_MODULES = {
    "src/intel/patch_cube_tests.rs": (
        "depends on runtime-registered cube-patch/maxpix app shader packages; "
        "this is package integration coverage rather than a pure source unit"
    ),
    "src/intel/maxpix_tests.rs": (
        "part of the shader module's runtime app-package pipeline tests"
    ),
    "src/intel/gpgpu/operations/helio_retained_transform.rs": (
        "include! fragment in the gpgpu namespace; package integration rather than a standalone pure module"
    ),
    "src/intel/gpgpu/rcs/helio_retained_transform.rs": (
        "include! fragment in the gpgpu namespace; package integration rather than a standalone pure module"
    ),
    "src/intel/voxy_headless_tests.rs": (
        "requires the optional ../veloren-voxygen capture checkout; enabled "
        "with the optional-sibling-shader-tests Cargo feature"
    ),
}


def composite_harness(relative: str) -> str | None:
    """Build the few harnesses whose tests live in a sibling module tree."""
    if relative == "src/r/print2d_tests.rs":
        pwg = json.dumps(str((ROOT / "src/r/net/pwg_raster.rs").resolve()))
        print2d = json.dumps(str((ROOT / "src/r/print2d.rs").resolve()))
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
extern crate self as spin;
extern crate self as trueos_time;
__COMMON__
pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self { Self(std::sync::Mutex::new(value)) }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> { self.0.lock().unwrap() }
}
pub struct Instant(std::time::Instant);
impl Instant {
    pub fn now() -> Self { Self(std::time::Instant::now()) }
    pub fn as_millis(&self) -> u64 { self.0.elapsed().as_millis() as u64 }
}
mod log_os { pub fn print2d_job_state(_: u32, _: &'static str, _: &'static str) {} }
mod r {
    pub mod net {
        #[path=@PWG@]
        pub mod pwg_raster;
    }
    #[path=@PRINT@]
    pub mod print2d;
}
''').replace("__COMMON__", COMMON_PRELUDE).replace("@PWG@", pwg).replace("@PRINT@", print2d)

    if relative == "src/intel/opencl/value.rs":
        artifact = json.dumps(str((ROOT / "src/intel/opencl/artifact.rs").resolve()))
        value = json.dumps(str((ROOT / "src/intel/opencl/value.rs").resolve()))
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
mod intel {
    pub mod gpgpu {
        #[derive(Copy, Clone, Debug)]
        pub(crate) struct GpgpuKernelArtifact {
            pub(crate) name: &'static str,
            pub(crate) target: &'static str,
            pub(crate) bin: &'static [u8],
            pub(crate) spv: &'static [u8],
            pub(crate) bin_sha256: [u8; 32],
        }
    }
    pub mod opencl { pub(crate) use crate::artifact; }
}
#[path=@ARTIFACT@]
pub(crate) mod artifact;
#[path=@VALUE@]
mod subject;
''').replace("@ARTIFACT@", artifact).replace("@VALUE@", value)
    if relative == "src/r/services/mcp_http.rs":
        protocol = json.dumps(str((ROOT / "src/r/services/mcp_http.rs").resolve()))
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
extern crate self as trueos_time;
extern crate self as v;
__COMMON__
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Duration(u64);
impl Duration { pub const fn from_millis(ms: u64) -> Self { Self(ms) } }
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(u64);
impl Instant {
    pub fn now() -> Self { Self(std::time::Instant::now().elapsed().as_millis() as u64) }
}
impl core::ops::Add<Duration> for Instant {
    type Output = Self;
    fn add(self, duration: Duration) -> Self { Self(self.0.saturating_add(duration.0)) }
}
pub struct Timer;
impl Timer { pub async fn after(_: Duration) {} }
pub mod vnet {
    #[derive(Clone, Copy, PartialEq, Eq)] pub struct NetHandle(pub u32);
    #[derive(Clone, Copy, PartialEq, Eq)] pub enum SocketKind { Tcp }
    pub enum Command { OpenTcpListen { port: u16 }, Close { handle: NetHandle } }
    pub enum Event {
        Opened { handle: NetHandle, kind: SocketKind },
        TcpEstablished { handle: NetHandle },
        TcpData { handle: NetHandle, data: Vec<u8> },
        Closed { handle: NetHandle },
        Error { msg: &'static str },
    }
}
mod r { pub mod net {
    pub struct VNet;
    impl VNet {
        pub fn open_polled_usable() -> Option<Self> { None }
        pub fn submit(&self, _: crate::vnet::Command) -> Result<(), ()> { Ok(()) }
        pub fn pop_event(&self) -> Option<crate::vnet::Event> { None }
        pub fn send_tcp_all(&self, _: crate::vnet::NetHandle, _: &[u8]) -> Result<(), ()> { Ok(()) }
    }
} }
#[path=@PROTOCOL@]
mod subject;
''').replace("__COMMON__", COMMON_PRELUDE).replace("@PROTOCOL@", protocol)
    if relative == "src/r/services/hyperv_mcp_http.rs":
        protocol = json.dumps(str((ROOT / "src/r/services/hyperv_mcp_http.rs").resolve()))
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
extern crate self as trueos_time;
extern crate self as v;
__COMMON__
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Duration(u64);
impl Duration { pub const fn from_millis(ms: u64) -> Self { Self(ms) } }
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(u64);
impl Instant {
    pub fn now() -> Self { Self(std::time::Instant::now().elapsed().as_millis() as u64) }
}
impl core::ops::Add<Duration> for Instant {
    type Output = Self;
    fn add(self, duration: Duration) -> Self { Self(self.0.saturating_add(duration.0)) }
}
pub struct Timer;
impl Timer { pub async fn after(_: Duration) {} }
pub mod vnet {
    #[derive(Clone, Copy, PartialEq, Eq)] pub struct NetHandle(pub u32);
    #[derive(Clone, Copy, PartialEq, Eq)] pub enum SocketKind { Tcp }
    pub enum Command { OpenTcpListen { port: u16 }, Close { handle: NetHandle } }
    pub enum Event {
        Opened { handle: NetHandle, kind: SocketKind },
        TcpEstablished { handle: NetHandle },
        TcpData { handle: NetHandle, data: Vec<u8> },
        Closed { handle: NetHandle },
        Error { msg: &'static str },
    }
}
mod allports { pub mod services { pub const HYPERV_MCP_TCP_PORT: u16 = 42_129; } }
mod shell3 { pub mod service {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum AppLaunchSource { AppDb, AppStoreRequested, AppStoreDownloaded }
} }
mod r {
    pub mod net {
        pub struct VNet;
        impl VNet {
            pub fn open_polled_usable() -> Option<Self> { None }
            pub fn submit(&self, _: crate::vnet::Command) -> Result<(), ()> { Ok(()) }
            pub fn pop_event(&self) -> Option<crate::vnet::Event> { None }
            pub fn send_tcp_all(&self, _: crate::vnet::NetHandle, _: &[u8]) -> Result<(), ()> { Ok(()) }
        }
    }
    pub mod services { pub mod hyperv_mcp_service {
        use alloc::string::String;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)] pub struct AppHandle(pub u64);
        #[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum DockCorner {
            TopLeft, TopRight, BottomLeft, BottomRight,
        }
        pub struct StartAppRequest {
            pub app_id: String,
            pub dock_corner: Option<DockCorner>,
            pub target_window: Option<u32>,
        }
        pub enum HyperVMcpError { NotFound, NotWired, InvalidHandle, Busy }
        #[derive(Clone, Copy, PartialEq, Eq)] pub enum AppKind { Buildin, Blueprint }
        pub struct AppEntry {
            pub id: String,
            pub kind: AppKind,
            pub installed: bool,
            pub online: bool,
        }
        pub struct ProbeStatus {
            pub healthy: bool,
            pub running_apps: usize,
            pub refresh_seq: u64,
            pub online_catalog_apps: usize,
            pub online_catalog_revision: u64,
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum StartAppPhase { Queued, Started, Exited, Failed }
        pub struct StartAppStatus {
            pub handle: AppHandle,
            pub app_id: String,
            pub phase: StartAppPhase,
            pub source: Option<crate::shell3::service::AppLaunchSource>,
            pub slot: String,
            pub vm: Option<u8>,
            pub error: Option<String>,
            pub exit_reason: Option<String>,
        }
        pub fn start_app_detailed(_: StartAppRequest) -> Result<AppHandle, HyperVMcpError> {
            Ok(AppHandle(1))
        }
        pub async fn wait_for_start_app(handle: AppHandle) -> Option<StartAppStatus> {
            Some(StartAppStatus {
                handle, app_id: String::new(), phase: StartAppPhase::Started,
                source: None, slot: String::new(), vm: None, error: None, exit_reason: None,
            })
        }
        pub fn probe() -> ProbeStatus {
            ProbeStatus { healthy: true, running_apps: 0, refresh_seq: 0,
                online_catalog_apps: 0, online_catalog_revision: 0 }
        }
        pub fn refresh_apps() -> u64 { 1 }
        pub fn list_apps() -> alloc::vec::Vec<AppEntry> { alloc::vec::Vec::new() }
        pub fn status() -> alloc::vec::Vec<StartAppStatus> { alloc::vec::Vec::new() }
        pub fn start_app(_: StartAppRequest) -> Result<AppHandle, HyperVMcpError> { Ok(AppHandle(1)) }
        pub fn stop_app(_: AppHandle) -> Result<(), HyperVMcpError> { Ok(()) }
        pub fn pause_app(_: AppHandle) -> Result<(), HyperVMcpError> { Ok(()) }
        pub fn resume_app(_: AppHandle) -> Result<(), HyperVMcpError> { Ok(()) }
        pub fn kill_app(_: AppHandle) -> Result<(), HyperVMcpError> { Ok(()) }
    } }
}
#[path=@PROTOCOL@]
mod subject;
''').replace("__COMMON__", COMMON_PRELUDE).replace("@PROTOCOL@", protocol)
    if relative == "src/ui4/chroma_animation.rs":
        base = ROOT / "src/ui4"
        paths = {
            name: json.dumps(str((base / name).resolve()))
            for name in (
                "chroma_grade.rs",
                "chroma_motion.rs",
                "chroma_pipes.rs",
                "chroma_animation.rs",
            )
        }
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
mod ui4 {
    pub mod chroma_color {
        #[path=@GRADE@]
        mod grade;
        pub(crate) use grade::{LUT_EDGE, LUT_ENTRIES, Settings, identity_code, node_index};
    }
    #[path=@MOTION@]
    pub mod chroma_motion;
    #[path=@PIPES@]
    pub mod chroma_pipes;
    #[path=@ANIMATION@]
    pub mod chroma_animation;
}
''').replace("@GRADE@", paths["chroma_grade.rs"]).replace("@MOTION@", paths["chroma_motion.rs"]).replace("@PIPES@", paths["chroma_pipes.rs"]).replace("@ANIMATION@", paths["chroma_animation.rs"])
    if relative == "src/shell3/system/link_model.rs":
        hut = json.dumps(str((ROOT / "src/usb3/hid/hut.rs").resolve()))
        link = json.dumps(str((ROOT / "src/shell3/system/link_model.rs").resolve()))
        return (r'''#![allow(dead_code, unused_imports, unfulfilled_lint_expectations)]
extern crate alloc;
extern crate self as v;
pub mod vinput {
pub const INPUT_COMBO_FLAG_AUTO_ASSIGNED: u8 = 1 << 0;
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum InputComboSourceKind {
    #[default] Unknown = 0, Human = 1, Ai = 2, Remote = 3,
}
impl InputComboSourceKind {
    pub const fn from_code(value: u8) -> Self {
        match value { 1 => Self::Human, 2 => Self::Ai, 3 => Self::Remote, _ => Self::Unknown }
    }
}
pub enum InputComboColor {}
impl InputComboColor { pub const COUNT: u8 = 16; }
}
mod usb3 { pub mod hid {
    #[path=@HUT@]
    pub mod hut;
} }
mod shell3 { pub mod system {
    #[path=@LINK@]
    pub mod link_model;
} }
''').replace("@HUT@", hut).replace("@LINK@", link)
    return None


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
    composite = composite_harness(relative)
    if composite is not None:
        return composite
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
    if relative in CARGO_DEPENDENCIES:
        (module_dir / "Cargo.toml").write_text(
            '[package]\nname="trueos-source-unit"\nversion="0.0.0"\nedition="2024"\n'
            '[workspace]\n[lib]\npath="harness.rs"\n[dependencies]\n'
            + CARGO_DEPENDENCIES[relative]
        )
        executed = subprocess.run(
            ["cargo", "+" + channel, "test", "--offline", "--quiet",
             "--manifest-path", str(module_dir / "Cargo.toml"),
             "--lib", "--target", "x86_64-unknown-linux-gnu", "--", "--test-threads=1"],
            cwd=module_dir, capture_output=True, text=True,
            env={
                **os.environ,
                "CARGO_TARGET_DIR": str(ROOT / "tgt/host-src-unit-tests"),
                "RUSTFLAGS": "--cfg trueos_host_source_tests",
            },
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
    if discovered == 0:
        return relative, 0, "no #[test] functions were discovered"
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
        for module, reason in DEFERRED_MODULES.items():
            print(f"skip {module}: {reason}")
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
    print(
        f"\n{completed} modules, {passed} source unit tests passed; "
        f"{len(DEFERRED_MODULES)} non-pure/optional module(s) deferred"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
